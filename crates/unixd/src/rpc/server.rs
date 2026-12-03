//! One-shot NDJSON RPC server built on `rustix::event::poll` and a fixed
//! worker thread pool with zero Tokio dependency.

use std::fmt::Display;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::Shutdown as NetShutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::frame::{read_blocking_oneshot, write_blocking};
use crate::platform::memory;
use crate::platform::signal::SignalPipe;
use crate::platform::sys::{own_uid, peer_uid};
use crate::server::{BoundListener, ListenerSource, StartupError};
use crate::wire::{Fault, Outcome, Protocol, RpcRequest, RpcResponse};
use crate::{Lifecycle, Limits, Shutdown};

/// An error returned by an [`RpcHandler`]. Its code and retryable flag go on
/// the wire as-is, and its `Display` output becomes [`Fault::message`].
pub trait Failure: Display {
    /// Stable machine-readable error code.
    fn code(&self) -> &str;
    /// Whether retrying the same request may succeed later.
    fn retryable(&self) -> bool;
    /// Optional structured context for [`Fault::details`].
    fn details(&self) -> Option<Value> {
        None
    }
}

/// Answers one decoded RPC request synchronously inside the server's bounded
/// worker pool.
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

/// One-shot NDJSON RPC server (one request, one response, then close) backed
/// by a `rustix::event::poll` accept loop and a fixed worker pool.
pub struct RpcServer<H: RpcHandler> {
    handler: Arc<H>,
    protocol: Protocol,
    limits: Limits,
    expected_uid: u32,
}

impl<H: RpcHandler> fmt::Debug for RpcServer<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcServer")
            .field("protocol", &self.protocol)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<H: RpcHandler + 'static> RpcServer<H> {
    /// Creates an RPC server backed by `handler`.
    #[must_use]
    pub fn new(handler: Arc<H>, protocol: Protocol, limits: Limits) -> Self {
        Self {
            handler,
            protocol,
            limits,
            expected_uid: own_uid(),
        }
    }

    /// Overrides the expected peer UID (for testing peer rejection).
    #[doc(hidden)]
    #[must_use]
    pub const fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = uid;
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
        shutdown.register_waker(wake_tx.try_clone()?);
        let wake_tx = Arc::new(Mutex::new(wake_tx));

        let workers = self.limits.rpc_workers.max(1);
        let (job_tx, job_rx) = mpsc::sync_channel::<UnixStream>(workers.saturating_mul(8).max(16));
        let job_rx = Arc::new(Mutex::new(job_rx));
        let active = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(spawn_worker(WorkerContext {
                handler: Arc::clone(&self.handler),
                protocol: self.protocol,
                limits: self.limits,
                expected_uid: self.expected_uid,
                rx: Arc::clone(&job_rx),
                active: Arc::clone(&active),
                wake_tx: Arc::clone(&wake_tx),
            }));
        }

        let mut idle_since = Some(Instant::now());
        loop {
            drain_wake(&mut wake_rx);
            if signals.drain() || shutdown.is_requested() {
                break;
            }
            if active.load(Ordering::Acquire) == 0 {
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
            let timeout = poll_timeout(idle_since, lifecycle.idle_timeout, shutdown);
            let (listener_ready, signal_ready) =
                poll_accept(&listener, &wake_rx, &signals, timeout.as_ref());
            if signal_ready && signals.drain() {
                break;
            }
            if listener_ready {
                accept_into_pool(&listener, &job_tx, &active, &mut idle_since);
            }
        }

        drop(listener);
        drop(job_tx);
        wait_for_workers(handles, lifecycle.drain_timeout);
        Ok(())
    }

    /// Serves one blocking RPC connection directly (single request, single
    /// response, then close).
    pub fn serve_connection(&self, stream: &UnixStream) {
        serve_one(
            stream,
            self.handler.as_ref(),
            self.protocol,
            self.limits,
            self.expected_uid,
        );
    }
}

struct WorkerContext<H> {
    handler: Arc<H>,
    protocol: Protocol,
    limits: Limits,
    expected_uid: u32,
    rx: Arc<Mutex<Receiver<UnixStream>>>,
    active: Arc<AtomicUsize>,
    wake_tx: Arc<Mutex<UnixStream>>,
}

fn spawn_worker<H: RpcHandler + 'static>(ctx: WorkerContext<H>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            let next = ctx.rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(stream) = next else {
                break;
            };
            serve_one(
                &stream,
                ctx.handler.as_ref(),
                ctx.protocol,
                ctx.limits,
                ctx.expected_uid,
            );
            drop(stream);
            if ctx.active.fetch_sub(1, Ordering::AcqRel) == 1 {
                let mut wake = ctx.wake_tx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = wake.write(&[1_u8]);
            }
        }
    })
}

fn accept_into_pool(
    listener: &UnixListener,
    job_tx: &SyncSender<UnixStream>,
    active: &AtomicUsize,
    idle_since: &mut Option<Instant>,
) {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                *idle_since = None;
                if job_tx.try_send(stream).is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn serve_one<H: RpcHandler>(
    stream: &UnixStream,
    handler: &H,
    protocol: Protocol,
    limits: Limits,
    expected_uid: u32,
) {
    if peer_uid(stream).ok() != Some(expected_uid) {
        return;
    }
    let read_deadline = Some(Instant::now() + limits.read_timeout);
    let Ok(line) = read_blocking_oneshot(stream, read_deadline, limits.max_frame_bytes) else {
        return;
    };
    let Ok(envelope) = serde_json::from_slice::<RpcRequest<&RawValue>>(&line) else {
        return;
    };
    let outcome = dispatch(handler, protocol, envelope.protocol, envelope.body.get());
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
    let write_deadline = Some(Instant::now() + limits.write_timeout);
    let _ = write_blocking(stream, write_deadline, &frame);
    let _ = stream.shutdown(NetShutdown::Write);
}

fn dispatch<H: RpcHandler>(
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
    match handler.handle(request) {
        Ok(response) => Outcome::Ok(response),
        Err(error) => Outcome::Err(Fault {
            code: error.code().to_owned(),
            message: error.to_string(),
            retryable: error.retryable(),
            details: error.details(),
        }),
    }
}

fn wait_for_workers(handles: Vec<thread::JoinHandle<()>>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for handle in handles {
            let _ = handle.join();
        }
        let _ = tx.send(());
    });
    let left = deadline.saturating_duration_since(Instant::now());
    let _ = rx.recv_timeout(left);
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
    listener: &UnixListener,
    wake_rx: &UnixStream,
    signals: &SignalPipe,
    timeout: Option<&Timespec>,
) -> (bool, bool) {
    let mut fds = [
        PollFd::new(listener, PollFlags::IN),
        PollFd::new(wake_rx, PollFlags::IN),
        PollFd::new(signals, PollFlags::IN),
    ];
    match poll(&mut fds, timeout) {
        Ok(_) => (
            fds[0].revents().contains(PollFlags::IN),
            fds[2].revents().contains(PollFlags::IN),
        ),
        Err(Errno::INTR) => (false, true),
        Err(_) => (false, false),
    }
}

fn drain_wake(wake_rx: &mut UnixStream) {
    let mut buf = [0_u8; 64];
    loop {
        match wake_rx.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if error.kind() == ErrorKind::WouldBlock
                    || error.kind() == ErrorKind::Interrupted =>
            {
                break;
            }
            Err(_) => break,
        }
    }
}
