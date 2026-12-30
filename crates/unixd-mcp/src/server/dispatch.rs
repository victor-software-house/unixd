//! Per-connection Streamable HTTP MCP method dispatch (`POST`, `GET`, `DELETE`)
//! and `Mcp-Session-Id` lifecycle handling for [`crate::McpUdsServer`].

use std::{os::unix::net::UnixStream, time::Duration};

use serde_json::Value;
use unixd_os::identity::{PeerIdentity, peer_identity};

use super::{MCP_SESSION_HEADER, McpHandler, McpReply, McpRequestContext, ServerShared};
use crate::{
    http::{
        HttpRequest, HttpResponse, read_http_request_timed, write_http_response_timed,
        write_sse_event, write_sse_response_headers_timed,
    },
    token::file::generate_random_hex,
};

const SESSION_ID_BYTES: usize = 16;

pub(super) fn handle_connection<H: McpHandler>(mut stream: UnixStream, shared: &ServerShared<H>) {
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let Ok(peer) = peer_identity(&stream) else {
        return;
    };
    let request = match read_http_request_timed(&mut stream, &shared.config.limits) {
        Ok(req) => req,
        Err(error) => {
            if let Some(code) = error.status_code() {
                let resp = HttpResponse::text(code, &error.to_string());
                let _ = write_http_response_timed(
                    &mut stream,
                    &resp,
                    shared.config.limits.write_timeout,
                );
            }
            return;
        }
    };

    match request.method.as_str() {
        "POST" => handle_post(&mut stream, &request, peer, shared),
        "GET" => handle_get(&mut stream, &request, shared),
        "DELETE" => handle_delete(&mut stream, &request, shared),
        _ => {
            let resp = HttpResponse::text(405, "method not allowed")
                .with_header("Allow", "GET, POST, DELETE");
            let _ =
                write_http_response_timed(&mut stream, &resp, shared.config.limits.write_timeout);
        }
    }
}

fn handle_post<H: McpHandler>(
    stream: &mut UnixStream,
    request: &HttpRequest,
    peer: PeerIdentity,
    shared: &ServerShared<H>,
) {
    let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
        let resp = HttpResponse::text(400, "invalid JSON-RPC payload");
        let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
        return;
    };

    let incoming_session = request.header(MCP_SESSION_HEADER).map(ToOwned::to_owned);
    let is_initialize = message
        .as_object()
        .and_then(|obj| obj.get("method"))
        .and_then(Value::as_str)
        == Some("initialize");

    let session_id = if let Some(existing) = incoming_session {
        if !shared.touch_session(&existing) {
            let resp = HttpResponse::text(404, "unknown MCP session");
            let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
            return;
        }
        Some(existing)
    } else if is_initialize {
        let Ok(fresh) = generate_random_hex(SESSION_ID_BYTES) else {
            let resp = HttpResponse::text(503, "unable to allocate session identifier");
            let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
            return;
        };
        shared.insert_session(fresh.clone());
        Some(fresh)
    } else {
        None
    };

    let context = McpRequestContext {
        session_id: session_id.clone(),
        peer,
    };
    let reply = shared.handler.handle_message(&message, &context);
    write_mcp_reply(
        stream,
        reply,
        session_id.as_deref(),
        shared.config.limits.write_timeout,
    );
}

fn handle_get<H: McpHandler>(
    stream: &mut UnixStream,
    request: &HttpRequest,
    shared: &ServerShared<H>,
) {
    let write_timeout = shared.config.limits.write_timeout;
    let session = match request.header(MCP_SESSION_HEADER) {
        Some(sid) if shared.touch_session(sid) => Ok(sid),
        Some(_) => Err(HttpResponse::text(404, "unknown MCP session")),
        None => Err(HttpResponse::text(400, "missing Mcp-Session-Id header")),
    };
    match session {
        Err(resp) => {
            let _ = write_http_response_timed(stream, &resp, write_timeout);
        }
        Ok(session_id) => {
            let events = shared.handler.open_event_stream(session_id);
            let extra = vec![(MCP_SESSION_HEADER.to_owned(), session_id.to_owned())];
            if write_sse_response_headers_timed(stream, &extra, write_timeout).is_ok() {
                for event in &events {
                    if write_sse_event(&mut *stream, event).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

fn handle_delete<H: McpHandler>(
    stream: &mut UnixStream,
    request: &HttpRequest,
    shared: &ServerShared<H>,
) {
    let Some(session_id) = request.header(MCP_SESSION_HEADER) else {
        let resp = HttpResponse::text(400, "missing Mcp-Session-Id header");
        let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
        return;
    };
    if !shared.remove_session(session_id) {
        let resp = HttpResponse::text(404, "unknown MCP session");
        let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
        return;
    }
    shared.handler.on_session_closed(session_id);
    let resp = HttpResponse::empty(204);
    let _ = write_http_response_timed(stream, &resp, shared.config.limits.write_timeout);
}

fn write_mcp_reply(
    stream: &mut UnixStream,
    reply: McpReply,
    session_id: Option<&str>,
    write_timeout: Duration,
) {
    match reply {
        McpReply::Accepted => {
            let mut resp = HttpResponse::empty(202);
            if let Some(sid) = session_id {
                resp = resp.with_header(MCP_SESSION_HEADER, sid);
            }
            let _ = write_http_response_timed(stream, &resp, write_timeout);
        }
        McpReply::Json(value) => {
            let mut resp = HttpResponse::json(200, &value)
                .unwrap_or_else(|_| HttpResponse::text(500, "failed to serialize JSON-RPC reply"));
            if let Some(sid) = session_id {
                resp = resp.with_header(MCP_SESSION_HEADER, sid);
            }
            let _ = write_http_response_timed(stream, &resp, write_timeout);
        }
        McpReply::Sse(events) => {
            let mut extra = Vec::new();
            if let Some(sid) = session_id {
                extra.push((MCP_SESSION_HEADER.to_owned(), sid.to_owned()));
            }
            if write_sse_response_headers_timed(stream, &extra, write_timeout).is_err() {
                return;
            }
            for event in &events {
                if write_sse_event(&mut *stream, event).is_err() {
                    return;
                }
            }
        }
    }
}
