//! One-shot RPC server built on `unixd_os::events::Poller` (`kqueue(2)` /
//! `epoll(7)`) and a bounded worker pool with accept backpressure and clean
//! condvar drain.

use std::{
    fmt,
    io::{self, ErrorKind, Read as _, Write as _},
    os::{
        fd::AsFd as _,
        unix::net::{UnixListener, UnixStream},
    },
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use unixd_os::{
    activity::ActivityTransaction,
    events::{Event, EventKind, Interest, KernelSignal, Poller, Token},
    identity::{PeerPolicy, authorize_peer},
    memory,
    shutdown::Shutdown,
};
use unixd_protocol::{
    Failure, Fault, FrameStream, Lifecycle, Limits, Negotiation, Outcome, Protocol, ProtocolRange,
    RpcRequest, RpcResponse,
};

use crate::startup::{BoundListener, ListenerSource, StartupError};

const TOKEN_LISTENER: Token = Token::new(1);
const TOKEN_WAKE: Token = Token::new(2);
const TOKEN_PRESSURE: Token = Token::new(3);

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
    /// Returns [`Self::Error`], encoded in transit as [`Outcome::Err`].
    fn handle(&self, request: Self::Request) -> Result<Self::Response, Self::Error>;
}

/// One-shot NDJSON RPC server backed by a `kqueue(2)` / `epoll(7)` accept loop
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
    /// [`StartupError`] on listener setup or event-loop registration failure.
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
    /// [`StartupError`] on event-loop, signal, or wake-pipe setup failure.
    pub fn serve_bound(
        self,
        bound: BoundListener,
        lifecycle: Lifecycle,
        shutdown: &Shutdown,
    ) -> Result<(), StartupError> {
        let (listener, _guard) = bound.into_parts();
        let (mut wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        let _wake_guard = shutdown.register_pipe(wake_tx.try_clone()?);
        let wake_tx = Arc::new(Mutex::new(wake_tx));

        let mut poller = Poller::new()?;
        poller.register(wake_rx.as_fd(), TOKEN_WAKE, Interest::READ)?;
        poller.register(listener.as_fd(), TOKEN_LISTENER, Interest::READ)?;
        poller.watch_signals(&[KernelSignal::Int, KernelSignal::Term])?;
        if lifecycle.reclaim_on_pressure {
            let _ = poller.watch_memory_pressure(TOKEN_PRESSURE);
        }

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

        let mut listener_state = ListenerState::Armed;
        let mut loop_ctx = AcceptLoop {
            listener: &listener,
            wake_rx: &mut wake_rx,
            poller: &mut poller,
            job_tx: &job_tx,
            active: &active,
            capacity,
            lifecycle,
            shutdown,
            listener_state: &mut listener_state,
        };
        let run_result = loop_ctx.run();

        if listener_state == ListenerState::Armed {
            let _ = poller.deregister(listener.as_fd());
        }
        drop(listener);
        drop(job_tx);
        if finished.wait_timeout(lifecycle.drain_timeout) {
            for handle in handles {
                let _ = handle.join();
            }
        }
        run_result.map_err(StartupError::from)
    }

    /// Serves one blocking RPC connection directly (single request, single
    /// response, then close).
    pub fn serve_connection(&self, stream: UnixStream) {
        let _ = serve_one(
            stream,
            self.handler.as_ref(),
            self.protocols,
            self.limits,
            &self.peer_policy,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerState {
    Armed,
    Paused,
}

struct AcceptLoop<'a> {
    listener: &'a UnixListener,
    wake_rx: &'a mut UnixStream,
    poller: &'a mut Poller,
    job_tx: &'a SyncSender<UnixStream>,
    active: &'a AtomicUsize,
    capacity: usize,
    lifecycle: Lifecycle,
    shutdown: &'a Shutdown,
    listener_state: &'a mut ListenerState,
}

impl AcceptLoop<'_> {
    fn sync_listener_interest(&mut self, desired: ListenerState) -> io::Result<()> {
        match (*self.listener_state, desired) {
            (ListenerState::Paused, ListenerState::Armed) => {
                self.poller
                    .register(self.listener.as_fd(), TOKEN_LISTENER, Interest::READ)?;
                *self.listener_state = ListenerState::Armed;
            }
            (ListenerState::Armed, ListenerState::Paused) => {
                self.poller.deregister(self.listener.as_fd())?;
                *self.listener_state = ListenerState::Paused;
            }
            (ListenerState::Armed, ListenerState::Armed)
            | (ListenerState::Paused, ListenerState::Paused) => {}
        }
        Ok(())
    }

    fn run(&mut self) -> io::Result<()> {
        let mut events: Vec<Event> = Vec::with_capacity(16);
        let mut idle_since = Some(Instant::now());
        loop {
            drain_wake(self.wake_rx);
            if self.shutdown.is_requested() {
                break;
            }
            let current_active = self.active.load(Ordering::Acquire);
            if current_active == 0 {
                if idle_since.is_none() {
                    idle_since = Some(Instant::now());
                    if self.lifecycle.reclaim_on_idle {
                        memory::reclaim();
                    }
                }
                if let Some(since) = idle_since
                    && !self.lifecycle.idle_timeout.is_zero()
                    && since.elapsed() >= self.lifecycle.idle_timeout
                {
                    break;
                }
            } else {
                idle_since = None;
            }
            let desired = if current_active < self.capacity {
                ListenerState::Armed
            } else {
                ListenerState::Paused
            };
            self.sync_listener_interest(desired)?;
            let timeout = poll_timeout(idle_since, self.lifecycle.idle_timeout, self.shutdown);
            if let Err(err) = self.poller.wait(&mut events, timeout) {
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
                continue;
            }
            let mut listener_ready = false;
            let mut signal_received = false;
            for &event in &events {
                match event.kind {
                    EventKind::Signal(_) => signal_received = true,
                    EventKind::Io(readiness) if event.token == TOKEN_LISTENER => {
                        if readiness.readable {
                            listener_ready = true;
                        }
                    }
                    EventKind::Io(_)
                    | EventKind::FileChanged
                    | EventKind::ProcessExited { pid: _ }
                    | EventKind::MemoryPressure(_) => {}
                }
            }
            events.clear();
            if signal_received {
                break;
            }
            if listener_ready {
                accept_into_pool(
                    self.listener,
                    self.job_tx,
                    self.active,
                    self.capacity,
                    &mut idle_since,
                );
            }
        }
        Ok(())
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
        let done = *left == 0;
        drop(left);
        if done {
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
            let Some(wait) = deadline
                .checked_duration_since(Instant::now())
                .filter(|wait| !wait.is_zero())
            else {
                drop(left);
                return false;
            };
            let (next, _) = self
                .cond
                .wait_timeout(left, wait)
                .unwrap_or_else(PoisonError::into_inner);
            left = next;
        }
        drop(left);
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
            let _ = serve_one(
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
) -> Option<()> {
    let _activity = ActivityTransaction::begin();
    if authorize_peer(&stream, peer_policy).is_err() {
        #[cfg(feature = "tracing")]
        tracing::debug!("unixd.rpc.peer_rejected");
        return None;
    }
    let mut framed = FrameStream::new(stream, limits.max_frame_bytes, limits.retained_buffer_bytes);
    let read_deadline =
        (!limits.read_timeout.is_zero()).then(|| Instant::now() + limits.read_timeout);
    let line = framed.read_frame(read_deadline).ok()?;
    let envelope = serde_json::from_slice::<RpcRequest<&RawValue>>(&line).ok()?;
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
    Some(())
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
) -> Option<Duration> {
    if shutdown.is_requested() {
        return Some(Duration::ZERO);
    }
    let since = idle_since?;
    if idle_timeout.is_zero() {
        return None;
    }
    Some(idle_timeout.saturating_sub(since.elapsed()))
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
