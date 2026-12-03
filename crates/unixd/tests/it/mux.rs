//! Persistent `Mux` sessions, backpressure, coalescing, protocol handoff,
//! peer-UID checks, idle exit, signal drain, and `ReconnectingLink`.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Signal, getpid, kill_process};
use serde::{Deserialize, Serialize};
use unixd::{
    ClientId, ConnectError, ConnectOutcome, Connector, HubHandle, Lifecycle, Limits, LinkConfig,
    LinkEvent, ListenerSource, Mux, Protocol, ReconnectingLink, Refuse, SessionHandler, Shutdown,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ClientMsg {
    Ping(u64),
    Broadcast(String),
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ServerMsg {
    Pong(u64),
    Notice(String),
    Snapshot { key: String, seq: u64 },
}

struct TestHandler {
    connected: Arc<AtomicUsize>,
    disconnected: Arc<AtomicUsize>,
    idled: Arc<AtomicUsize>,
    drained: Arc<AtomicBool>,
    admitted: Arc<Mutex<Vec<ClientId>>>,
    reject_meta: Option<String>,
}

impl TestHandler {
    fn new() -> Self {
        Self {
            connected: Arc::new(AtomicUsize::new(0)),
            disconnected: Arc::new(AtomicUsize::new(0)),
            idled: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(AtomicBool::new(false)),
            admitted: Arc::new(Mutex::new(Vec::new())),
            reject_meta: None,
        }
    }
}

impl SessionHandler for TestHandler {
    type HelloMeta = String;
    type WelcomeMeta = u64;
    type ClientMsg = ClientMsg;
    type ServerMsg = ServerMsg;

    fn on_connect(
        &mut self,
        _hub: &HubHandle<ServerMsg>,
        id: ClientId,
        meta: String,
    ) -> Result<u64, Refuse> {
        if self.reject_meta.as_deref() == Some(meta.as_str()) {
            return Err(Refuse);
        }
        self.connected.fetch_add(1, Ordering::SeqCst);
        self.admitted.lock().unwrap().push(id);
        Ok(id.get())
    }

    fn on_message(&mut self, hub: &HubHandle<ServerMsg>, id: ClientId, message: ClientMsg) {
        match message {
            ClientMsg::Ping(n) => {
                let _ = hub.send(id, ServerMsg::Pong(n));
            }
            ClientMsg::Broadcast(text) => {
                hub.broadcast(&ServerMsg::Notice(text));
            }
            ClientMsg::Shutdown => {
                hub.shutdown();
            }
        }
    }

    fn on_disconnect(&mut self, _hub: &HubHandle<ServerMsg>, _id: ClientId) {
        self.disconnected.fetch_add(1, Ordering::SeqCst);
    }

    fn on_idle(&mut self, _hub: &HubHandle<ServerMsg>) {
        self.idled.fetch_add(1, Ordering::SeqCst);
    }

    fn on_drain(&mut self, _hub: &HubHandle<ServerMsg>) {
        self.drained.store(true, Ordering::SeqCst);
    }
}

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxd-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[test]
fn mux_round_trip_broadcast_and_idle_callback() {
    let dir = short_tempdir();
    let socket = dir.path().join("mux.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let handler = TestHandler::new();
    let idled = Arc::clone(&handler.idled);
    let disconnected = Arc::clone(&handler.disconnected);
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: true,
        },
        shutdown.clone(),
    )
    .unwrap();
    let hub = mux.hub();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let connector = Connector::new(&socket, Protocol::new(1));
    let ConnectOutcome::Welcomed {
        client: mut first,
        welcome: id1,
    } = connector
        .connect::<String, u64>(&"win-1".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome for first client");
    };
    let ConnectOutcome::Welcomed {
        client: mut second,
        welcome: id2,
    } = connector
        .connect::<String, u64>(&"win-2".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome for second client");
    };
    assert_ne!(id1, id2);
    assert_eq!(hub.client_count(), 2);

    first
        .send(&ClientMsg::Ping(42), Some(Duration::from_secs(2)))
        .unwrap();
    let reply: ServerMsg = first.recv(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(reply, ServerMsg::Pong(42));

    first
        .send(
            &ClientMsg::Broadcast("hello".to_owned()),
            Some(Duration::from_secs(2)),
        )
        .unwrap();
    assert_eq!(
        first
            .recv::<ServerMsg>(Some(Duration::from_secs(2)))
            .unwrap(),
        ServerMsg::Notice("hello".to_owned())
    );
    assert_eq!(
        second
            .recv::<ServerMsg>(Some(Duration::from_secs(2)))
            .unwrap(),
        ServerMsg::Notice("hello".to_owned())
    );

    drop(first);
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(2);
    while idled.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(disconnected.load(Ordering::SeqCst), 2);
    assert_eq!(idled.load(Ordering::SeqCst), 1);

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn mux_coalesces_snapshots_and_evicts_slow_clients() {
    let dir = short_tempdir();
    let socket = dir.path().join("backpressure.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let limits = Limits {
        client_queue: 4,
        ..Limits::default()
    };
    let handler = TestHandler::new();
    let admitted = Arc::clone(&handler.admitted);
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        limits,
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let hub = mux.hub();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let connector = Connector::new(&socket, Protocol::new(1));
    let ConnectOutcome::Welcomed {
        client: mut reader,
        welcome: _,
    } = connector
        .connect::<String, u64>(&"reader".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome");
    };
    let ConnectOutcome::Welcomed {
        client: _stalled,
        welcome: _,
    } = connector
        .connect::<String, u64>(&"stalled".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome");
    };
    let (reader_id, stalled_id) = {
        let ids = admitted.lock().unwrap();
        (ids[0], ids[1])
    };

    // Coalescing updates for the same key replace in-place without overflowing.
    for seq in 1..=20 {
        let alive = hub.offer_coalesced(
            reader_id,
            |msg| matches!(msg, ServerMsg::Snapshot { key, seq: _ } if key == "a"),
            ServerMsg::Snapshot {
                key: "a".to_owned(),
                seq,
            },
        );
        assert!(alive);
    }

    // Overflowing the stalled client drops it without affecting the reader.
    let big = "x".repeat(64 * 1024);
    for _ in 0..32 {
        let _ = hub.send(stalled_id, ServerMsg::Notice(big.clone()));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while hub.client_count() > 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.client_count(), 1);

    reader
        .send(&ClientMsg::Ping(7), Some(Duration::from_secs(2)))
        .unwrap();
    let mut snapshots = 0_usize;
    loop {
        match reader
            .recv::<ServerMsg>(Some(Duration::from_secs(2)))
            .unwrap()
        {
            ServerMsg::Snapshot { key, seq: _ } => {
                assert_eq!(key, "a");
                snapshots += 1;
            }
            ServerMsg::Pong(7) => break,
            other @ (ServerMsg::Pong(_) | ServerMsg::Notice(_)) => {
                panic!("unexpected message: {other:?}")
            }
        }
    }
    assert!(
        snapshots >= 1,
        "at least one coalesced snapshot must arrive"
    );

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn mux_rejects_peer_uid_mismatch_before_reading() {
    let dir = short_tempdir();
    let socket = dir.path().join("peer.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let handler = TestHandler::new();
    let connected = Arc::clone(&handler.connected);
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
        },
        shutdown.clone(),
    )
    .unwrap()
    .with_expected_uid(u32::MAX - 1);
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(br#"{"protocol":1,"meta":"hi"}"#).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert!(reply.is_empty(), "mismatched peer must receive no reply");
    assert_eq!(connected.load(Ordering::SeqCst), 0);

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn mux_closes_oversize_frame_without_reply() {
    let dir = short_tempdir();
    let socket = dir.path().join("cap.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let limits = Limits {
        max_frame_bytes: 512,
        ..Limits::default()
    };
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        TestHandler::new(),
        Protocol::new(1),
        limits,
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let mut stream = UnixStream::connect(&socket).unwrap();
    let _ = stream.write_all(&vec![b'x'; 4096]);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert_eq!(reply, b"");

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn protocol_refusal_distinguishes_newer_older_and_handler_refuse() {
    let dir = short_tempdir();
    let socket = dir.path().join("proto.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let mut handler = TestHandler::new();
    handler.reject_meta = Some("blocked".to_owned());
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(2),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let older = Connector::new(&socket, Protocol::new(1));
    assert!(matches!(
        older
            .connect::<String, u64>(&"old".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::DaemonNewer { daemon_protocol } if daemon_protocol == Protocol::new(2)
    ));

    let newer = Connector::new(&socket, Protocol::new(3));
    assert!(matches!(
        newer
            .connect::<String, u64>(&"new".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::DaemonOlder { daemon_protocol } if daemon_protocol == Protocol::new(2)
    ));

    let same = Connector::new(&socket, Protocol::new(2));
    assert!(matches!(
        same.connect::<String, u64>(&"blocked".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::Refused
    ));

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn mux_exits_after_idle_timeout() {
    let dir = short_tempdir();
    let socket = dir.path().join("idle.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let mux = Mux::new(
        TestHandler::new(),
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::from_millis(120),
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: true,
        },
        Shutdown::new(),
    )
    .unwrap();
    let start = Instant::now();
    mux.run(ListenerSource::Bound(listener)).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(100));
}

#[test]
fn mux_drains_cleanly_on_sigterm() {
    let dir = short_tempdir();
    let socket = dir.path().join("sig.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let handler = TestHandler::new();
    let drained = Arc::clone(&handler.drained);
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
        },
        Shutdown::new(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());
    thread::sleep(Duration::from_millis(50));
    kill_process(getpid(), Signal::TERM).unwrap();
    server.join().unwrap();
    assert!(drained.load(Ordering::SeqCst));
}

#[test]
fn reconnecting_link_connects_exchanges_messages_and_closes_cleanly() {
    let dir = short_tempdir();
    let socket = dir.path().join("link.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let shutdown = Shutdown::new();
    let mux = Mux::new(
        TestHandler::new(),
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let (ev_tx, ev_rx) = mpsc::channel();
    let link = ReconnectingLink::start::<String, u64, ClientMsg, ServerMsg>(
        Connector::new(&socket, Protocol::new(1)),
        LinkConfig {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(100),
            write_timeout: Duration::from_secs(2),
        },
        || "window".to_owned(),
        |_, _| false,
        move |event| {
            let _ = ev_tx.send(event);
            true
        },
    );

    let connected = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(connected, LinkEvent::Connected(_)));

    assert!(link.send(ClientMsg::Ping(99)));
    let pong = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(pong, LinkEvent::Message(ServerMsg::Pong(99))));

    link.close();
    shutdown.request();
    server.join().unwrap();
}

#[test]
fn unavailable_socket_returns_unavailable_without_waiting() {
    let dir = short_tempdir();
    let missing = dir.path().join("missing.sock");
    let start = Instant::now();
    let err = Connector::new(&missing, Protocol::new(1))
        .with_deadline(Duration::from_secs(5))
        .connect::<String, u64>(&"x".to_owned(), |_, _| false)
        .unwrap_err();
    assert!(matches!(err, ConnectError::Unavailable));
    assert!(start.elapsed() < Duration::from_secs(1));
}
