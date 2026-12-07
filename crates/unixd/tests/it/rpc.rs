//! Synchronous one-shot RPC, `ProtocolRange` negotiation, fault propagation,
//! and daemon versus direct `unixd-cache` equivalence.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{fmt, thread};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use unixd::{
    Failure, Lifecycle, Limits, ListenerSource, PeerPolicy, Protocol, ProtocolRange, RpcClient,
    RpcError, RpcHandler, RpcServer, Shutdown, SingleFlight,
};
use unixd_cache::{Cache, Key, Limits as CacheLimits, Lookup, Policy};

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxr-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[derive(Debug, Serialize, Deserialize)]
enum Req {
    Echo(String),
    Fail,
    Slow(u64),
    Fetch(String),
}

#[derive(Debug)]
struct AppErr {
    code: &'static str,
    retryable: bool,
    status: u16,
}

impl fmt::Display for AppErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "upstream status {}", self.status)
    }
}

impl Failure for AppErr {
    fn code(&self) -> &'static str {
        self.code
    }

    fn retryable(&self) -> bool {
        self.retryable
    }

    fn details(&self) -> Option<Value> {
        Some(serde_json::json!({ "status": self.status }))
    }
}

struct Handler {
    cache: Cache,
    flights: SingleFlight<String, String, String>,
    upstream_calls: Arc<AtomicUsize>,
}

impl RpcHandler for Handler {
    type Request = Req;
    type Response = String;
    type Error = AppErr;

    fn handle(&self, request: Req) -> Result<String, AppErr> {
        match request {
            Req::Echo(text) => Ok(text),
            Req::Fail => Err(AppErr {
                code: "upstream_timeout",
                retryable: true,
                status: 504,
            }),
            Req::Slow(ms) => {
                thread::sleep(Duration::from_millis(ms));
                Ok("done".to_owned())
            }
            Req::Fetch(query) => {
                let key = Key::builder("search")
                    .part("query", &query)
                    .unwrap()
                    .build();
                if let Lookup::Fresh(cached) = self.cache.lookup::<String>(&key).unwrap() {
                    return Ok(cached.value);
                }
                let result = self
                    .flights
                    .run(&query, || {
                        let lock = self.cache.lock(&key).unwrap();
                        if let Lookup::Fresh(cached) = lock.lookup::<String>().unwrap() {
                            return Ok(cached.value);
                        }
                        let n = self.upstream_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let value = format!("val:{query}:{n}");
                        lock.store(
                            &value,
                            Policy::new(Duration::from_mins(1), Duration::from_mins(5)),
                        )
                        .unwrap();
                        Ok(value)
                    })
                    .unwrap();
                Ok(result)
            }
        }
    }
}

#[test]
fn rpc_range_faults_timeout_and_cache_equivalence() {
    let dir = short_tempdir();
    let sock = dir.path().join("rpc.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let cache_root = dir.path().join("cache");
    let cache = Cache::open(&cache_root, 1, CacheLimits::default()).unwrap();
    let upstream_calls = Arc::new(AtomicUsize::new(0));

    let handler = Handler {
        cache,
        flights: SingleFlight::new(),
        upstream_calls: Arc::clone(&upstream_calls),
    };
    let shutdown = Shutdown::new();
    let range = ProtocolRange::try_new(Protocol::new(2), Protocol::new(3)).unwrap();
    let server = RpcServer::new(handler, range, Limits::default());
    let server_shutdown = shutdown.clone();
    let thread = thread::spawn(move || {
        server
            .serve(
                ListenerSource::Bound(listener),
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(2),
                    reclaim_on_idle: false,
                    reclaim_on_pressure: false,
                },
                &server_shutdown,
            )
            .unwrap();
    });

    let client = RpcClient::new(&sock, Protocol::new(2));
    assert_eq!(
        client
            .call::<Req, String>(&Req::Echo("hello".to_owned()))
            .unwrap(),
        "hello"
    );

    let err = client.call::<Req, String>(&Req::Fail).unwrap_err();
    let RpcError::Remote(fault) = err else {
        panic!("expected Remote fault, got {err:?}");
    };
    assert_eq!(fault.code, "upstream_timeout");
    assert!(fault.retryable);
    assert_eq!(fault.details, Some(serde_json::json!({ "status": 504 })));

    let old = RpcClient::new(&sock, Protocol::new(1));
    let mismatch = old
        .call::<Req, String>(&Req::Echo("x".to_owned()))
        .unwrap_err();
    assert!(matches!(
        mismatch,
        RpcError::Remote(f) if f.code == "unsupported_protocol"
    ));

    let timed_out = RpcClient::new(&sock, Protocol::new(2))
        .with_deadline(Duration::from_millis(80))
        .call::<Req, String>(&Req::Slow(300))
        .unwrap_err();
    assert!(matches!(timed_out, RpcError::Timeout));

    // Daemon and direct cache paths share identical entries.
    let from_daemon = client
        .call::<Req, String>(&Req::Fetch("rust".to_owned()))
        .unwrap();
    assert_eq!(from_daemon, "val:rust:1");
    assert_eq!(upstream_calls.load(Ordering::SeqCst), 1);

    let direct_cache = Cache::open(&cache_root, 1, CacheLimits::default()).unwrap();
    let key = Key::builder("search")
        .part("query", "rust")
        .unwrap()
        .build();
    let Lookup::Fresh(direct) = direct_cache.lookup::<String>(&key).unwrap() else {
        panic!("expected fresh cache entry");
    };
    assert_eq!(direct.value, from_daemon);

    shutdown.request();
    thread.join().unwrap();
}

#[test]
fn rpc_peer_policy_closes_unauthorized_client_with_zero_bytes_written() {
    let dir = short_tempdir();
    let sock = dir.path().join("policy.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let cache = Cache::open(dir.path().join("cache"), 1, CacheLimits::default()).unwrap();
    let upstream_calls = Arc::new(AtomicUsize::new(0));
    let handler = Handler {
        cache,
        flights: SingleFlight::new(),
        upstream_calls: Arc::clone(&upstream_calls),
    };
    let shutdown = Shutdown::new();
    let server = RpcServer::new(handler, Protocol::new(1), Limits::default())
        .with_peer_policy(PeerPolicy::RequireTeamId("TEAM000000".to_owned()));
    let server_shutdown = shutdown.clone();
    let thread = thread::spawn(move || {
        server
            .serve(
                ListenerSource::Bound(listener),
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(1),
                    reclaim_on_idle: false,
                    reclaim_on_pressure: false,
                },
                &server_shutdown,
            )
            .unwrap();
    });

    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let _ = stream.write_all(br#"{"protocol":1,"id":1,"body":{"Echo":"hi"}}"#);
    let _ = stream.write_all(b"\n");
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    assert_eq!(reply, b"", "unauthorized peer must receive zero bytes");
    assert_eq!(upstream_calls.load(Ordering::SeqCst), 0);

    shutdown.request();
    thread.join().unwrap();
}
