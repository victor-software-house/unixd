//! Integration tests for the stateless stdio-to-UDS MCP bridge: multi-session
//! sharing of one daemon PID, SSE translation, slow in-flight drain on stdin
//! EOF, and oversized line rejection.

use std::io::{self, Cursor, Write};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{process, thread};

use serde_json::{Value, json};
use unixd_mcp::{BridgeConfig, BridgeError, HttpLimits, McpServerConfig, run_stdio_bridge};

use crate::common::{RunningUdsServer, short_private_dir};

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn into_string(&self) -> String {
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
            out.into_string()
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
        serde_json::from_str(probe_out.into_string().trim()).expect("decode probe reply");
    assert_eq!(reply["id"], 99, "post-EOF probe served by same daemon");
    assert_eq!(
        server.handler.calls.load(Ordering::Acquire),
        13,
        "all 3*4 + 1 calls handled by one daemon instance"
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
