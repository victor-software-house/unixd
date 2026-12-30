//! Integration tests for the stateless stdio-to-UDS MCP bridge: multi-session
//! sharing of one daemon PID, SSE translation, slow in-flight drain on stdin
//! EOF, and oversized line rejection.

use std::{
    io::{self, BufReader, Cursor, Read, Write},
    process,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use unixd_mcp::{BridgeConfig, BridgeError, HttpLimits, McpServerConfig, run_stdio_bridge};

use crate::common::{RunningUdsServer, short_private_dir};

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn snapshot(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).expect("UTF-8 bridge stdout")
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            let Ok(next) = self.rx.recv() else {
                return Ok(0);
            };
            self.buf = next;
            self.pos = 0;
        }
        let n = buf.len().min(self.buf.len() - self.pos);
        buf[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn three_concurrent_stdio_bridges_share_one_daemon_and_drain_on_eof() {
    let dir = short_private_dir();
    let sock = dir.path().join("tool-mcp.sock");
    let server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new());

    let mut handles = Vec::new();
    for session_idx in 0_u64..3 {
        let path = sock.clone();
        handles.push(thread::spawn(move || {
            let lines = [
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/stream"}),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/slow",
                    "params": { "delay_ms": 80 + session_idx * 20 }
                }),
            ];
            let mut input = String::new();
            for line in &lines {
                input.push_str(&serde_json::to_string(line).expect("encode JSON-RPC line"));
                input.push('\n');
            }
            let out = SharedBuffer::default();
            let config = BridgeConfig::new(path)
                .with_limits(HttpLimits::default().with_drain_timeout(Duration::from_secs(5)));
            run_stdio_bridge(&config, Cursor::new(input.into_bytes()), out.clone())
                .expect("bridge flushes all in-flight responses and exits cleanly");
            out.snapshot()
        }));
    }

    let expected_pid = process::id();
    for handle in handles {
        let output = handle.join().expect("join bridge session");
        let parsed: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("valid JSON-RPC output line"))
            .collect();
        // Expect: initialize (1) + 2 SSE messages from tools/stream +
        // tools/slow (1) = 4 lines (notifications/initialized returned 202
        // Accepted -> no stdout line).
        assert_eq!(
            parsed.len(),
            4,
            "expected 4 output JSON-RPC frames per bridge"
        );

        let init = parsed
            .iter()
            .find(|v| v["id"] == 1)
            .expect("initialize response present");
        let sid = init["result"]["sessionId"]
            .as_str()
            .expect("session id assigned");
        assert_eq!(
            init["result"]["serverInfo"]["pid"], expected_pid,
            "all bridges hit the single shared daemon PID"
        );

        let slow = parsed
            .iter()
            .find(|v| v["id"] == 3)
            .expect("slow in-flight response drained before bridge exited");
        assert_eq!(
            slow["result"]["session"], sid,
            "bridge reused Mcp-Session-Id"
        );
        assert_eq!(
            slow["result"]["pid"], expected_pid,
            "shared daemon stayed alive"
        );
    }

    // Daemon must still be alive and serving after all 3 bridges hit EOF and
    // exited.
    let probe_out = SharedBuffer::default();
    let probe_in = format!(
        "{}\n",
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 99, "method": "ping"}))
            .expect("encode probe")
    );
    run_stdio_bridge(
        &BridgeConfig::new(&sock),
        Cursor::new(probe_in.into_bytes()),
        probe_out.clone(),
    )
    .expect("shared daemon remains alive after bridge exits");
    let reply: Value =
        serde_json::from_str(probe_out.snapshot().trim()).expect("decode probe reply");
    assert_eq!(reply["id"], 99, "post-EOF probe served by same daemon");
    assert_eq!(
        server.handler.calls.load(Ordering::Acquire),
        13,
        "all 3*4 + 1 calls handled by one daemon instance"
    );
    assert_eq!(
        server
            .handler
            .closed_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        3,
        "all 3 bridge sessions sent DELETE on EOF"
    );
}

#[test]
fn stdio_bridge_rejects_oversized_input_line() {
    let dir = short_private_dir();
    let sock = dir.path().join("cap-mcp.sock");
    let _server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new());

    let config = BridgeConfig::new(sock).with_limits(HttpLimits::default().with_max_body_bytes(16));
    let oversized = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"too_long_payload\"}\n";
    let err = run_stdio_bridge(&config, Cursor::new(oversized), SharedBuffer::default())
        .expect_err("oversized stdin line must be rejected");
    assert!(
        matches!(err, BridgeError::LineTooLarge),
        "expected LineTooLarge, got {err:?}"
    );
}

#[test]
fn stdio_bridge_rejects_non_2xx_daemon_reply_without_corrupting_stdout() {
    let dir = short_private_dir();
    let sock = dir.path().join("err-mcp.sock");
    let _server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new());

    let out = SharedBuffer::default();
    let err = run_stdio_bridge(
        &BridgeConfig::new(sock),
        Cursor::new(b"not-valid-json\n"),
        out.clone(),
    )
    .expect_err("HTTP 400 daemon reply must return BridgeError::DaemonStatus");
    assert!(
        matches!(
            err,
            BridgeError::DaemonStatus {
                status: 400,
                detail: _
            }
        ),
        "expected DaemonStatus 400, got {err:?}"
    );
    assert!(
        out.snapshot().is_empty(),
        "plain-text HTTP error body must never be written to JSON-RPC stdout"
    );
}

#[test]
fn stdio_bridge_recovers_after_stale_session_eviction() {
    let dir = short_private_dir();
    let sock = dir.path().join("evict-mcp.sock");
    let server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new().with_max_sessions(1));

    // Pipe line 1 (`initialize`), then trigger a second independent
    // `initialize` so `max_sessions(1)` evicts session 1, then send line 2
    // (`ping`) on bridge 1 and verify transparent re-initialization.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader = BufReader::new(ChannelReader {
        rx,
        buf: Vec::new(),
        pos: 0,
    });
    let out = SharedBuffer::default();
    let out_worker = out.clone();
    let sock_worker = sock.clone();
    let worker = thread::spawn(move || {
        run_stdio_bridge(
            &BridgeConfig::new(sock_worker).with_max_in_flight(1),
            reader,
            out_worker,
        )
    });

    let init_line = format!(
        "{}\n",
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
            .expect("encode init")
    );
    tx.send(init_line.into_bytes()).expect("send init");

    let deadline = Instant::now() + Duration::from_secs(3);
    while out.snapshot().lines().count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        out.snapshot().lines().count(),
        1,
        "bridge 1 received initialize reply"
    );

    let evictor_in = format!(
        "{}\n",
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 10, "method": "initialize"}))
            .expect("encode evictor init")
    );
    run_stdio_bridge(
        &BridgeConfig::new(&sock),
        Cursor::new(evictor_in.into_bytes()),
        SharedBuffer::default(),
    )
    .expect("evictor bridge succeeds");

    let ping_line = format!(
        "{}\n",
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .expect("encode ping")
    );
    tx.send(ping_line.into_bytes()).expect("send ping");
    drop(tx);

    worker
        .join()
        .expect("join bridge 1")
        .expect("bridge 1 recovered from stale session 404");
    let lines: Vec<Value> = out
        .snapshot()
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSON line"))
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "re-initialization does not emit duplicate initialize output"
    );
    assert_eq!(lines[0]["id"], 1, "first reply is initialize");
    assert_eq!(lines[1]["id"], 2, "second reply is recovered ping");
    assert!(
        !server
            .handler
            .closed_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "evicted and EOF-closed sessions invoked on_session_closed"
    );
}

#[test]
fn stdio_bridge_waits_past_header_timeout_for_slow_tool_handler() {
    let dir = short_private_dir();
    let sock = dir.path().join("slow-head-mcp.sock");
    let _server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new());

    let limits = HttpLimits::default()
        .with_header_timeout(Duration::from_millis(80))
        .with_body_timeout(Duration::from_secs(2));
    let input = format!(
        "{}\n",
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/slow",
            "params": { "delay_ms": 180 }
        }))
        .expect("encode slow call")
    );
    let out = SharedBuffer::default();
    run_stdio_bridge(
        &BridgeConfig::new(sock).with_limits(limits),
        Cursor::new(input.into_bytes()),
        out.clone(),
    )
    .expect("handler slower than header_timeout must still succeed under body_timeout");
    let reply: Value = serde_json::from_str(out.snapshot().trim()).expect("decode slow tool reply");
    assert_eq!(reply["id"], 7, "slow handler reply forwarded intact");
}

#[test]
fn stdio_bridge_reports_404_when_daemon_rejects_without_session() {
    use std::io::{Read as _, Write as _};

    use unixd_os::socket::bind_private_socket;

    let dir = short_private_dir();
    let sock = dir.path().join("notfound-mcp.sock");
    let listener = bind_private_socket(&sock).expect("bind 404 backend");
    listener.set_nonblocking(false).expect("blocking");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept 404");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\nmissing");
    });

    let err = run_stdio_bridge(
        &BridgeConfig::new(sock),
        Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n"),
        SharedBuffer::default(),
    )
    .expect_err("404 without session must surface DaemonStatus");
    server.join().expect("join 404 server");
    assert!(matches!(
        err,
        BridgeError::DaemonStatus {
            status: 404,
            detail: _
        }
    ));
}
