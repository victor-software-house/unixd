//! Bounded Tokio async one-shot RPC server sharing
//! [`unixd_os::shutdown::Shutdown`].

use std::os::unix::net::UnixListener as StdUnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fmt, future, io};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, Semaphore};
use tokio::{task, time};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use unixd_os::identity::{PeerPolicy, authorize_peer};
use unixd_os::memory;
use unixd_os::shutdown::Shutdown;
use unixd_protocol::{
    Failure, Fault, FrameIoError, Lifecycle, Limits, Negotiation, Outcome, Protocol, ProtocolRange,
    RpcRequest, RpcResponse,
};

use crate::stream::AsyncFrameStream;

/// Async one-shot RPC request handler.
pub trait AsyncRpcHandler: Send + Sync {
    /// Request body type.
    type Request: DeserializeOwned + Send;
    /// Response body type.
    type Response: Serialize + Send;
    /// Error type encoded on the wire as [`Fault`].
    type Error: Failure + Send;

    /// Handles one decoded request asynchronously.
    fn handle(
        &self,
        request: Self::Request,
    ) -> impl Future<Output = Result<Self::Response, Self::Error>> + Send;
}

/// Bounded Tokio async one-shot RPC server.
///
/// Caps concurrent handlers with a [`Semaphore`]
/// (`Limits::max_concurrent_rpc`), negotiates [`ProtocolRange`], shares
/// [`Shutdown`] with sync servers, drains active work under
/// [`Lifecycle::drain_timeout`], and reclaims heap pages when idle.
pub struct AsyncRpcServer<H: AsyncRpcHandler> {
    handler: Arc<H>,
    protocols: ProtocolRange,
    limits: Limits,
    peer_policy: PeerPolicy,
}

impl<H: AsyncRpcHandler> fmt::Debug for AsyncRpcServer<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncRpcServer")
            .field("protocols", &self.protocols)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<H: AsyncRpcHandler + 'static> AsyncRpcServer<H> {
    /// Creates an async RPC server owning `handler` and accepting `protocols`.
    #[must_use]
    pub fn new(handler: H, protocols: impl Into<ProtocolRange>, limits: Limits) -> Self {
        Self {
            handler: Arc::new(handler),
            protocols: protocols.into(),
            limits,
            peer_policy: PeerPolicy::SameUid,
        }
    }

    /// Configures the [`PeerPolicy`] evaluated against every accepted peer
    /// before reading any frame.
    #[must_use]
    pub fn with_peer_policy(mut self, policy: PeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    /// Overrides the expected peer UID (for testing peer rejection).
    #[doc(hidden)]
    #[must_use]
    pub fn with_expected_uid(mut self, uid: u32) -> Self {
        self.peer_policy = PeerPolicy::Uid(uid);
        self
    }

    /// Serves connections accepted from `std_listener` until `SIGINT`,
    /// `SIGTERM`, `shutdown`, or [`Lifecycle::idle_timeout`] begins a drain.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if adopting the listener, installing signal
    /// handlers, or accepting fails fatally.
    pub async fn serve_std(
        self,
        std_listener: StdUnixListener,
        lifecycle: Lifecycle,
        shutdown: &Shutdown,
    ) -> io::Result<()> {
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener)?;
        self.serve_listener(listener, lifecycle, shutdown).await
    }

    /// Serves connections accepted from a Tokio [`UnixListener`].
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if signal setup or accept fails fatally.
    pub async fn serve_listener(
        self,
        listener: UnixListener,
        lifecycle: Lifecycle,
        shutdown: &Shutdown,
    ) -> io::Result<()> {
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let shutdown_notify = Arc::new(Notify::new());
        let wake_notify = Arc::clone(&shutdown_notify);
        let _wake_guard = shutdown.register_callback(move || wake_notify.notify_one());

        let permits = Arc::new(Semaphore::new(self.limits.max_concurrent_rpc.max(1)));
        let tracker = TaskTracker::new();
        let cut = CancellationToken::new();
        let open = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(Notify::new());
        let peer_policy = Arc::new(self.peer_policy);

        let result: io::Result<()> = loop {
            if shutdown.is_requested() {
                break Ok(());
            }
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
                        let permit = tokio::select! {
                            acquired = Arc::clone(&permits).acquire_owned() => match acquired {
                                Ok(permit) => permit,
                                Err(_) => break Ok(()),
                            },
                            () = shutdown_notify.notified() => break Ok(()),
                            _ = terminate.recv() => break Ok(()),
                            _ = interrupt.recv() => break Ok(()),
                        };
                        open.fetch_add(1, Ordering::SeqCst);
                        let handler = Arc::clone(&self.handler);
                        let cut = cut.clone();
                        let open = Arc::clone(&open);
                        let closed = Arc::clone(&closed);
                        let protocols = self.protocols;
                        let limits = self.limits;
                        let peer_policy = Arc::clone(&peer_policy);
                        let reclaim = lifecycle.reclaim_on_idle;
                        tracker.spawn(async move {
                            let _permit = permit;
                            tokio::select! {
                                () = serve_one(stream, &*handler, protocols, limits, &peer_policy) => {}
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
                () = shutdown_notify.notified() => break Ok(()),
                _ = terminate.recv() => break Ok(()),
                _ = interrupt.recv() => break Ok(()),
            }
        };

        drop(listener);
        tracker.close();
        let drain_timed_out = lifecycle.drain_timeout.is_zero()
            || time::timeout(lifecycle.drain_timeout, tracker.wait())
                .await
                .is_err();
        if drain_timed_out {
            cut.cancel();
            tracker.wait().await;
        }
        result
    }
}

async fn serve_one<H: AsyncRpcHandler>(
    stream: UnixStream,
    handler: &H,
    protocols: ProtocolRange,
    limits: Limits,
    peer_policy: &PeerPolicy,
) {
    let (stream, authorized) = if peer_policy.requires_code_signing() {
        let Ok(std_stream) = stream.into_std() else {
            return;
        };
        let policy = peer_policy.clone();
        let Ok((std_stream, ok)) = task::spawn_blocking(move || {
            let ok = authorize_peer(&std_stream, &policy).is_ok();
            (std_stream, ok)
        })
        .await
        else {
            return;
        };
        let Ok(stream) = UnixStream::from_std(std_stream) else {
            return;
        };
        (stream, ok)
    } else {
        let ok = authorize_peer(&stream, peer_policy).is_ok();
        (stream, ok)
    };
    if !authorized {
        #[cfg(feature = "tracing")]
        tracing::debug!("unixd.async_rpc.peer_rejected");
        return;
    }
    let mut framed =
        AsyncFrameStream::new(stream, limits.max_frame_bytes, limits.retained_buffer_bytes);
    let read_result = if limits.read_timeout.is_zero() {
        framed.read_frame().await.ok()
    } else {
        time::timeout(limits.read_timeout, framed.read_frame())
            .await
            .ok()
            .and_then(Result::ok)
    };
    let Some(line) = read_result else {
        return;
    };
    let Ok(envelope) = serde_json::from_slice::<RpcRequest<&RawValue>>(&line) else {
        return;
    };
    let (reply_protocol, outcome) =
        dispatch(handler, protocols, envelope.protocol, envelope.body.get()).await;
    let response = RpcResponse {
        protocol: reply_protocol,
        id: envelope.id,
        outcome,
    };
    let Ok(payload) = serde_json::to_vec(&response) else {
        return;
    };
    let write = async {
        framed.write_frame(&payload).await?;
        let _ = framed.shutdown().await;
        Ok::<(), FrameIoError>(())
    };
    if limits.write_timeout.is_zero() {
        let _ = write.await;
    } else {
        let _ = time::timeout(limits.write_timeout, write).await;
    }
}

async fn dispatch<H: AsyncRpcHandler>(
    handler: &H,
    supported: ProtocolRange,
    client_protocol: Protocol,
    raw_body: &str,
) -> (Protocol, Outcome<H::Response>) {
    let admitted = match supported.negotiate(client_protocol) {
        Negotiation::Admitted(version) => version,
        Negotiation::ClientOlder | Negotiation::ClientNewer => {
            return (
                supported.max(),
                Outcome::Err(Fault::unsupported_protocol(client_protocol, supported)),
            );
        }
    };
    let Ok(request) = serde_json::from_str::<H::Request>(raw_body) else {
        return (admitted, Outcome::Err(Fault::invalid_request()));
    };
    match handler.handle(request).await {
        Ok(response) => (admitted, Outcome::Ok(response)),
        Err(error) => (admitted, Outcome::Err(error.to_fault())),
    }
}
