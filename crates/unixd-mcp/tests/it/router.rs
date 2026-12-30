//! Integration tests for `McpUdsServer` and `McpRouter` security defenses,
//! routing, SSE streaming, IPv6 Host checks, and discovery cleanup.

use std::{
    fs,
    io::Read as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    os::unix::{
        fs::{PermissionsExt as _, symlink},
        net::UnixStream,
    },
    slice,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use unixd_mcp::{
    HttpLimits, MCP_SESSION_HEADER, McpRouter, McpServerConfig, McpUdsServer, RouterDiscovery,
    RouterError, RouterPolicy, ToolName, parse_listen_addr, read_sse_stream, write_http_request,
};
use unixd_os::{
    identity::{PeerPolicy, own_uid},
    shutdown::Shutdown,
    socket::bind_private_socket,
};

use crate::common::{
    RunningUdsServer, TestMcpHandler, bearer_header, create_private_subdir, host_header,
    session_header, short_private_dir, tcp_raw, tcp_request, tcp_request_stream, uds_request,
};

struct RunningRouter {
    addr: SocketAddr,
    token: Option<String>,
    shutdown: Shutdown,
    join: Option<thread::JoinHandle<()>>,
}

impl RunningRouter {
    fn spawn(policy: RouterPolicy) -> Self {
        let router = McpRouter::bind(policy).expect("bind loopback MCP router");
        let addr = router.local_addr();
        let token = router.token_store().map(|store| {
            store
                .export_for_authorized_peer()
                .expect("export test router bearer token")
                .expose()
                .to_owned()
        });
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let join = thread::spawn(move || {
            router.serve(&stop).expect("router exited cleanly");
        });
        Self {
            addr,
            token,
            shutdown,
            join: Some(join),
        }
    }

    fn stop(mut self) {
        self.shutdown.request();
        if let Some(handle) = self.join.take() {
            handle.join().expect("join stopped router");
        }
    }
}

impl Drop for RunningRouter {
    fn drop(&mut self) {
        self.shutdown.request();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn uds_server_handles_initialize_session_sse_notification_and_delete() {
    let dir = short_private_dir();
    let sock = dir.path().join("kiban-mcp.sock");
    let server = RunningUdsServer::spawn(sock.clone(), McpServerConfig::new());

    let init_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize"
    }))
    .expect("serialize init");
    let (head, body) = uds_request(&sock, "POST", &[], &init_body);
    assert_eq!(head.status, 200, "initialize returns 200");
    let sid = head
        .header(MCP_SESSION_HEADER)
        .expect("initialize assigns Mcp-Session-Id")
        .to_owned();
    let reply: Value = serde_json::from_slice(&body).expect("decode init reply");
    assert_eq!(reply["result"]["sessionId"], sid, "session id echoed");

    let notif = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }))
    .expect("serialize notification");
    let (notif_head, _) = uds_request(&sock, "POST", &[session_header(&sid)], &notif);
    assert_eq!(notif_head.status, 202, "notification returns 202 Accepted");

    let (sse_head, sse_body) = uds_request(&sock, "GET", &[session_header(&sid)], &[]);
    assert_eq!(sse_head.status, 200, "GET SSE returns 200");
    assert!(sse_head.is_event_stream(), "GET returns text/event-stream");
    let sse_text = String::from_utf8(sse_body).expect("UTF-8 SSE");
    assert!(
        sse_text.contains("notifications/ready"),
        "GET SSE stream includes initial event"
    );

    let (del_head, _) = uds_request(&sock, "DELETE", &[session_header(&sid)], &[]);
    assert_eq!(del_head.status, 204, "DELETE session returns 204");
    assert_eq!(
        server
            .handler
            .closed_sessions
            .lock()
            .expect("lock")
            .as_slice(),
        slice::from_ref(&sid),
        "on_session_closed called"
    );

    let (gone_head, _) = uds_request(&sock, "GET", &[session_header(&sid)], &[]);
    assert_eq!(gone_head.status, 404, "deleted session returns 404");
}

#[test]
fn uds_server_enforces_peer_policy_before_reading() {
    let dir = short_private_dir();
    let sock = dir.path().join("restricted-mcp.sock");
    let foreign_uid = own_uid().saturating_add(9999);
    let config = McpServerConfig::new().with_peer_policy(PeerPolicy::Uid(foreign_uid));
    let _server = RunningUdsServer::spawn(sock.clone(), config);

    let mut stream = UnixStream::connect(&sock).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let _ = write_http_request(&mut stream, "POST", "/", &[], body);
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert!(
        reply.is_empty(),
        "rejected peer must receive zero bytes (got {} bytes)",
        reply.len()
    );
}

#[test]
fn router_rejects_non_loopback_bind_addresses() {
    let err = parse_listen_addr("0.0.0.0:8080").expect_err("must reject 0.0.0.0");
    assert!(
        matches!(err, RouterError::NonLoopbackListenAddr(_)),
        "expected NonLoopbackListenAddr, got {err:?}"
    );
    let dir = short_private_dir();
    let policy = RouterPolicy::new(dir.path())
        .without_bearer_auth()
        .with_listen(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
    assert!(
        matches!(
            McpRouter::bind(policy),
            Err(RouterError::NonLoopbackListenAddr(_))
        ),
        "McpRouter::bind must fail closed on non-loopback address"
    );
}

#[test]
fn router_enforces_host_origin_and_bearer_defenses() {
    let dir = short_private_dir();
    let kiban_dir = create_private_subdir(dir.path(), "kiban");
    let _backend =
        RunningUdsServer::spawn(kiban_dir.join("kiban-mcp.sock"), McpServerConfig::new());

    let router = RunningRouter::spawn(RouterPolicy::new(dir.path()));
    let token = router.token.as_deref().expect("bearer token provisioned");
    let payload = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#;

    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[
            ("Host".to_owned(), "evil.example:80".to_owned()),
            bearer_header(token),
        ],
        payload,
    );
    assert_eq!(h.status, 403, "wrong Host rejected with 403");

    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[
            host_header(router.addr),
            ("Origin".to_owned(), "https://evil.example".to_owned()),
            bearer_header(token),
        ],
        payload,
    );
    assert_eq!(h.status, 403, "disallowed Origin rejected with 403");

    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[host_header(router.addr)],
        payload,
    );
    assert_eq!(h.status, 401, "missing bearer token rejected with 401");

    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[host_header(router.addr), bearer_header("wrong-token")],
        payload,
    );
    assert_eq!(h.status, 401, "wrong bearer token rejected with 401");

    let localhost_host = (
        "Host".to_owned(),
        format!("localhost:{}", router.addr.port()),
    );
    let (h, body) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[localhost_host, bearer_header(token)],
        payload,
    );
    assert_eq!(h.status, 200, "valid request proxied to backend");
    let reply: Value = serde_json::from_slice(&body).expect("decode proxied JSON");
    assert_eq!(
        reply["result"]["method"], "tools/call",
        "backend handled call"
    );
}

#[test]
fn router_enforces_path_allowlist_and_discovery_lifecycle() {
    let dir = short_private_dir();
    let kiban_dir = create_private_subdir(dir.path(), "kiban");
    let _backend =
        RunningUdsServer::spawn(kiban_dir.join("kiban-mcp.sock"), McpServerConfig::new());

    let policy = RouterPolicy::new(dir.path())
        .with_allowed_tools(vec![ToolName::try_from("kiban").expect("valid tool")]);
    let discovery_path = dir.path().join("router.json");
    let router = RunningRouter::spawn(policy);
    let token = router.token.as_deref().expect("bearer token provisioned");

    let meta = fs::metadata(&discovery_path).expect("discovery file exists");
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "discovery is 0600"
    );
    let raw_disc = fs::read_to_string(&discovery_path).expect("read discovery");
    assert!(
        !raw_disc.contains(token),
        "discovery file must never contain bearer token"
    );
    let parsed_disc: RouterDiscovery = serde_json::from_str(&raw_disc).expect("parse discovery");
    assert_eq!(
        parsed_disc.listen,
        router.addr.to_string(),
        "discovery listen matches"
    );

    let payload = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/..%2Fother",
        &[host_header(router.addr), bearer_header(token)],
        payload,
    );
    assert_eq!(h.status, 400, "percent-encoded traversal rejected with 400");

    let (h, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/other",
        &[host_header(router.addr), bearer_header(token)],
        payload,
    );
    assert_eq!(h.status, 403, "unlisted tool rejected with 403");

    router.stop();
    assert!(!discovery_path.exists(), "discovery file cleaned on exit");
}

#[test]
fn router_rejects_symlink_escape_and_proxies_live_sse_stream() {
    let dir = short_private_dir();
    let outside = short_private_dir();
    let kiban_dir = create_private_subdir(dir.path(), "kiban");
    let _backend =
        RunningUdsServer::spawn(kiban_dir.join("kiban-mcp.sock"), McpServerConfig::new());

    symlink(outside.path(), dir.path().join("escape")).expect("create escape symlink");

    let policy = RouterPolicy::new(dir.path())
        .allow_origin("https://trusted.local")
        .without_bearer_auth();
    let router = RunningRouter::spawn(policy);

    let (esc_head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/escape",
        &[host_header(router.addr)],
        br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(esc_head.status, 400, "symlink escape rejected with 400");

    let (sse_head, leftover, mut stream) = tcp_request_stream(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[
            host_header(router.addr),
            ("Origin".to_owned(), "https://trusted.local".to_owned()),
        ],
        br#"{"jsonrpc":"2.0","id":9,"method":"tools/stream"}"#,
    );
    assert_eq!(sse_head.status, 200, "SSE proxy returns 200");
    assert!(
        sse_head.is_event_stream(),
        "SSE proxy preserves text/event-stream"
    );
    let mut events = Vec::new();
    read_sse_stream(&leftover, &mut stream, 65_536, |ev| {
        events.push(ev);
        Ok(())
    })
    .expect("read proxied SSE events");
    assert_eq!(events.len(), 2, "both SSE events streamed through router");
    assert_eq!(
        events[0].event.as_deref(),
        Some("message"),
        "event name kept"
    );
    assert_eq!(events[1].id.as_deref(), Some("2"), "event id kept");

    let raw_smuggle = format!(
        "POST /mcp/kiban HTTP/1.1\r\nHost: {}\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        router.addr
    );
    let reply = tcp_raw(router.addr, raw_smuggle.as_bytes());
    assert!(
        reply.starts_with("HTTP/1.1 400 "),
        "smuggled request rejected with 400 (got {reply})"
    );
}

#[test]
fn router_accepts_ipv6_loopback_host_header_when_ipv6_available() {
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
    if TcpListener::bind(v6_addr).is_err() {
        return;
    }
    let dir = short_private_dir();
    let kiban_dir = create_private_subdir(dir.path(), "kiban");
    let _backend =
        RunningUdsServer::spawn(kiban_dir.join("kiban-mcp.sock"), McpServerConfig::new());

    let policy = RouterPolicy::new(dir.path())
        .with_listen(v6_addr)
        .without_bearer_auth()
        .without_discovery_file();
    let router = RunningRouter::spawn(policy);
    let v6_host = format!("[::1]:{}", router.addr.port());
    let (head, _) = tcp_request(
        router.addr,
        "POST",
        "/mcp/kiban",
        &[("Host".to_owned(), v6_host)],
        br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(head.status, 200, "bound IPv6 loopback Host header accepted");
}

#[test]
fn router_exits_cleanly_after_idle_timeout() {
    let dir = short_private_dir();
    let discovery_path = dir.path().join("router.json");
    let policy = RouterPolicy::new(dir.path())
        .without_bearer_auth()
        .with_limits(HttpLimits::default().with_idle_timeout(Duration::from_millis(80)));
    let router = McpRouter::bind(policy).expect("bind idle router");
    assert!(discovery_path.exists(), "discovery written on bind");
    let shutdown = Shutdown::new();
    router.serve(&shutdown).expect("router exits on idle");
    assert!(!discovery_path.exists(), "discovery cleaned on idle exit");
}

#[test]
fn uds_server_exits_after_idle_timeout_following_completed_requests() {
    let dir = short_private_dir();
    let sock = dir.path().join("idle-mcp.sock");
    let listener = bind_private_socket(&sock).expect("bind private idle MCP socket");
    let config = McpServerConfig::new()
        .with_limits(HttpLimits::default().with_idle_timeout(Duration::from_millis(80)));
    let server = McpUdsServer::new(TestMcpHandler::default(), config);
    let shutdown = Shutdown::new();
    let stop = shutdown.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let res = server.serve(&listener, &stop);
        let _ = done_tx.send(res);
    });

    // A request slower than idle_timeout must finish cleanly without early
    // exit.
    let slow = br#"{"jsonrpc":"2.0","id":1,"method":"tools/slow","params":{"delay_ms":180}}"#;
    let started = Instant::now();
    let (head, _) = uds_request(&sock, "POST", &[], slow);
    assert_eq!(head.status, 200, "in-flight slow request completes");
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "slow request ran past idle_timeout without aborting server"
    );

    // Once in_flight drops 1 -> 0, the drain wake pipe arms idle_timeout
    // promptly.
    match done_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(res) => res.expect("UDS server exited cleanly after idle"),
        Err(err) => {
            shutdown.request();
            let _ = handle.join();
            panic!("UDS server hung after request completed instead of exiting on idle: {err}");
        }
    }
    handle.join().expect("join idle UDS server thread");
}

#[test]
fn router_exits_after_idle_timeout_following_proxied_requests() {
    let dir = short_private_dir();
    let kiban_dir = create_private_subdir(dir.path(), "kiban");
    let _backend =
        RunningUdsServer::spawn(kiban_dir.join("kiban-mcp.sock"), McpServerConfig::new());

    let discovery_path = dir.path().join("router.json");
    let policy = RouterPolicy::new(dir.path())
        .without_bearer_auth()
        .with_limits(HttpLimits::default().with_idle_timeout(Duration::from_millis(80)));
    let router = McpRouter::bind(policy).expect("bind idle router");
    let addr = router.local_addr();
    let shutdown = Shutdown::new();
    let stop = shutdown.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let res = router.serve(&stop);
        let _ = done_tx.send(res);
    });

    // Proxied request exceeding idle_timeout must succeed before idle exit
    // fires.
    let slow = br#"{"jsonrpc":"2.0","id":2,"method":"tools/slow","params":{"delay_ms":180}}"#;
    let (head, _) = tcp_request(addr, "POST", "/mcp/kiban", &[host_header(addr)], slow);
    assert_eq!(head.status, 200, "proxied slow request completes");

    match done_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(res) => res.expect("router exited cleanly after idle"),
        Err(err) => {
            shutdown.request();
            let _ = handle.join();
            panic!("router hung after proxied request completed instead of exiting on idle: {err}");
        }
    }
    handle.join().expect("join idle router thread");
    assert!(
        !discovery_path.exists(),
        "discovery cleaned after idle exit following proxied request"
    );
}
