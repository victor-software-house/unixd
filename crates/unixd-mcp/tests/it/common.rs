//! Shared MCP test handler, UDS server harness, and TCP client helpers.

use std::{
    fs::{self, DirBuilder, Permissions},
    io::{Read as _, Write as _},
    net::{Shutdown as NetShutdown, SocketAddr, TcpStream},
    os::unix::{
        fs::{DirBuilderExt as _, PermissionsExt as _},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::{Builder as TempBuilder, TempDir};
use unixd_mcp::{
    HttpLimits, HttpResponseHead, MCP_SESSION_HEADER, McpHandler, McpReply, McpRequestContext,
    McpServerConfig, McpUdsServer, SseEvent, read_http_response, read_http_response_head,
    write_http_request,
};
use unixd_os::{shutdown::Shutdown, socket::bind_private_socket};

/// Creates a short `0700` temporary directory inside `/tmp` so Unix socket
/// paths stay well below macOS's 104-byte `sun_path` limit.
pub(crate) fn short_private_dir() -> TempDir {
    let dir = TempBuilder::new()
        .prefix("umcp-")
        .tempdir_in("/tmp")
        .expect("create short tempdir in /tmp");
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).expect("chmod 0700 tempdir");
    dir
}

/// Ensures `path` exists as a `0700` private directory.
pub(crate) fn create_private_subdir(parent: &Path, name: &str) -> PathBuf {
    let sub = parent.join(name);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&sub)
        .expect("create 0700 subdir");
    sub
}

/// Deterministic test MCP handler recording handled requests and closed
/// sessions and supporting normal JSON, notification `Accepted`, slow drain,
/// and multi-event SSE replies.
#[derive(Clone, Default)]
pub(crate) struct TestMcpHandler {
    pub(crate) calls: Arc<AtomicUsize>,
    pub(crate) closed_sessions: Arc<Mutex<Vec<String>>>,
}

impl McpHandler for TestMcpHandler {
    fn handle_message(&self, message: &Value, context: &McpRequestContext) -> McpReply {
        let count = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");

        match method {
            "initialize" => McpReply::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "serverInfo": { "name": "test-mcp", "pid": process::id() },
                    "sessionId": context.session_id,
                }
            })),
            "notifications/initialized" => McpReply::Accepted,
            "tools/stream" => {
                let first = SseEvent::json(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": { "progress": 1, "total": 2 }
                }))
                .expect("serialize progress SSE")
                .with_event("message")
                .expect("valid event name")
                .with_id("1")
                .expect("valid event id");
                let second = SseEvent::json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "streamed": true, "pid": process::id(), "call": count }
                }))
                .expect("serialize final SSE")
                .with_id("2")
                .expect("valid event id");
                McpReply::Sse(vec![first, second])
            }
            "tools/slow" => {
                let delay_ms = message
                    .pointer("/params/delay_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(120);
                thread::sleep(Duration::from_millis(delay_ms));
                McpReply::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "slow": true,
                        "pid": process::id(),
                        "session": context.session_id,
                        "call": count,
                    }
                }))
            }
            _ => McpReply::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "method": method,
                    "pid": process::id(),
                    "session": context.session_id,
                    "peer_uid": context.peer.uid,
                    "call": count,
                }
            })),
        }
    }

    fn open_event_stream(&self, session_id: &str) -> Vec<SseEvent> {
        vec![
            SseEvent::json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/ready",
                "params": { "session": session_id }
            }))
            .expect("serialize ready SSE"),
        ]
    }

    fn on_session_closed(&self, session_id: &str) {
        self.closed_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(session_id.to_owned());
    }
}

/// Running background `McpUdsServer` stopped cleanly on drop.
pub(crate) struct RunningUdsServer {
    pub(crate) handler: TestMcpHandler,
    shutdown: Shutdown,
    join: Option<thread::JoinHandle<()>>,
}

impl RunningUdsServer {
    pub(crate) fn spawn(socket_path: impl AsRef<Path>, config: McpServerConfig) -> Self {
        let listener =
            bind_private_socket(socket_path.as_ref()).expect("bind private test MCP socket");
        let handler = TestMcpHandler::default();
        let server = McpUdsServer::new(handler.clone(), config);
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let join = thread::spawn(move || {
            server
                .serve(&listener, &stop)
                .expect("UDS MCP server exited cleanly");
        });
        Self {
            handler,
            shutdown,
            join: Some(join),
        }
    }
}

impl Drop for RunningUdsServer {
    fn drop(&mut self) {
        self.shutdown.request();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Sends one HTTP request over a Unix stream socket and reads the full
/// buffered response.
pub(crate) fn uds_request(
    socket_path: &Path,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (HttpResponseHead, Vec<u8>) {
    let mut stream = UnixStream::connect(socket_path).expect("connect to UDS MCP server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    write_http_request(&mut stream, method, "/", headers, body).expect("write UDS HTTP request");
    read_http_response(&mut stream, &HttpLimits::default()).expect("read UDS HTTP response")
}

/// Sends one HTTP request over loopback TCP and reads the full buffered
/// response.
pub(crate) fn tcp_request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (HttpResponseHead, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect to loopback router");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    write_http_request(&mut stream, method, target, headers, body).expect("write TCP HTTP request");
    read_http_response(&mut stream, &HttpLimits::default()).expect("read TCP HTTP response")
}

/// Sends one HTTP request over loopback TCP and returns `(head, leftover,
/// stream)` for SSE streaming assertions.
pub(crate) fn tcp_request_stream(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (HttpResponseHead, Vec<u8>, TcpStream) {
    let mut stream = TcpStream::connect(addr).expect("connect to loopback router for SSE");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    write_http_request(&mut stream, method, target, headers, body).expect("write TCP SSE request");
    let (head, leftover) =
        read_http_response_head(&mut stream, &HttpLimits::default()).expect("read SSE head");
    (head, leftover, stream)
}

/// Sends raw bytes over loopback TCP and reads the raw response bytes.
pub(crate) fn tcp_raw(addr: SocketAddr, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect to loopback router");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream.write_all(raw).expect("write raw bytes");
    let _ = stream.shutdown(NetShutdown::Write);
    let mut out = Vec::new();
    stream.read_to_end(&mut out).expect("read raw reply");
    String::from_utf8(out).expect("UTF-8 HTTP reply")
}

/// Convenience header helper returning `[(Host, host)]`.
pub(crate) fn host_header(addr: SocketAddr) -> (String, String) {
    ("Host".to_owned(), addr.to_string())
}

/// Convenience header helper returning `Authorization: Bearer <token>`.
pub(crate) fn bearer_header(token: &str) -> (String, String) {
    ("Authorization".to_owned(), format!("Bearer {token}"))
}

/// Convenience header helper returning `Mcp-Session-Id: <sid>`.
pub(crate) fn session_header(sid: &str) -> (String, String) {
    (MCP_SESSION_HEADER.to_owned(), sid.to_owned())
}

/// Seeds a `0600` file with corrupt token bytes to test concurrent repair.
pub(crate) fn seed_corrupt_token_file(path: &Path) {
    fs::write(path, b"corrupt\n").expect("seed corrupt token file");
    fs::set_permissions(path, Permissions::from_mode(0o600)).expect("chmod 0600");
}
