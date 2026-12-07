//! One-shot RPC server built on `rustix::event::poll` and a bounded worker
//! pool with accept backpressure and clean condvar drain.

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use unixd_os::identity::{PeerPolicy, authorize_peer};
use unixd_os::memory;
use unixd_os::shutdown::Shutdown;
use unixd_protocol::{
    Failure, Fault, FrameStream, Lifecycle, Limits, Negotiation, Outcome, Protocol, ProtocolRange,
    RpcRequest, RpcResponse,
};

use crate::signal::SignalPipe;
use crate::startup::{BoundListener, ListenerSource, StartupError};

/// Answers one decoded RPC request synchronously inside [`RpcServer`]'s
/// bounded worker pool.
pub trait RpcHandler: Send + Sync {
    /// Request body type.
    type Request: DeserializeOwned + Send;
    /// Response body type.
    type Response: Serialize + Send;
    /// Error type encoded as [`Fault`].
    type Error: Failure + Send;

    /// Answers `request`.
    ///
    /// # Errors
    ///
    /// Returns [`Self::Error`], encoded on the wire as [`Outcome::Err`].
    fn handle(&self, request: Self::Request) -> Result<Self::Response, Self::Error>;
}

/// One-shot NDJSON RPC server backed by a `rustix::event::poll` accept loop
/// with backpressure, a fixed worker pool, `ProtocolRange` negotiation, and
/// condvar-bounded drain (zero leaked join threads).
pub struct RpcServer<H: RpcHandler> {
    handler: Arc<H>,
    protocols: ProtocolRange,
    limits: Limits,
    peer_policy: PeerPolicy,
}

impl<H: RpcHandler> fmt::Debug for RpcServer<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcServer")
            .field("protocols", &self.protocols)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<H: RpcHandler + 'static> RpcServer<H> {
    /// Creates an RPC server owning `handler` and accepting `protocols`.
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

    /// Acquires the listener from `source` and serves requests until `SIGINT`,
    /// `SIGTERM`, [`Shutdown::request`], or [`Lifecycle::idle_timeout`].
    ///
    /// # Errors
    ///
    /// [`StartupError`] on listener setup or signal registration failure.
    pub fn serve(
        self,
        source: ListenerSource,
        lifecycle: Lifecycle,
        shutdown: &Shutdown,
    ) -> Result<(), StartupError> {
        let bound = source.bind()?;
        self.serve_bound(bound, lifecycle, shutdown)
    }

    /// Serves requests on an already-acquired [`BoundListener`].
    ///
    /// # Errors
    ///
    /// [`StartupError`] on signal registration or wake pipe failure.
    pub fn serve_bound(
        self,
        bound: BoundListener,
        lifecycle: Lifecycle,
        shutdown: &Shutdown,
    ) -> Result<(), StartupError> {
        let (listener, _guard) = bound.into_parts();
        let mut signals = SignalPipe::install()?;
        let (mut wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        let _wake_guard = shutdown.register_pipe(wake_tx.try_clone()?);
        let wake_tx = Arc::new(Mutex::new(wake_tx));

        let workers = self.limits.rpc_workers.max(1);
        let capacity = self.limits.max_concurrent_rpc.max(workers);
        let (job_tx, job_rx) = mpsc::sync_channel::<UnixStream>(capacity);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let active = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(DrainTracker::new(workers));
        let peer_policy = Arc::new(self.peer_policy);
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(spawn_worker(WorkerContext {
                handler: Arc::clone(&self.handler),
                protocols: self.protocols,
                limits: self.limits,
                peer_policy: Arc::clone(&peer_policy),
                rx: Arc::clone(&job_rx),
                active: Arc::clone(&active),
                wake_tx: Arc::clone(&wake_tx),
                finished: Arc::clone(&finished),
            }));
        }

        let mut idle_since = Some(Instant::now());
        loop {
            drain_wake(&mut wake_rx);
            if signals.drain() || shutdown.is_requested() {
                break;
            }
            let current_active = active.load(Ordering::Acquire);
            if current_active == 0 {
                if idle_since.is_none() {
                    idle_since = Some(Instant::now());
                    if lifecycle.reclaim_on_idle {
                        memory::reclaim();
                    }
                }
                if let Some(since) = idle_since
                    && !lifecycle.idle_timeout.is_zero()
                    && since.elapsed() >= lifecycle.idle_timeout
                {
                    break;
                }
            } else {
                idle_since = None;
            }
            let accept_open = current_active < capacity;
            let timeout = poll_timeout(idle_since, lifecycle.idle_timeout, shutdown);
            let (listener_ready, signal_ready) = poll_accept(
                accept_open.then_some(&listener),
                &wake_rx,
                &signals,
                timeout.as_ref(),
            );
            if signal_ready && signals.drain() {
                break;
            }
            if listener_ready {
                accept_into_pool(&listener, &job_tx, &active, capacity, &mut idle_since);
            }
        }

        drop(listener);
        drop(job_tx);
        if finished.wait_timeout(lifecycle.drain_timeout) {
            for handle in handles {
                let _ = handle.join();
            }
        }
        Ok(())
    }

    /// Serves one blocking RPC connection directly (single request, single
    /// response, then close).
    pub fn serve_connection(&self, stream: UnixStream) {
        serve_one(
            stream,
            self.handler.as_ref(),
            self.protocols,
            self.limits,
            &self.peer_policy,
        );
    }
}

struct DrainTracker {
    remaining: Mutex<usize>,
    cond: Condvar,
}

impl DrainTracker {
    const fn new(workers: usize) -> Self {
        Self {
            remaining: Mutex::new(workers),
            cond: Condvar::new(),
        }
    }

    fn worker_exited(&self) {
        let mut left = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *left = left.saturating_sub(1);
        if *left == 0 {
            self.cond.notify_all();
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut left = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while *left > 0 {
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if wait.is_zero() {
                return false;
            }
            let (next, _) = self
                .cond
                .wait_timeout(left, wait)
                .unwrap_or_else(PoisonError::into_inner);
            left = next;
        }
        true
    }
}

struct WorkerContext<H> {
    handler: Arc<H>,
    protocols: ProtocolRange,
    limits: Limits,
    peer_policy: Arc<PeerPolicy>,
    rx: Arc<Mutex<Receiver<UnixStream>>>,
    active: Arc<AtomicUsize>,
    wake_tx: Arc<Mutex<UnixStream>>,
    finished: Arc<DrainTracker>,
}

fn spawn_worker<H: RpcHandler + 'static>(ctx: WorkerContext<H>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            let next = ctx.rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(stream) = next else {
                break;
            };
            serve_one(
                stream,
                ctx.handler.as_ref(),
                ctx.protocols,
                ctx.limits,
                &ctx.peer_policy,
            );
            ctx.active.fetch_sub(1, Ordering::AcqRel);
            let mut wake = ctx.wake_tx.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = wake.write(&[1_u8]);
        }
        ctx.finished.worker_exited();
    })
}

fn accept_into_pool(
    listener: &UnixListener,
    job_tx: &SyncSender<UnixStream>,
    active: &AtomicUsize,
    capacity: usize,
    idle_since: &mut Option<Instant>,
) {
    while active.load(Ordering::Acquire) < capacity {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                *idle_since = None;
                if job_tx.try_send(stream).is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn serve_one<H: RpcHandler>(
    stream: UnixStream,
    handler: &H,
    protocols: ProtocolRange,
    limits: Limits,
    peer_policy: &PeerPolicy,
) {
    if authorize_peer(&stream, peer_policy).is_err() {
        #[cfg(feature = "tracing")]
        tracing::debug!("unixd.rpc.peer_rejected");
        return;
    }
    let mut framed = FrameStream::new(stream, limits.max_frame_bytes, limits.retained_buffer_bytes);
    let read_deadline =
        (!limits.read_timeout.is_zero()).then(|| Instant::now() + limits.read_timeout);
    let Ok(line) = framed.read_frame(read_deadline) else {
        return;
    };
    let Ok(envelope) = serde_json::from_slice::<RpcRequest<&RawValue>>(&line) else {
        return;
    };
    let (reply_protocol, outcome) =
        dispatch(handler, protocols, envelope.protocol, envelope.body.get());
    let response = RpcResponse {
        protocol: reply_protocol,
        id: envelope.id,
        outcome,
    };
    let write_deadline =
        (!limits.write_timeout.is_zero()).then(|| Instant::now() + limits.write_timeout);
    let _ = framed.write_json(&response, write_deadline);
    let _ = framed.shutdown_write();
}

fn dispatch<H: RpcHandler>(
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
    match handler.handle(request) {
        Ok(response) => (admitted, Outcome::Ok(response)),
        Err(error) => (admitted, Outcome::Err(error.to_fault())),
    }
}

fn poll_timeout(
    idle_since: Option<Instant>,
    idle_timeout: Duration,
    shutdown: &Shutdown,
) -> Option<Timespec> {
    if shutdown.is_requested() {
        return Some(Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        });
    }
    let since = idle_since?;
    if idle_timeout.is_zero() {
        return None;
    }
    let left = idle_timeout.saturating_sub(since.elapsed());
    Some(Timespec {
        tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(left.subsec_nanos()),
    })
}

fn poll_accept(
    listener: Option<&UnixListener>,
    wake_rx: &UnixStream,
    signals: &SignalPipe,
    timeout: Option<&Timespec>,
) -> (bool, bool) {
    let mut fds = Vec::with_capacity(3);
    let has_listener = listener.is_some();
    if let Some(listener) = listener {
        fds.push(PollFd::new(listener, PollFlags::IN));
    }
    fds.push(PollFd::new(wake_rx, PollFlags::IN));
    let sig_idx = fds.len();
    fds.push(PollFd::new(signals, PollFlags::IN));
    match poll(&mut fds, timeout) {
        Ok(_) => (
            has_listener && fds[0].revents().contains(PollFlags::IN),
            fds[sig_idx].revents().contains(PollFlags::IN),
        ),
        Err(Errno::INTR) => (false, true),
        Err(_) => (false, false),
    }
}

fn drain_wake(wake_rx: &mut UnixStream) {
    let mut buf = [0_u8; 64];
    loop {
        match wake_rx.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}
