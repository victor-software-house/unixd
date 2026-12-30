//! Router proxy error-path coverage: host/origin/auth rejections, invalid
//! routes, missing/unreachable backends, malformed backend responses, and
//! backend timeouts.

use std::{
    io::{Read as _, Write as _},
    net::SocketAddr,
    thread,
    time::Duration,
};

use rstest::rstest;
use unixd_mcp::{HttpLimits, McpRouter, RouterPolicy, ToolName};
use unixd_os::{shutdown::Shutdown, socket::bind_private_socket};

use crate::common::{create_private_subdir, host_header, short_private_dir, tcp_request};

struct ScopedRouter {
    addr: SocketAddr,
    shutdown: Shutdown,
    handle: Option<thread::JoinHandle<()>>,
}

impl ScopedRouter {
    fn start(policy: RouterPolicy) -> Self {
        let router = McpRouter::bind(policy).expect("bind router");
        let addr = router.local_addr();
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let handle = thread::spawn(move || {
            router.serve(&stop).expect("router exited cleanly");
        });
        Self {
            addr,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for ScopedRouter {
    fn drop(&mut self) {
        self.shutdown.request();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[rstest]
#[case::forbidden_host("/mcp/demo", Some("evil.example:80"), None, 403)]
#[case::forbidden_origin("/mcp/demo", None, Some("https://evil.example"), 403)]
#[case::invalid_route("/not-mcp/demo", None, None, 400)]
#[case::disallowed_tool("/mcp/blocked", None, None, 403)]
#[case::missing_socket("/mcp/demo", None, None, 404)]
fn router_rejects_invalid_and_unroutable_requests(
    #[case] target: &str,
    #[case] host_override: Option<&str>,
    #[case] origin: Option<&str>,
    #[case] expected_status: u16,
) {
    let dir = short_private_dir();
    let allowed = vec![ToolName::try_from("demo").expect("valid tool name")];
    let policy = RouterPolicy::new(dir.path())
        .without_bearer_auth()
        .with_allowed_tools(allowed);
    let router = ScopedRouter::start(policy);

    let mut headers = Vec::new();
    match host_override {
        Some(host) => headers.push(("Host".to_owned(), host.to_owned())),
        None => headers.push(host_header(router.addr)),
    }
    if let Some(origin_val) = origin {
        headers.push(("Origin".to_owned(), origin_val.to_owned()));
    }
    let (head, _body) = tcp_request(router.addr, "POST", target, &headers, b"{}");
    assert_eq!(head.status, expected_status);
}

#[test]
fn router_reports_502_on_dead_or_malformed_backend_and_504_on_timeout() {
    let dir = short_private_dir();
    let dead_dir = create_private_subdir(dir.path(), "dead");
    let dead_sock = dead_dir.join("dead-mcp.sock");
    // Bind and drop immediately so the socket file exists with no listener.
    drop(bind_private_socket(&dead_sock).expect("bind dead socket"));

    let bad_dir = create_private_subdir(dir.path(), "bad");
    let bad_sock = bad_dir.join("bad-mcp.sock");
    let bad_listener = bind_private_socket(&bad_sock).expect("bind bad backend");
    bad_listener
        .set_nonblocking(false)
        .expect("blocking bad listener");

    let slow_dir = create_private_subdir(dir.path(), "slow");
    let slow_sock = slow_dir.join("slow-mcp.sock");
    let slow_listener = bind_private_socket(&slow_sock).expect("bind slow backend");
    slow_listener
        .set_nonblocking(false)
        .expect("blocking slow listener");

    let limits = HttpLimits::default()
        .with_body_timeout(Duration::from_millis(80))
        .with_header_timeout(Duration::from_millis(80));
    let policy = RouterPolicy::new(dir.path())
        .without_bearer_auth()
        .with_limits(limits);
    let router = ScopedRouter::start(policy);

    // Dead socket -> 502 Bad Gateway.
    let (dead_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/dead",
        &[host_header(router.addr)],
        b"{}",
    );
    assert_eq!(dead_head.status, 502);

    // Malformed backend HTTP response -> 502 Bad Gateway.
    let bad_thread = thread::spawn(move || {
        let (mut stream, _) = bad_listener.accept().expect("accept bad");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        let _ = stream.write_all(b"NOT_HTTP\r\n\r\n");
    });
    let (bad_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/bad",
        &[host_header(router.addr)],
        b"{}",
    );
    bad_thread.join().expect("join bad backend");
    assert_eq!(bad_head.status, 502);

    // Stalled backend -> 504 Gateway Timeout.
    let slow_thread = thread::spawn(move || {
        let (mut stream, _) = slow_listener.accept().expect("accept slow");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        thread::sleep(Duration::from_millis(250));
    });
    let (slow_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/slow",
        &[host_header(router.addr)],
        b"{}",
    );
    slow_thread.join().expect("join slow backend");
    assert_eq!(slow_head.status, 504);
}

#[test]
fn router_handles_backend_body_truncation_timeout_and_sse_leftover() {
    let dir = short_private_dir();
    let trunc_sock = create_private_subdir(dir.path(), "trunc").join("trunc-mcp.sock");
    let trunc_listener = bind_private_socket(&trunc_sock).expect("bind trunc");
    trunc_listener.set_nonblocking(false).expect("blocking");

    let stall_sock = create_private_subdir(dir.path(), "stall").join("stall-mcp.sock");
    let stall_listener = bind_private_socket(&stall_sock).expect("bind stall");
    stall_listener.set_nonblocking(false).expect("blocking");

    let sse_sock = create_private_subdir(dir.path(), "sse").join("sse-mcp.sock");
    let sse_listener = bind_private_socket(&sse_sock).expect("bind sse");
    sse_listener.set_nonblocking(false).expect("blocking");

    let limits = HttpLimits::default()
        .with_body_timeout(Duration::from_millis(80))
        .with_header_timeout(Duration::from_millis(80));
    let router = ScopedRouter::start(
        RouterPolicy::new(dir.path())
            .without_bearer_auth()
            .with_limits(limits),
    );

    let trunc_thread = thread::spawn(move || {
        let (mut stream, _) = trunc_listener.accept().expect("accept trunc");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
    });
    let (trunc_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/trunc",
        &[host_header(router.addr)],
        b"{}",
    );
    trunc_thread.join().expect("join trunc");
    assert_eq!(trunc_head.status, 502);

    let stall_thread = thread::spawn(move || {
        let (mut stream, _) = stall_listener.accept().expect("accept stall");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
        thread::sleep(Duration::from_millis(250));
    });
    let (stall_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/stall",
        &[host_header(router.addr)],
        b"{}",
    );
    stall_thread.join().expect("join stall");
    assert_eq!(stall_head.status, 504);

    let sse_thread = thread::spawn(move || {
        let (mut stream, _) = sse_listener.accept().expect("accept sse");
        let mut req = [0_u8; 512];
        let _ = stream.read(&mut req);
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: one\n\n");
        thread::sleep(Duration::from_millis(10));
        let _ = stream.write_all(b"data: two\r\n\r\n");
    });
    let (sse_head, sse_body) = tcp_request(
        router.addr,
        "POST",
        "/mcp/sse",
        &[host_header(router.addr)],
        b"{}",
    );
    sse_thread.join().expect("join sse");
    assert_eq!(sse_head.status, 200);
    assert_eq!(sse_body, b"data: one\n\ndata: two\r\n\r\n");
}
