//! Optional Tokio async RPC server and async single-flight deduplication for
//! consumers whose handlers perform async I/O (such as `reqwest`).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt, future, io};

use memchr::memchr;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, watch};
use tokio::time;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::platform::memory;
use crate::platform::sys::{own_uid, peer_uid};
use crate::rpc::{Failure, FlightError};
use crate::server::{BoundListener, ListenerSource, StartupError};
use crate::wire::{Fault, Outcome, Protocol, RpcRequest, RpcResponse};
use crate::{Lifecycle, Limits};

/// Async counterpart of [`crate::RpcHandler`] for daemons whose upstream calls
/// run on Tokio.
pub trait AsyncRpcHandler: Send + Sync {
    /// Request body type.
    type Request: DeserializeOwned + Send;
    /// Response body type.
    type Response: Serialize + Send;
    /// Error type encoded as [`Fault`].
    type Error: Failure + Send;

    /// Answers `request` asynchronously.
    fn handle(
        &self,
        request: Self::Request,
    ) -> impl Future<Output = Result<Self::Response, Self::Error>> + Send;
}

/// Acquires a listener from `source` and serves async one-shot RPC connections
/// on the caller's Tokio runtime until `SIGINT`, `SIGTERM`, `shutdown`, or
/// [`Lifecycle::idle_timeout`] starts a drain.
///
/// # Errors
///
/// [`StartupError`] on listener setup or OS signal error.
pub async fn serve_async<H: AsyncRpcHandler + 'static>(
    source: ListenerSource,
    handler: Arc<H>,
    protocol: Protocol,
    limits: Limits,
    lifecycle: Lifecycle,
    shutdown: CancellationToken,
) -> Result<(), StartupError> {
    let bound = source.bind()?;
    serve_listener_async(bound, handler, protocol, limits, lifecycle, shutdown).await
}

/// Serves async one-shot RPC connections on an already-acquired
/// [`BoundListener`].
///
/// # Errors
///
/// [`StartupError`] on Tokio listener adoption, signal installation, or accept
/// error.
pub async fn serve_listener_async<H: AsyncRpcHandler + 'static>(
    bound: BoundListener,
    handler: Arc<H>,
    protocol: Protocol,
    limits: Limits,
    lifecycle: Lifecycle,
    shutdown: CancellationToken,
) -> Result<(), StartupError> {
    let (std_listener, _guard) = bound.into_parts();
    let listener = UnixListener::from_std(std_listener)?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let tracker = TaskTracker::new();
    let cut = CancellationToken::new();
    let open = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(Notify::new());
    let expected_uid = own_uid();

    let result: io::Result<()> = loop {
        let idle = async {
            if open.load(Ordering::SeqCst) == 0 && !lifecycle.idle_timeout.is_zero() {
                time::sleep(lifecycle.idle_timeout).await;
            } else {
                future::pending::<()>().await;
            }
        };
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    open.fetch_add(1, Ordering::SeqCst);
                    let handler = Arc::clone(&handler);
                    let cut = cut.clone();
                    let open = Arc::clone(&open);
                    let closed = Arc::clone(&closed);
                    let reclaim = lifecycle.reclaim_on_idle;
                    tracker.spawn(async move {
                        tokio::select! {
                            () = serve_one_async(stream, &*handler, protocol, limits, expected_uid) => {}
                            () = cut.cancelled() => {}
                        }
                        if open.fetch_sub(1, Ordering::SeqCst) == 1 && reclaim {
                            memory::reclaim();
                        }
                        closed.notify_one();
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {}
                Err(error) => break Err(error),
            },
            () = closed.notified() => {}
            () = idle => break Ok(()),
            () = shutdown.cancelled() => break Ok(()),
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
        }
    };
    drop(listener);
    tracker.close();
    if time::timeout(lifecycle.drain_timeout, tracker.wait())
        .await
        .is_err()
    {
        cut.cancel();
        tracker.wait().await;
    }
    result.map_err(StartupError::Io)
}

async fn serve_one_async<H: AsyncRpcHandler>(
    mut stream: UnixStream,
    handler: &H,
    protocol: Protocol,
    limits: Limits,
    expected_uid: u32,
) {
    if peer_uid(&stream).ok() != Some(expected_uid) {
        return;
    }
    let read = read_frame_async(&mut stream, limits.max_frame_bytes);
    let Ok(Some(line)) = time::timeout(limits.read_timeout, read).await else {
        return;
    };
    let Ok(envelope) = serde_json::from_slice::<RpcRequest<&RawValue>>(&line) else {
        return;
    };
    let outcome = respond_async(handler, protocol, envelope.protocol, envelope.body.get()).await;
    let response = RpcResponse {
        protocol,
        id: envelope.id,
        outcome,
    };
    let Ok(mut frame) = serde_json::to_vec(&response) else {
        return;
    };
    frame.push(b'\n');
    if frame.len() > limits.max_frame_bytes {
        return;
    }
    let write = async {
        stream.write_all(&frame).await?;
        stream.shutdown().await
    };
    let _ = time::timeout(limits.write_timeout, write).await;
}

async fn respond_async<H: AsyncRpcHandler>(
    handler: &H,
    server_protocol: Protocol,
    client_protocol: Protocol,
    raw_body: &str,
) -> Outcome<H::Response> {
    if client_protocol != server_protocol {
        return Outcome::Err(Fault {
            code: "unsupported_protocol".to_owned(),
            message: format!(
                "this server speaks protocol {}, not {}",
                server_protocol.get(),
                client_protocol.get()
            ),
            retryable: false,
            details: Some(serde_json::json!({
                "requested_protocol": client_protocol.get(),
                "supported_protocol": server_protocol.get(),
            })),
        });
    }
    let Ok(request) = serde_json::from_str::<H::Request>(raw_body) else {
        return Outcome::Err(Fault {
            code: "invalid_request".to_owned(),
            message: "the request body is not one this server answers".to_owned(),
            retryable: false,
            details: None,
        });
    };
    match handler.handle(request).await {
        Ok(response) => Outcome::Ok(response),
        Err(error) => Outcome::Err(Fault {
            code: error.code().to_owned(),
            message: error.to_string(),
            retryable: error.retryable(),
            details: error.details(),
        }),
    }
}

async fn read_frame_async(mut reader: impl AsyncRead + Unpin, max: usize) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let room = max.saturating_add(1).saturating_sub(frame.len());
        if room == 0 {
            return None;
        }
        let to_read = chunk.len().min(room);
        let read = reader.read(&mut chunk[..to_read]).await.ok()?;
        if read == 0 {
            return None;
        }
        let start = frame.len();
        frame.extend_from_slice(&chunk[..read]);
        if let Some(offset) = memchr(b'\n', &chunk[..read]) {
            let nl = start + offset;
            if nl >= max {
                return None;
            }
            frame.truncate(nl);
            return Some(frame);
        }
        if frame.len() >= max {
            return None;
        }
    }
}

type WatchRx<T, E> = watch::Receiver<Option<Result<T, FlightError<E>>>>;

/// Async request deduplication on Tokio without `futures-util`.
///
/// The work runs inside its own spawned task so dropping the leader caller
/// does not cancel the run for waiting followers.
pub struct AsyncSingleFlight<K, T, E> {
    flights: Arc<Mutex<HashMap<K, WatchRx<T, E>>>>,
}

impl<K, T, E> Default for AsyncSingleFlight<K, T, E> {
    fn default() -> Self {
        Self {
            flights: Arc::default(),
        }
    }
}

impl<K, T, E> fmt::Debug for AsyncSingleFlight<K, T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncSingleFlight")
            .field(
                "in_flight",
                &self
                    .flights
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .finish()
    }
}

impl<K, T, E> AsyncSingleFlight<K, T, E>
where
    K: Eq + Hash + Clone + Send + 'static,
    T: Clone + Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    /// Creates an empty async single-flight group.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Joins an active flight for `key` or spawns `work` once and shares the
    /// result with every concurrent caller.
    ///
    /// # Errors
    ///
    /// [`FlightError::Failed`] with the shared error returned by `work`, or
    /// [`FlightError::Panicked`] if the spawned task panicked.
    pub async fn run<W, F>(&self, key: K, work: W) -> Result<T, FlightError<E>>
    where
        W: FnOnce() -> F,
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let mut rx = {
            let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
            flights.get(&key).map_or_else(
                || {
                    let (tx, rx) = watch::channel(None);
                    flights.insert(key.clone(), rx.clone());
                    let fut = work();
                    let map = Arc::clone(&self.flights);
                    tokio::spawn(async move {
                        let task = tokio::spawn(fut);
                        let outcome = match task.await {
                            Ok(Ok(value)) => Ok(value),
                            Ok(Err(error)) => Err(FlightError::Failed(Arc::new(error))),
                            Err(_) => Err(FlightError::Panicked),
                        };
                        map.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&key);
                        let _ = tx.send(Some(outcome));
                    });
                    rx
                },
                Clone::clone,
            )
        };
        loop {
            if let Some(outcome) = rx.borrow().as_ref() {
                return outcome.clone();
            }
            if rx.changed().await.is_err() {
                return Err(FlightError::Panicked);
            }
        }
    }
}
