//! Optional Tokio async RPC server and `AsyncSingleFlight`.

use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{fmt, future};

use tokio::{task, time};
use tokio_util::sync::CancellationToken;
use unixd::{
    AsyncRpcHandler, AsyncSingleFlight, Failure, Lifecycle, Limits, ListenerSource, Protocol,
    RpcClient, serve_async,
};

struct AsyncEcho;

#[derive(Debug)]
struct Never;

impl fmt::Display for Never {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("never")
    }
}

impl Failure for Never {
    fn code(&self) -> &'static str {
        "never"
    }

    fn retryable(&self) -> bool {
        false
    }
}

impl AsyncRpcHandler for AsyncEcho {
    type Request = String;
    type Response = String;
    type Error = Never;

    fn handle(&self, request: String) -> impl Future<Output = Result<String, Never>> + Send {
        future::ready(Ok(format!("async:{request}")))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_rpc_round_trip_and_shutdown() {
    let dir = tempfile::Builder::new()
        .prefix("uxd-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("async.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        serve_async(
            ListenerSource::Bound(listener),
            Arc::new(AsyncEcho),
            Protocol::new(1),
            Limits::default(),
            Lifecycle {
                idle_timeout: Duration::ZERO,
                drain_timeout: Duration::from_secs(2),
                reclaim_on_idle: false,
            },
            server_cancel,
        )
        .await
        .unwrap();
    });

    let sock_for_call = sock.clone();
    let reply: String = task::spawn_blocking(move || {
        RpcClient::new(&sock_for_call, Protocol::new(1))
            .call(&"ping".to_owned())
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(reply, "async:ping");

    cancel.cancel();
    task.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn async_single_flight_deduplicates_ten_tasks() {
    let group = Arc::new(AsyncSingleFlight::<String, usize, String>::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..10 {
        let group = Arc::clone(&group);
        let runs = Arc::clone(&runs);
        handles.push(tokio::spawn(async move {
            group
                .run("k".to_owned(), move || async move {
                    let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
                    time::sleep(Duration::from_millis(40)).await;
                    Ok(n)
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
