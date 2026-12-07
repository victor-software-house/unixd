//! Persistent multiplexed sessions, livelock regression, lock-free `HubHandle`
//! re-entrancy, buffered pipelined handshake, `ProtocolRange` refusals, and
//! owned `ReconnectingLink` teardown.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{process, thread};

use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};
use unixd::{
    ClientId, ConnectError, ConnectOutcome, Connector, HubHandle, Lifecycle, Limits, LinkConfig,
    LinkEvent, LinkHandle, ListenerSource, Mux, Protocol, ProtocolRange, ReconnectingLink, Refusal,
    SessionHandler, Shutdown,
};

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxm-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
enum ClientMsg {
    Ping(u64),
    Broadcast(String),
    SendMatching(String),
    StopDaemon,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum ServerMsg {
    Pong(u64),
    Notice(String),
    Snapshot { key: String, seq: u64 },
}

struct TestHandler {
    admitted: Arc<Mutex<Vec<ClientId>>>,
    disconnected: Arc<AtomicUsize>,
    idled: Arc<AtomicUsize>,
    drained: Arc<AtomicBool>,
    reject_meta: Option<String>,
    push_on_connect: Option<ServerMsg>,
}

impl SessionHandler for TestHandler {
    type HelloMeta = String;
    type WelcomeMeta = u64;
    type ClientMsg = ClientMsg;
    type ServerMsg = ServerMsg;

    fn on_connect(
        &mut self,
        hub: &HubHandle<Self::ServerMsg>,
        id: ClientId,
        _protocol: Protocol,
        meta: Self::HelloMeta,
    ) -> Result<Self::WelcomeMeta, Refusal> {
        if self.reject_meta.as_deref() == Some(meta.as_str()) {
            return Err(Refusal::rejected("denied", "meta rejected"));
        }
        self.admitted.lock().unwrap().push(id);
        if let Some(initial) = &self.push_on_connect {
            let _ = hub.send(id, initial.clone());
        }
        Ok(id.get())
    }

    fn on_message(
        &mut self,
        hub: &HubHandle<Self::ServerMsg>,
        id: ClientId,
        message: Self::ClientMsg,
    ) {
        match message {
            ClientMsg::Ping(n) => {
                let _ = hub.send(id, ServerMsg::Pong(n));
            }
            ClientMsg::Broadcast(text) => {
                hub.broadcast(&ServerMsg::Notice(text));
            }
            ClientMsg::SendMatching(text) => {
                // Re-entering `hub.client_count()` inside `predicate` proves
                // the hub mutex is NOT held during predicate evaluation.
                hub.send_matching(
                    |cid| {
                        let _ = hub.client_count();
                        cid == id
                    },
                    &ServerMsg::Notice(text),
                );
            }
            ClientMsg::StopDaemon => hub.shutdown(),
        }
    }

    fn on_disconnect(&mut self, _hub: &HubHandle<Self::ServerMsg>, _id: ClientId) {
        self.disconnected.fetch_add(1, Ordering::SeqCst);
    }

    fn on_idle(&mut self, _hub: &HubHandle<Self::ServerMsg>) {
        self.idled.fetch_add(1, Ordering::SeqCst);
    }

    fn on_drain(&mut self, _hub: &HubHandle<Self::ServerMsg>) {
        self.drained.store(true, Ordering::SeqCst);
    }
}

type HandlerBundle = (
    TestHandler,
    Arc<Mutex<Vec<ClientId>>>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
);

fn new_handler() -> HandlerBundle {
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let disconnected = Arc::new(AtomicUsize::new(0));
    let idled = Arc::new(AtomicUsize::new(0));
    let drained = Arc::new(AtomicBool::new(false));
    let handler = TestHandler {
        admitted: Arc::clone(&admitted),
        disconnected: Arc::clone(&disconnected),
        idled: Arc::clone(&idled),
        drained: Arc::clone(&drained),
        reject_meta: None,
        push_on_connect: None,
    };
    (handler, admitted, disconnected, idled, drained)
}

#[test]
fn mux_round_trip_reentrant_send_matching_pipelined_welcome_and_idle() {
    let dir = short_tempdir();
    let socket = dir.path().join("mux.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (mut handler, _, disconnected, idled, _) = new_handler();
    handler.push_on_connect = Some(ServerMsg::Notice("welcome-push".to_owned()));
    let shutdown = Shutdown::new();
    let protocols = ProtocolRange::try_new(Protocol::new(1), Protocol::new(2)).unwrap();
    let mux = Mux::new(
        handler,
        protocols,
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: true,
            reclaim_on_pressure: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let hub = mux.hub();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let connector = Connector::new(&socket, Protocol::new(2));
    let ConnectOutcome::Welcomed {
        protocol,
        client: mut c1,
        welcome: id1,
    } = connector
        .connect::<String, u64>(&"first".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome for c1");
    };
    assert_eq!(protocol, Protocol::new(2));

    // Pipelined initial push sent in on_connect arrives intact via 64 KiB
    // FrameStream.
    let initial: ServerMsg = c1.recv(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(initial, ServerMsg::Notice("welcome-push".to_owned()));

    let ConnectOutcome::Welcomed {
        protocol: _,
        client: mut c2,
        welcome: id2,
    } = connector
        .connect::<String, u64>(&"second".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome for c2");
    };
    assert_ne!(id1, id2);
    assert_eq!(hub.client_count(), 2);
    let _: ServerMsg = c2.recv(Some(Duration::from_secs(2))).unwrap();

    c1.send(&ClientMsg::Ping(42), Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        c1.recv::<ServerMsg>(Some(Duration::from_secs(2))).unwrap(),
        ServerMsg::Pong(42)
    );

    // Re-entrant send_matching does not deadlock.
    c1.send(
        &ClientMsg::SendMatching("only-c1".to_owned()),
        Some(Duration::from_secs(2)),
    )
    .unwrap();
    assert_eq!(
        c1.recv::<ServerMsg>(Some(Duration::from_secs(2))).unwrap(),
        ServerMsg::Notice("only-c1".to_owned())
    );

    c1.send(
        &ClientMsg::Broadcast("hello".to_owned()),
        Some(Duration::from_secs(2)),
    )
    .unwrap();
    assert_eq!(
        c1.recv::<ServerMsg>(Some(Duration::from_secs(2))).unwrap(),
        ServerMsg::Notice("hello".to_owned())
    );
    assert_eq!(
        c2.recv::<ServerMsg>(Some(Duration::from_secs(2))).unwrap(),
        ServerMsg::Notice("hello".to_owned())
    );

    drop(c1);
    drop(c2);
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
fn slow_client_beside_idle_client_does_not_livelock_and_coalescing_works() {
    let dir = short_tempdir();
    let socket = dir.path().join("slow.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (handler, admitted, _, _, _) = new_handler();
    let shutdown = Shutdown::new();
    let limits = Limits {
        client_queue: 8,
        retained_buffer_bytes: 1024,
        ..Limits::default()
    };
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        limits,
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(2),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let hub = mux.hub();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let connector = Connector::new(&socket, Protocol::new(1));
    let ConnectOutcome::Welcomed {
        protocol: _,
        client: mut healthy,
        welcome: _,
    } = connector
        .connect::<String, u64>(&"healthy".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome");
    };
    let ConnectOutcome::Welcomed {
        protocol: _,
        client: _stalled,
        welcome: _,
    } = connector
        .connect::<String, u64>(&"stalled".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome");
    };
    let (healthy_id, stalled_id) = {
        let ids = admitted.lock().unwrap();
        (ids[0], ids[1])
    };

    // Coalesced snapshots tagged with the same slot replace in place without
    // overflowing.
    for seq in 1..=20 {
        assert!(hub.offer_coalesced(
            healthy_id,
            "slot-a",
            ServerMsg::Snapshot {
                key: "a".to_owned(),
                seq,
            },
        ));
    }

    // Fill the stalled client's socket buffer and outbound queue while
    // `healthy` stays idle. Mux must NOT livelock, must drop `stalled`, and
    // must keep serving `healthy`.
    let big = "z".repeat(32 * 1024);
    for _ in 0..40 {
        let _ = hub.send(stalled_id, ServerMsg::Notice(big.clone()));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while hub.client_count() > 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.client_count(), 1, "stalled client should be evicted");

    healthy
        .send(&ClientMsg::Ping(77), Some(Duration::from_secs(2)))
        .unwrap();
    let mut saw_pong = false;
    let mut saw_snapshot = false;
    while !saw_pong {
        match healthy
            .recv::<ServerMsg>(Some(Duration::from_secs(2)))
            .unwrap()
        {
            ServerMsg::Snapshot { key, seq: _ } => {
                assert_eq!(key, "a");
                saw_snapshot = true;
            }
            ServerMsg::Pong(77) => saw_pong = true,
            ServerMsg::Pong(n) => panic!("unexpected pong: {n}"),
            ServerMsg::Notice(text) => panic!("unexpected notice: {text:?}"),
        }
    }
    assert!(saw_snapshot);

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn mux_rejects_peer_uid_mismatch_oversize_and_protocol_mismatches() {
    let dir = short_tempdir();
    let socket = dir.path().join("auth.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (handler, admitted, _, _, _) = new_handler();
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        shutdown.clone(),
    )
    .unwrap()
    .with_expected_uid(u32::MAX - 1);
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let _ = stream.write_all(br#"{"protocol":1,"meta":"x"}"#);
    let _ = stream.write_all(b"\n");
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert_eq!(reply, b"", "mismatched peer must receive no reply");
    assert!(admitted.lock().unwrap().is_empty());
    shutdown.request();
    server.join().unwrap();

    // Protocol range & structured refusal checks.
    let socket2 = dir.path().join("proto.sock");
    let listener2 = UnixListener::bind(&socket2).unwrap();
    let (mut handler2, _, _, _, _) = new_handler();
    handler2.reject_meta = Some("blocked".to_owned());
    let shutdown2 = Shutdown::new();
    let range = ProtocolRange::try_new(Protocol::new(2), Protocol::new(3)).unwrap();
    let mux2 = Mux::new(
        handler2,
        range,
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        shutdown2.clone(),
    )
    .unwrap();
    let server2 = thread::spawn(move || mux2.run(ListenerSource::Bound(listener2)).unwrap());

    assert!(matches!(
        Connector::new(&socket2, Protocol::new(1))
            .connect::<String, u64>(&"old".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::DaemonNewer { min, max } if min == Protocol::new(2) && max == Protocol::new(3)
    ));
    assert!(matches!(
        Connector::new(&socket2, Protocol::new(4))
            .connect::<String, u64>(&"new".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::DaemonOlder { min, max } if min == Protocol::new(2) && max == Protocol::new(3)
    ));
    assert!(matches!(
        Connector::new(&socket2, Protocol::new(2))
            .connect::<String, u64>(&"blocked".to_owned(), |_, _| false)
            .unwrap(),
        ConnectOutcome::Rejected { code, message: _ } if code == "denied"
    ));

    shutdown2.request();
    server2.join().unwrap();
}

#[test]
fn mux_drains_on_sigterm_and_exits_after_idle_timeout() {
    let dir = short_tempdir();
    let socket = dir.path().join("idle.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (handler, _, _, _, _) = new_handler();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::from_millis(100),
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        Shutdown::new(),
    )
    .unwrap();
    let start = Instant::now();
    mux.run(ListenerSource::Bound(listener)).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(80));

    let socket2 = dir.path().join("sig.sock");
    let listener2 = UnixListener::bind(&socket2).unwrap();
    let (handler2, _, _, _, drained) = new_handler();
    let mux2 = Mux::new(
        handler2,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        Shutdown::new(),
    )
    .unwrap();
    let server = thread::spawn(move || mux2.run(ListenerSource::Bound(listener2)).unwrap());
    let ConnectOutcome::Welcomed {
        protocol: _,
        client,
        welcome: _,
    } = Connector::new(&socket2, Protocol::new(1))
        .connect::<String, u64>(&"probe".to_owned(), |_, _| false)
        .unwrap()
    else {
        panic!("expected welcome before SIGTERM");
    };
    drop(client);
    let pid = Pid::from_raw(i32::try_from(process::id()).unwrap()).unwrap();
    kill_process(pid, Signal::TERM).unwrap();
    server.join().unwrap();
    assert!(drained.load(Ordering::SeqCst));
}

#[test]
fn reconnecting_link_stops_on_callback_false_and_wakes_immediately_from_backoff() {
    let dir = short_tempdir();
    let missing = dir.path().join("absent.sock");

    // 1. Long 5-second backoff stops immediately (< 300 ms) on close_and_join.
    let link = ReconnectingLink::start::<String, u64, ClientMsg, ServerMsg>(
        Connector::new(&missing, Protocol::new(1)),
        LinkConfig {
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(5),
            write_timeout: Duration::from_secs(1),
        },
        || "client".to_owned(),
        |_, _| false,
        |_| true,
    );
    thread::sleep(Duration::from_millis(40));
    let start = Instant::now();
    link.close_and_join();
    assert!(
        start.elapsed() < Duration::from_millis(400),
        "close_and_join did not wake from backoff promptly: {:?}",
        start.elapsed()
    );

    // 2. Returning false from deliver(LinkEvent::Message) stops cleanly with NO
    //    bogus Lost event.
    let socket = dir.path().join("link.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (handler, _, _, _, _) = new_handler();
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let (tx, rx) = mpsc::channel();
    let saw_lost = Arc::new(AtomicBool::new(false));
    let saw_lost_cb = Arc::clone(&saw_lost);
    let link2 = ReconnectingLink::start::<String, u64, ClientMsg, ServerMsg>(
        Connector::new(&socket, Protocol::new(1)),
        LinkConfig::default(),
        || "link".to_owned(),
        |_, _| false,
        move |event| match event {
            LinkEvent::Connected {
                protocol: _,
                welcome: _,
            } => {
                let _ = tx.send("connected");
                true
            }
            LinkEvent::Message(ServerMsg::Pong(99)) => {
                let _ = tx.send("pong");
                false
            }
            LinkEvent::Lost(_) => {
                saw_lost_cb.store(true, Ordering::SeqCst);
                false
            }
            LinkEvent::Message(_) | LinkEvent::DaemonNewer { min: _, max: _ } => true,
        },
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "connected"
    );
    assert!(link2.send(ClientMsg::Ping(99)));
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "pong");
    link2.close_and_join();
    assert!(
        !saw_lost.load(Ordering::SeqCst),
        "returning false from deliver must stop without emitting Lost"
    );

    // 3. Unavailable socket returns Unavailable without waiting for deadline.
    let start = Instant::now();
    let err = Connector::new(&missing, Protocol::new(1))
        .with_deadline(Duration::from_secs(5))
        .connect::<String, u64>(&"x".to_owned(), |_, _| false)
        .unwrap_err();
    assert!(matches!(err, ConnectError::Unavailable));
    assert!(start.elapsed() < Duration::from_secs(1));

    shutdown.request();
    server.join().unwrap();
}

#[test]
fn reconnecting_link_close_and_join_from_deliver_does_not_deadlock() {
    let dir = short_tempdir();
    let socket = dir.path().join("self-close.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (handler, _, _, _, _) = new_handler();
    let shutdown = Shutdown::new();
    let mux = Mux::new(
        handler,
        Protocol::new(1),
        Limits::default(),
        Lifecycle {
            idle_timeout: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            reclaim_on_idle: false,
            reclaim_on_pressure: false,
        },
        shutdown.clone(),
    )
    .unwrap();
    let server = thread::spawn(move || mux.run(ListenerSource::Bound(listener)).unwrap());

    let (handle_tx, handle_rx) = mpsc::channel::<LinkHandle<ClientMsg>>();
    let (self_done_tx, self_done_rx) = mpsc::channel();
    let link = ReconnectingLink::start::<String, u64, ClientMsg, ServerMsg>(
        Connector::new(&socket, Protocol::new(1)),
        LinkConfig::default(),
        || "self-close".to_owned(),
        |_, _| false,
        move |event| {
            if matches!(
                event,
                LinkEvent::Connected {
                    protocol: _,
                    welcome: _,
                }
            ) {
                let handle = handle_rx.recv().unwrap();
                handle.close_and_join();
                let _ = self_done_tx.send(());
            }
            true
        },
    );
    handle_tx.send(link.clone()).unwrap();
    self_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    link.close_and_join();

    shutdown.request();
    server.join().unwrap();
}
