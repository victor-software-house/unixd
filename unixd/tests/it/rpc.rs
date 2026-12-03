//! One-shot `RpcServer` + `RpcClient`, error faults, config duration parsing,
//! and cross-mode `unixd-cache` equivalence.

use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{fmt, thread};

use serde::{Deserialize, Serialize};
use unixd::{
    Failure, Lifecycle, Limits, ListenerSource, Protocol, RpcClient, RpcError, RpcHandler,
    RpcServer, Shutdown, SingleFlight,
};
use unixd_cache::{Cache, Key, Limits as CacheLimits, Lookup, Policy};

#[derive(Debug, Serialize, Deserialize)]
enum Req {
    Echo(String),
    Fail,
    Slow,
    Fetch(String),
}

#[derive(Debug)]
struct Boom;

impl fmt::Display for Boom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("upstream timed out")
    }
}

impl Failure for Boom {
    fn code(&self) -> &'static str {
        "upstream_timeout"
    }

    fn retryable(&self) -> bool {
        true
    }

    fn details(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "status": 504 }))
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
    type Error = Boom;

    fn handle(&self, request: Req) -> Result<String, Boom> {
        match request {
            Req::Echo(text) => Ok(text),
            Req::Fail => Err(Boom),
            Req::Slow => {
                thread::sleep(Duration::from_millis(300));
                Ok("slow".to_owned())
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
                            Policy::new(Duration::from_secs(60), Duration::from_secs(300)),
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

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxd-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[test]
fn rpc_round_trip_faults_protocol_mismatch_and_timeout() {
    let dir = short_tempdir();
    let sock = dir.path().join("rpc.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let cache = Cache::open(dir.path().join("cache"), 1, CacheLimits::default()).unwrap();

    let handler = Arc::new(Handler {
        cache,
        flights: SingleFlight::new(),
        upstream_calls: Arc::new(AtomicUsize::new(0)),
    });
    let shutdown = Shutdown::new();
    let server = RpcServer::new(handler, Protocol::new(1), Limits::default());
    let server_shutdown = shutdown.clone();
    let thread = thread::spawn(move || {
        server
            .serve(
                ListenerSource::Bound(listener),
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(2),
                    reclaim_on_idle: false,
                },
                &server_shutdown,
            )
            .unwrap();
    });

    let client = RpcClient::new(&sock, Protocol::new(1));
    let echoed: String = client.call(&Req::Echo("hello".to_owned())).unwrap();
    assert_eq!(echoed, "hello");

    let err = client.call::<_, String>(&Req::Fail).unwrap_err();
    let RpcError::Remote(fault) = err else {
        panic!("expected remote fault, got {err:?}");
    };
    assert_eq!(fault.code, "upstream_timeout");
    assert!(fault.retryable);
    assert_eq!(fault.details, Some(serde_json::json!({ "status": 504 })));

    let wrong_proto = RpcClient::new(&sock, Protocol::new(2));
    let err = wrong_proto
        .call::<_, String>(&Req::Echo("x".to_owned()))
        .unwrap_err();
    let RpcError::Remote(fault) = err else {
        panic!("expected unsupported_protocol fault, got {err:?}");
    };
    assert_eq!(fault.code, "unsupported_protocol");

    let invalid = client.call::<_, String>(&123_u64).unwrap_err();
    let RpcError::Remote(fault) = invalid else {
        panic!("expected invalid_request fault, got {invalid:?}");
    };
    assert_eq!(fault.code, "invalid_request");

    let fast_timeout =
        RpcClient::new(&sock, Protocol::new(1)).with_deadline(Duration::from_millis(50));
    let timed_out = fast_timeout.call::<_, String>(&Req::Slow).unwrap_err();
    assert!(matches!(timed_out, RpcError::Timeout));

    shutdown.request();
    thread.join().unwrap();
}

#[test]
fn rpc_daemon_and_direct_cache_paths_produce_identical_results() {
    let dir = short_tempdir();
    let sock = dir.path().join("eq.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let cache_root = dir.path().join("cache");
    let cache = Cache::open(&cache_root, 1, CacheLimits::default()).unwrap();
    let upstream_calls = Arc::new(AtomicUsize::new(0));

    let handler = Arc::new(Handler {
        cache: cache.clone(),
        flights: SingleFlight::new(),
        upstream_calls: Arc::clone(&upstream_calls),
    });
    let shutdown = Shutdown::new();
    let server = RpcServer::new(handler, Protocol::new(1), Limits::default());
    let server_shutdown = shutdown.clone();
    let thread = thread::spawn(move || {
        server
            .serve(
                ListenerSource::Bound(listener),
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(2),
                    reclaim_on_idle: false,
                },
                &server_shutdown,
            )
            .unwrap();
    });

    let client = RpcClient::new(&sock, Protocol::new(1));
    let from_daemon: String = client.call(&Req::Fetch("rust".to_owned())).unwrap();
    assert_eq!(from_daemon, "val:rust:1");
    assert_eq!(upstream_calls.load(Ordering::SeqCst), 1);

    // Direct path reads the exact same cached entry with zero upstream calls.
    let direct_cache = Cache::open(&cache_root, 1, CacheLimits::default()).unwrap();
    let key = Key::builder("search")
        .part("query", "rust")
        .unwrap()
        .build();
    let Lookup::Fresh(direct) = direct_cache.lookup::<String>(&key).unwrap() else {
        panic!("expected fresh cache entry written by daemon");
    };
    assert_eq!(direct.value, from_daemon);

    shutdown.request();
    thread.join().unwrap();
}

#[test]
fn limits_and_lifecycle_parse_friendly_durations() {
    let limits: Limits = serde_json::from_str(
        r#"{"max_frame_bytes": 4096, "handshake_timeout": "2s", "read_timeout": "15s"}"#,
    )
    .unwrap();
    assert_eq!(limits.max_frame_bytes, 4096);
    assert_eq!(limits.handshake_timeout, Duration::from_secs(2));
    assert_eq!(limits.read_timeout, Duration::from_secs(15));
    serde_json::from_str::<Limits>(r#"{"read_timeuot": "1s"}"#).unwrap_err();

    let lifecycle: Lifecycle = serde_json::from_str(
        r#"{"idle_timeout": "5m", "drain_timeout": "3s", "reclaim_on_idle": false}"#,
    )
    .unwrap();
    assert_eq!(lifecycle.idle_timeout, Duration::from_mins(5));
    assert_eq!(lifecycle.drain_timeout, Duration::from_secs(3));
    assert!(!lifecycle.reclaim_on_idle);
    serde_json::from_str::<Lifecycle>(r#"{"idel_timeout": "5m"}"#).unwrap_err();
}
