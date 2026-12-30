//! Per-request Streamable HTTP/1.1 + SSE forwarding, stale-session recovery,
//! and best-effort `DELETE` teardown for [`super::run_stdio_bridge`].

use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{PoisonError, atomic::Ordering},
    time::Duration,
};

use serde_json::Value;
use unixd_os::{
    identity::{peer_uid, trusted_listener},
    socket::connect_with_timeout,
};

use super::{BridgeError, BridgeShared};
use crate::{
    http::{
        HttpError, HttpResponseHead, io_util::non_zero_timeout, read_http_response_body_timed,
        read_http_response_head_timed, read_sse_stream, status_reason, write_http_request_timed,
    },
    limits::HttpLimits,
    server::MCP_SESSION_HEADER,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendMode {
    Emit,
    EmitNoRetry,
    SilentReinit,
}

enum SendOutcome {
    Done,
    StaleSession(String),
}

pub(super) fn forward_one<W: Write + Send + 'static>(
    shared: &BridgeShared<W>,
    payload: &[u8],
) -> Result<(), BridgeError> {
    maybe_capture_initialize(shared, payload);
    match send_to_daemon(shared, payload, SendMode::Emit)? {
        SendOutcome::Done => Ok(()),
        SendOutcome::StaleSession(stale_sid) => {
            reinitialize_if_still_stale(shared, &stale_sid)?;
            let _ = send_to_daemon(shared, payload, SendMode::EmitNoRetry)?;
            Ok(())
        }
    }
}

fn reinitialize_if_still_stale<W: Write + Send + 'static>(
    shared: &BridgeShared<W>,
    stale_sid: &str,
) -> Result<(), BridgeError> {
    let _reinit_lock = shared
        .reinit_mu
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if shared.closing.load(Ordering::Acquire) {
        return Err(BridgeError::DaemonStatus {
            status: 404,
            detail: "bridge closing".to_owned(),
        });
    }
    let already_refreshed = shared
        .session_id
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_deref()
        .is_some_and(|sid| sid != stale_sid);
    if already_refreshed {
        Ok(())
    } else {
        let init = shared
            .init_payload
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(init_bytes) = init {
            let result = send_to_daemon(shared, &init_bytes, SendMode::SilentReinit);
            if shared.closing.load(Ordering::Acquire) {
                close_session_best_effort(shared);
                return Err(BridgeError::DaemonStatus {
                    status: 404,
                    detail: "bridge closing".to_owned(),
                });
            }
            let _ = result?;
            Ok(())
        } else {
            clear_if_matches(shared, stale_sid);
            Err(BridgeError::DaemonStatus {
                status: 404,
                detail: "unknown MCP session".to_owned(),
            })
        }
    }
}

pub(super) fn close_session_best_effort<W: Write + Send + 'static>(shared: &BridgeShared<W>) {
    shared.closing.store(true, Ordering::Release);
    let sid = shared
        .session_id
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some((sid, mut stream)) =
        sid.and_then(|sid| connect_trusted_daemon(shared).ok().map(|s| (sid, s)))
    else {
        return;
    };
    let headers = vec![
        ("Host".to_owned(), "localhost".to_owned()),
        (MCP_SESSION_HEADER.to_owned(), sid),
    ];
    let timeout = cap_teardown_timeout(shared.config.limits.write_timeout);
    if write_http_request_timed(&mut stream, "DELETE", "/", &headers, &[], timeout).is_ok() {
        let teardown_limits = shared.config.limits.with_header_timeout(timeout);
        let _ = read_http_response_head_timed(&mut stream, &teardown_limits);
    }
}

fn connect_trusted_daemon<W: Write + Send + 'static>(
    shared: &BridgeShared<W>,
) -> Result<UnixStream, BridgeError> {
    let connect_timeout = non_zero_timeout(shared.config.connect_timeout);
    let stream = connect_with_timeout(&shared.config.socket_path, connect_timeout)?;
    let uid = peer_uid(&stream)?;
    if !trusted_listener(uid) {
        return Err(BridgeError::UntrustedDaemon);
    }
    Ok(stream)
}

fn send_to_daemon<W: Write + Send + 'static>(
    shared: &BridgeShared<W>,
    payload: &[u8],
    mode: SendMode,
) -> Result<SendOutcome, BridgeError> {
    let mut stream = connect_trusted_daemon(shared)?;

    let mut headers = vec![
        ("Host".to_owned(), "localhost".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        (
            "Accept".to_owned(),
            "application/json, text/event-stream".to_owned(),
        ),
    ];
    let sent_sid = if mode == SendMode::SilentReinit {
        None
    } else {
        shared
            .session_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    };
    if let Some(ref sid) = sent_sid {
        headers.push((MCP_SESSION_HEADER.to_owned(), sid.clone()));
    }

    write_http_request_timed(
        &mut stream,
        "POST",
        "/",
        &headers,
        payload,
        shared.config.limits.write_timeout,
    )?;

    // Wait for the backend response head under `body_timeout` because the tool
    // daemon runs `McpHandler::handle_message` before writing response headers.
    let response_limits = shared
        .config
        .limits
        .with_header_timeout(shared.config.limits.body_timeout);
    let (head, leftover) = read_http_response_head_timed(&mut stream, &response_limits)?;
    if let Some(sid) = head.header(MCP_SESSION_HEADER) {
        let mut guard = shared
            .session_id
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.as_deref() != Some(sid) {
            *guard = Some(sid.to_owned());
        }
    } else if mode == SendMode::SilentReinit && (200..300).contains(&head.status) {
        let mut guard = shared
            .session_id
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    match head.status {
        404 if mode == SendMode::Emit => sent_sid.map_or_else(
            || {
                Err(daemon_status_error(
                    &mut stream,
                    &head,
                    leftover,
                    &response_limits,
                ))
            },
            |stale| Ok(SendOutcome::StaleSession(stale)),
        ),
        202 | 204 => Ok(SendOutcome::Done),
        200..=299 => {
            read_success_reply(shared, &mut stream, &head, leftover, &response_limits, mode)?;
            Ok(SendOutcome::Done)
        }
        _ => Err(daemon_status_error(
            &mut stream,
            &head,
            leftover,
            &response_limits,
        )),
    }
}

fn daemon_status_error(
    stream: &mut UnixStream,
    head: &HttpResponseHead,
    leftover: Vec<u8>,
    response_limits: &HttpLimits,
) -> BridgeError {
    let body =
        read_http_response_body_timed(stream, head, leftover, response_limits).unwrap_or_default();
    let detail = String::from_utf8_lossy(&body).trim().to_owned();
    let detail = if detail.is_empty() { status_reason(head.status).to_owned() } else { detail };
    BridgeError::DaemonStatus {
        status: head.status,
        detail,
    }
}

fn read_success_reply<W: Write + Send + 'static>(
    shared: &BridgeShared<W>,
    stream: &mut UnixStream,
    head: &HttpResponseHead,
    leftover: Vec<u8>,
    response_limits: &HttpLimits,
    mode: SendMode,
) -> Result<(), BridgeError> {
    if head.is_event_stream() {
        let _ = stream.set_read_timeout(non_zero_timeout(shared.config.limits.body_timeout));
        let mut write_err: Option<BridgeError> = None;
        read_sse_stream(
            &leftover,
            stream,
            shared.config.limits.max_body_bytes,
            |event| {
                if mode != SendMode::SilentReinit
                    && let Err(error) = shared.write_json_line(event.data.as_bytes())
                {
                    write_err = Some(error);
                    return Err(HttpError::Closed);
                }
                Ok(())
            },
        )
        .or_else(|http_err| {
            write_err
                .take()
                .map_or(Err(BridgeError::Http(http_err)), Err)
        })?;
        return Ok(());
    }

    let body = read_http_response_body_timed(stream, head, leftover, response_limits)?;
    if mode != SendMode::SilentReinit {
        shared.write_json_line(&body)?;
    }
    Ok(())
}

fn maybe_capture_initialize<W: Write + Send + 'static>(shared: &BridgeShared<W>, payload: &[u8]) {
    let already_captured = shared
        .init_payload
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some();
    if already_captured {
        return;
    }
    if is_initialize_payload(payload) {
        let mut guard = shared
            .init_payload
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(payload.to_vec());
        }
    }
}

fn is_initialize_payload(payload: &[u8]) -> bool {
    serde_json::from_slice::<Value>(payload)
        .is_ok_and(|val| val.get("method").and_then(Value::as_str) == Some("initialize"))
}

fn clear_if_matches<W: Write + Send + 'static>(shared: &BridgeShared<W>, stale_sid: &str) {
    let mut guard = shared
        .session_id
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if guard.as_deref() == Some(stale_sid) {
        *guard = None;
    }
}

fn cap_teardown_timeout(timeout: Duration) -> Duration {
    let max_teardown = Duration::from_secs(1);
    if timeout.is_zero() || timeout > max_teardown { max_teardown } else { timeout }
}
