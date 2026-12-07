//! Client request enforcement (`Host`, `Origin`, bearer auth, path
//! containment, tool allowlist), backend Unix-socket connection, and
//! buffered/SSE response forwarding for [`crate::McpRouter`].

use std::io::Write as _;
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::Path;

use unixd_os::identity::{peer_uid, trusted_listener};
use unixd_os::socket::connect_with_timeout;

use super::RouterShared;
use super::validate::{
    decode_mcp_tool_path, extract_bearer_token, resolve_tool_socket_path, validate_host_header,
    validate_origin_header,
};
use crate::http::io_util::{non_zero_timeout, read_some_retry, write_all_with_deadline};
use crate::http::{
    HttpError, HttpRequest, HttpResponse, HttpResponseHead, read_http_request_timed,
    read_http_response_body_timed, read_http_response_head_timed, status_reason,
    write_http_request_timed, write_http_response_timed, write_sse_response_headers_timed,
};
use crate::server::MCP_SESSION_HEADER;

pub(super) fn handle_client(mut client: TcpStream, shared: &RouterShared) {
    if client.set_nonblocking(false).is_err() {
        return;
    }
    let write_timeout = shared.policy.limits.write_timeout;
    let request = match read_http_request_timed(&mut client, &shared.policy.limits) {
        Ok(req) => req,
        Err(error) => {
            if let Some(status) = error.status_code() {
                let resp = HttpResponse::text(status, &error.to_string());
                let _ = write_http_response_timed(&mut client, &resp, write_timeout);
            }
            return;
        }
    };

    if !validate_host_header(request.header("host"), shared.local_addr) {
        let resp = HttpResponse::text(403, "forbidden host header");
        let _ = write_http_response_timed(&mut client, &resp, write_timeout);
        return;
    }
    if !validate_origin_header(request.header("origin"), &shared.policy.allowed_origins) {
        let resp = HttpResponse::text(403, "forbidden origin header");
        let _ = write_http_response_timed(&mut client, &resp, write_timeout);
        return;
    }
    if let Some(store) = &shared.token_store {
        let valid = extract_bearer_token(request.header("authorization"))
            .is_some_and(|candidate| store.verify(candidate));
        if !valid {
            let resp =
                HttpResponse::text(401, "unauthorized").with_header("WWW-Authenticate", "Bearer");
            let _ = write_http_response_timed(&mut client, &resp, write_timeout);
            return;
        }
    }

    let Ok(tool) = decode_mcp_tool_path(&request.target) else {
        let resp = HttpResponse::text(400, "invalid MCP tool route");
        let _ = write_http_response_timed(&mut client, &resp, write_timeout);
        return;
    };
    if let Some(allowlist) = &shared.policy.allowed_tools
        && !allowlist.contains(&tool)
    {
        let resp = HttpResponse::text(403, "tool is not in router allowlist");
        let _ = write_http_response_timed(&mut client, &resp, write_timeout);
        return;
    }

    let socket_path =
        match resolve_tool_socket_path(&shared.canonical_root, &tool, &shared.policy.socket_suffix)
        {
            Ok(Some(path)) => path,
            Ok(None) => {
                let resp = HttpResponse::text(404, "tool daemon socket not found");
                let _ = write_http_response_timed(&mut client, &resp, write_timeout);
                return;
            }
            Err(_) => {
                let resp = HttpResponse::text(400, "invalid tool socket path");
                let _ = write_http_response_timed(&mut client, &resp, write_timeout);
                return;
            }
        };

    proxy_to_backend(&mut client, &request, &socket_path, shared);
}

fn proxy_to_backend(
    client: &mut TcpStream,
    request: &HttpRequest,
    socket_path: &Path,
    shared: &RouterShared,
) {
    let write_timeout = shared.policy.limits.write_timeout;
    let connect_timeout = non_zero_timeout(shared.policy.backend_connect_timeout);
    let Ok(mut backend) = connect_with_timeout(socket_path, connect_timeout) else {
        let resp = HttpResponse::text(502, "unable to connect to tool daemon");
        let _ = write_http_response_timed(client, &resp, write_timeout);
        return;
    };
    if !peer_uid(&backend).is_ok_and(trusted_listener) {
        let resp = HttpResponse::text(502, "untrusted tool daemon socket peer");
        let _ = write_http_response_timed(client, &resp, write_timeout);
        return;
    }

    let forward_headers = select_forward_headers(request);
    if write_http_request_timed(
        &mut backend,
        &request.method,
        "/",
        &forward_headers,
        &request.body,
        write_timeout,
    )
    .is_err()
    {
        let resp = HttpResponse::text(502, "failed to write request to tool daemon");
        let _ = write_http_response_timed(client, &resp, write_timeout);
        return;
    }

    let response_limits = shared
        .policy
        .limits
        .with_header_timeout(shared.policy.limits.body_timeout);
    let (head, leftover) = match read_http_response_head_timed(&mut backend, &response_limits) {
        Ok(pair) => pair,
        Err(error) => {
            let resp = if matches!(error, HttpError::Timeout) {
                HttpResponse::text(504, "tool daemon response timed out")
            } else {
                HttpResponse::text(502, "invalid response from tool daemon")
            };
            let _ = write_http_response_timed(client, &resp, write_timeout);
            return;
        }
    };

    if head.is_event_stream() {
        stream_sse_response(client, &mut backend, &head, &leftover, shared);
        return;
    }

    let body =
        match read_http_response_body_timed(&mut backend, &head, leftover, &shared.policy.limits) {
            Ok(body) => body,
            Err(error) => {
                let resp = if matches!(error, HttpError::Timeout) {
                    HttpResponse::text(504, "tool daemon response body timed out")
                } else {
                    HttpResponse::text(502, "failed reading tool daemon response body")
                };
                let _ = write_http_response_timed(client, &resp, write_timeout);
                return;
            }
        };

    let response = build_proxied_response(&head, body);
    let _ = write_http_response_timed(client, &response, write_timeout);
}

fn stream_sse_response(
    client: &mut TcpStream,
    backend: &mut UnixStream,
    head: &HttpResponseHead,
    leftover: &[u8],
    shared: &RouterShared,
) {
    let write_timeout = shared.policy.limits.write_timeout;
    let mut extra = Vec::new();
    if let Some(sid) = head.header(MCP_SESSION_HEADER) {
        extra.push((MCP_SESSION_HEADER.to_owned(), sid.to_owned()));
    }
    if write_sse_response_headers_timed(client, &extra, write_timeout).is_err() {
        return;
    }
    if !leftover.is_empty()
        && (write_all_with_deadline(client, leftover, write_timeout).is_err()
            || client.flush().is_err())
    {
        return;
    }
    let _ = backend.set_read_timeout(non_zero_timeout(shared.policy.limits.body_timeout));
    let mut buf = [0_u8; 4096];
    loop {
        let Ok(count) = read_some_retry(backend, &mut buf) else {
            return;
        };
        if count == 0 {
            return;
        }
        if write_all_with_deadline(client, &buf[..count], write_timeout).is_err()
            || client.flush().is_err()
        {
            return;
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
