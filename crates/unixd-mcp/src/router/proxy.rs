//! Client request enforcement (`Host`, `Origin`, bearer auth, path
//! containment, tool allowlist), backend Unix-socket connection, and
//! buffered/SSE response forwarding for [`crate::McpRouter`].

use std::{
    io::Write as _,
    net::TcpStream,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};

use unixd_os::{
    identity::{peer_uid, trusted_listener},
    socket::connect_with_timeout,
};

use super::{
    RouterShared,
    validate::{
        decode_mcp_tool_path, extract_bearer_token, resolve_tool_socket_path, validate_host_header,
        validate_origin_header,
    },
};
use crate::{
    http::{
        HttpError, HttpRequest, HttpResponse, HttpResponseHead,
        io_util::{non_zero_timeout, read_some_retry, write_all_with_deadline},
        read_http_request_timed, read_http_response_body_timed, read_http_response_head_timed,
        status_reason, write_http_request_timed, write_http_response_timed,
        write_sse_response_headers_timed,
    },
    server::MCP_SESSION_HEADER,
};

pub(super) fn handle_client(mut client: TcpStream, shared: &RouterShared) {
    if client.set_nonblocking(false).is_err() {
        return;
    }
    let limits = &shared.core.policy.limits;
    let outcome = read_http_request_timed(&mut client, limits)
        .map_err(|error| {
            error
                .status_code()
                .map(|status| HttpResponse::text(status, &error.to_string()))
        })
        .and_then(|request| {
            authorize_request(&request, shared)
                .and_then(|()| resolve_request_socket(&request, shared))
                .map(|socket_path| (request, socket_path))
                .map_err(Some)
        });
    match outcome {
        Ok((request, socket_path)) => {
            proxy_to_backend(&mut client, &request, &socket_path, shared);
        }
        Err(Some(resp)) => {
            let _ = write_http_response_timed(&mut client, &resp, limits.write_timeout);
        }
        Err(None) => {}
    }
}

fn authorize_request(request: &HttpRequest, shared: &RouterShared) -> Result<(), HttpResponse> {
    let core = &shared.core;
    validate_host_header(request.header("host"), core.local_addr)
        .then_some(())
        .ok_or_else(|| HttpResponse::text(403, "forbidden host header"))?;
    validate_origin_header(request.header("origin"), &core.policy.allowed_origins)
        .then_some(())
        .ok_or_else(|| HttpResponse::text(403, "forbidden origin header"))?;
    let authorized = core.token_store.as_ref().is_none_or(|store| {
        extract_bearer_token(request.header("authorization"))
            .is_some_and(|candidate| store.verify(candidate))
    });
    authorized.then_some(()).ok_or_else(|| {
        HttpResponse::text(401, "unauthorized").with_header("WWW-Authenticate", "Bearer")
    })
}

fn resolve_request_socket(
    request: &HttpRequest,
    shared: &RouterShared,
) -> Result<PathBuf, HttpResponse> {
    let core = &shared.core;
    let tool = decode_mcp_tool_path(&request.target)
        .ok()
        .ok_or_else(|| HttpResponse::text(400, "invalid MCP tool route"))?;
    if core
        .policy
        .allowed_tools
        .as_ref()
        .is_some_and(|allowlist| !allowlist.contains(&tool))
    {
        return Err(HttpResponse::text(403, "tool is not in router allowlist"));
    }
    match resolve_tool_socket_path(&core.canonical_root, &tool, &core.policy.socket_suffix) {
        Ok(Some(path)) => Ok(path),
        Ok(None) => Err(HttpResponse::text(404, "tool daemon socket not found")),
        Err(_) => Err(HttpResponse::text(400, "invalid tool socket path")),
    }
}

fn send_backend_request(
    request: &HttpRequest,
    socket_path: &Path,
    shared: &RouterShared,
) -> Result<(UnixStream, HttpResponseHead, Vec<u8>), HttpResponse> {
    let policy = &shared.core.policy;
    let write_timeout = policy.limits.write_timeout;
    let connect_timeout = non_zero_timeout(policy.backend_connect_timeout);
    let mut backend = connect_with_timeout(socket_path, connect_timeout)
        .ok()
        .ok_or_else(|| HttpResponse::text(502, "unable to connect to tool daemon"))?;
    if !peer_uid(&backend).is_ok_and(trusted_listener) {
        return Err(HttpResponse::text(502, "untrusted tool daemon socket peer"));
    }

    let forward_headers = select_forward_headers(request);
    write_http_request_timed(
        &mut backend,
        &request.method,
        "/",
        &forward_headers,
        &request.body,
        write_timeout,
    )
    .ok()
    .ok_or_else(|| HttpResponse::text(502, "failed to write request to tool daemon"))?;

    let response_limits = policy
        .limits
        .with_header_timeout(policy.limits.body_timeout);
    let (head, leftover) =
        read_http_response_head_timed(&mut backend, &response_limits).map_err(|error| {
            if matches!(error, HttpError::Timeout) {
                HttpResponse::text(504, "tool daemon response timed out")
            } else {
                HttpResponse::text(502, "invalid response from tool daemon")
            }
        })?;
    Ok((backend, head, leftover))
}

fn proxy_to_backend(
    client: &mut TcpStream,
    request: &HttpRequest,
    socket_path: &Path,
    shared: &RouterShared,
) {
    let policy = &shared.core.policy;
    let write_timeout = policy.limits.write_timeout;
    match send_backend_request(request, socket_path, shared) {
        Err(resp) => {
            let _ = write_http_response_timed(client, &resp, write_timeout);
        }
        Ok((mut backend, head, leftover)) if head.is_event_stream() => {
            stream_sse_response(client, &mut backend, &head, &leftover, shared);
        }
        Ok((mut backend, head, leftover)) => {
            let response =
                read_http_response_body_timed(&mut backend, &head, leftover, &policy.limits)
                    .map_or_else(
                        |error| {
                            if matches!(error, HttpError::Timeout) {
                                HttpResponse::text(504, "tool daemon response body timed out")
                            } else {
                                HttpResponse::text(502, "failed reading tool daemon response body")
                            }
                        },
                        |body| build_proxied_response(&head, body),
                    );
            let _ = write_http_response_timed(client, &response, write_timeout);
        }
    }
}

fn stream_sse_response(
    client: &mut TcpStream,
    backend: &mut UnixStream,
    head: &HttpResponseHead,
    leftover: &[u8],
    shared: &RouterShared,
) {
    let write_timeout = shared.core.policy.limits.write_timeout;
    let mut extra = Vec::new();
    if let Some(sid) = head.header(MCP_SESSION_HEADER) {
        extra.push((MCP_SESSION_HEADER.to_owned(), sid.to_owned()));
    }
    let header_ok = write_sse_response_headers_timed(client, &extra, write_timeout).is_ok()
        && (leftover.is_empty()
            || (write_all_with_deadline(client, leftover, write_timeout).is_ok()
                && client.flush().is_ok()));
    if !header_ok {
        return;
    }
    let _ = backend.set_read_timeout(non_zero_timeout(shared.core.policy.limits.body_timeout));
    let mut buf = [0_u8; 4096];
    while let Ok(count @ 1..) = read_some_retry(backend, &mut buf) {
        let Some(chunk) = buf.get(..count) else {
            break;
        };
        if write_all_with_deadline(client, chunk, write_timeout).is_err() || client.flush().is_err()
        {
            break;
        }
    }
}

fn select_forward_headers(request: &HttpRequest) -> Vec<(String, String)> {
    const ALLOWED: &[&str] = &[
        "accept",
        "content-type",
        "mcp-session-id",
        "last-event-id",
        "mcp-protocol-version",
    ];
    let mut out = vec![("Host".to_owned(), "localhost".to_owned())];
    for (name, value) in &request.headers {
        if ALLOWED
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            out.push((name.clone(), value.clone()));
        }
    }
    out
}

fn build_proxied_response(head: &HttpResponseHead, body: Vec<u8>) -> HttpResponse {
    let mut headers = Vec::new();
    for (name, value) in &head.headers {
        if name.eq_ignore_ascii_case("content-type")
            || name.eq_ignore_ascii_case(MCP_SESSION_HEADER)
            || name.eq_ignore_ascii_case("allow")
        {
            headers.push((name.clone(), value.clone()));
        }
    }
    HttpResponse {
        status: head.status,
        reason: status_reason(head.status),
        headers,
        body,
    }
}
