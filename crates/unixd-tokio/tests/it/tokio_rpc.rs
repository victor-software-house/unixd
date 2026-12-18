use std::fmt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::yield_now;
use tokio::time;
use unixd_os::identity::PeerPolicy;
use unixd_os::shutdown::Shutdown;
use unixd_protocol::{Failure, LengthPrefixedCodec, Lifecycle, Limits, Protocol, ProtocolRange};
use unixd_tokio::{
    AsyncFrameStream, AsyncRpcClient, AsyncRpcError, AsyncRpcHandler, AsyncRpcServer,
    AsyncSingleFlight,
};

#[derive(Debug)]
struct Boom;

impl fmt::Display for Boom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("boom")
    }
}

impl Failure for Boom {
    fn code(&self) -> &'static str {
        "boom"
    }

    fn retryable(&self) -> bool {
        false
    }
}

struct BoundedEcho {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    delay: Duration,
}

impl AsyncRpcHandler for BoundedEcho {
    type Request = String;
    type Response = String;
    type Error = Boom;

    async fn handle(&self, request: String) -> Result<String, Boom> {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self
            .peak
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |prev| {
                Some(prev.max(now))
            });
        time::sleep(self.delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(format!("async:{request}"))
    }
}

#[tokio::test]
async fn async_rpc_range_semaphore_bound_and_unified_shutdown() {
    let dir = tempfile::Builder::new()
        .prefix("uxt-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("rpc.sock");
    let listener = StdUnixListener::bind(&sock).unwrap();

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let handler = BoundedEcho {
        active: Arc::clone(&active),
        peak: Arc::clone(&peak),
        delay: Duration::from_millis(40),
    };
    let limits = Limits {
        max_concurrent_rpc: 2,
        ..Limits::default()
    };
    let protocols = ProtocolRange::try_new(Protocol::new(2), Protocol::new(3)).unwrap();
    let server = AsyncRpcServer::new(handler, protocols, limits);
    let shutdown = Shutdown::new();
    let server_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        server
            .serve_std(
                listener,
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(2),
                    reclaim_on_idle: false,
                    reclaim_on_pressure: false,
                },
                &server_shutdown,
            )
            .await
            .unwrap();
    });

    // Launch 6 concurrent calls over AsyncRpcClient at protocol v2 (within
    // 2..=3).
    let mut tasks = Vec::new();
    for i in 0..6 {
        let client = AsyncRpcClient::new(&sock, Protocol::new(2));
        tasks.push(tokio::spawn(async move {
            client.call::<String, String>(&format!("item-{i}")).await
        }));
    }
    for (i, call_task) in tasks.into_iter().enumerate() {
        let joined = call_task.await.expect("join client task");
        let reply = joined.expect("async RPC call succeeded");
        assert_eq!(reply, format!("async:item-{i}"));
    }
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "semaphore cap of 2 was exceeded: peak={}",
        peak.load(Ordering::SeqCst)
    );

    // Out-of-range protocol v1 receives unsupported_protocol fault.
    let old_client = AsyncRpcClient::new(&sock, Protocol::new(1));
    let err = old_client
        .call::<String, String>(&"nope".to_owned())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        AsyncRpcError::Remote(fault) if fault.code == "unsupported_protocol"
    ));

    // Unified unixd_os::Shutdown wakes and drains the async server promptly.
    shutdown.request();
    let done = time::timeout(Duration::from_secs(2), task)
        .await
        .expect("async server drains before timeout");
    done.expect("async server exits cleanly");
}

#[tokio::test]
async fn async_single_flight_deduplicates_and_allows_reentrant_work_closure() {
    let flight = Arc::new(AsyncSingleFlight::<String, usize, &'static str>::new());
    let runs = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..10 {
        let f = Arc::clone(&flight);
        let f_dbg = Arc::clone(&flight);
        let r = Arc::clone(&runs);
        handles.push(tokio::spawn(async move {
            f.run("shared".to_owned(), move || {
                // Re-entering Debug (which locks the internal map) inside
                // `work` proves the map mutex is NOT held when `work` runs.
                let _ = format!("{f_dbg:?}");
                async move {
                    time::sleep(Duration::from_millis(30)).await;
                    Ok(r.fetch_add(1, Ordering::SeqCst) + 1)
                }
            })
            .await
            .unwrap()
        }));
    }
    for handle in handles {
        assert_eq!(handle.await.unwrap(), 1);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn async_single_flight_trigger_coalesces_with_trigger_and_run_and_recovers_from_panic() {
    let flight = Arc::new(AsyncSingleFlight::<String, usize, &'static str>::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let (gate_tx, gate_rx) = oneshot::channel::<()>();

    let f_dbg = Arc::clone(&flight);
    let r = Arc::clone(&runs);
    let started = flight.trigger("swr-key".to_owned(), move || {
        // Confirm map mutex is not held while building future.
        let _ = format!("{f_dbg:?}");
        async move {
            let _ = gate_rx.await;
            Ok(r.fetch_add(1, Ordering::SeqCst) + 1)
        }
    });
    assert!(started, "first trigger starts background work");

    let dup_started = flight.trigger("swr-key".to_owned(), || async {
        panic!("duplicate trigger must not even evaluate work closure")
    });
    assert!(!dup_started, "second trigger coalesces while in flight");

    let join_flight = Arc::clone(&flight);
    let follower = tokio::spawn(async move {
        join_flight
            .run("swr-key".to_owned(), || async { Ok(999) })
            .await
    });
    yield_now().await;
    gate_tx.send(()).unwrap();
    assert_eq!(follower.await.unwrap().unwrap(), 1);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // A panicking triggered task cleans up its flight entry so a later trigger
    // succeeds.
    assert!(flight.trigger("panic-key".to_owned(), || async {
        panic!("boom inside triggered task")
    }));
    let err = flight
        .run("panic-key".to_owned(), || async { Ok(42) })
        .await
        .unwrap_err();
    assert!(matches!(err, unixd_tokio::AsyncFlightError::Panicked));
    assert!(flight.trigger("panic-key".to_owned(), || async { Ok(42) }));
    assert_eq!(
        flight
            .run("panic-key".to_owned(), || async { Ok(0) })
            .await
            .unwrap(),
        42
    );
}

#[tokio::test]
async fn async_frame_stream_supports_length_prefixed_codec() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut writer = AsyncFrameStream::with_codec(a, LengthPrefixedCodec, 4096, 1024);
    let mut reader = AsyncFrameStream::with_codec(b, LengthPrefixedCodec, 4096, 1024);
    writer.write_frame(b"async-binary").await.unwrap();
    assert_eq!(reader.read_frame().await.unwrap(), b"async-binary");
}

#[tokio::test]
async fn async_rpc_peer_policy_closes_unauthorized_client_with_zero_bytes_written() {
    let dir = tempfile::Builder::new()
        .prefix("uxtp-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("policy.sock");
    let listener = StdUnixListener::bind(&sock).unwrap();

    let handler = BoundedEcho {
        active: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        delay: Duration::ZERO,
    };
    let server = AsyncRpcServer::new(handler, Protocol::new(1), Limits::default())
        .with_peer_policy(PeerPolicy::Uid(u32::MAX - 1));
    let shutdown = Shutdown::new();
    let server_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        server
            .serve_std(
                listener,
                Lifecycle {
                    idle_timeout: Duration::ZERO,
                    drain_timeout: Duration::from_secs(1),
                    reclaim_on_idle: false,
                    reclaim_on_pressure: false,
                },
                &server_shutdown,
            )
            .await
            .unwrap();
    });

    let mut stream = UnixStream::connect(&sock).await.unwrap();
    let _ = stream
        .write_all(br#"{"protocol":1,"id":1,"body":"hi"}"#)
        .await;
    let _ = stream.write_all(b"\n").await;
    let mut reply = Vec::new();
    let _ = time::timeout(Duration::from_secs(1), stream.read_to_end(&mut reply)).await;
    assert_eq!(reply, b"", "unauthorized peer must receive zero bytes");

    shutdown.request();
    let done = time::timeout(Duration::from_secs(2), task)
        .await
        .expect("async server drains before timeout");
    done.expect("async server exits cleanly");
}
