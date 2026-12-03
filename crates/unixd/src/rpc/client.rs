//! Blocking one-shot RPC client with single-deadline I/O, peer-UID validation,
//! and optional `AutoStart` self-spawn.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{error, fmt, io, process};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Limits;
use crate::client::AutoStart;
use crate::frame::{FrameIoError, read_blocking_oneshot, remaining, write_blocking};
use crate::platform::lock::{LockError, StartLock};
use crate::platform::sys::{connect_with_timeout, peer_uid, trusted_listener};
use crate::server::START_LOCK_NAME;
use crate::wire::{Fault, Outcome, Protocol, RpcRequest, RpcResponse};

/// Blocking client for one-shot RPC calls over a Unix socket.
#[derive(Clone, Debug)]
pub struct RpcClient {
    socket: PathBuf,
    protocol: Protocol,
    limits: Limits,
    deadline: Duration,
    auto_start: Option<AutoStart>,
}

impl RpcClient {
    /// Creates an RPC client for `socket` speaking `protocol`, with default
    /// [`Limits`] and a 5-second total deadline.
    pub fn new(socket: impl Into<PathBuf>, protocol: Protocol) -> Self {
        Self {
            socket: socket.into(),
            protocol,
            limits: Limits::default(),
            deadline: Duration::from_secs(5),
            auto_start: None,
        }
    }

    /// Sets the single deadline covering connect, write, and read together.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sets the frame size cap (reads [`Limits::max_frame_bytes`]).
    #[must_use]
    pub const fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Enables hardened self-spawn behind `start.lock` when no daemon answers.
    #[must_use]
    pub fn with_auto_start(mut self, auto_start: AutoStart) -> Self {
        self.auto_start = Some(auto_start);
        self
    }

    /// Sends `body` and returns the handler's response.
    ///
    /// # Errors
    ///
    /// [`RpcError::Unavailable`] when no daemon listens and auto-start is off,
    /// [`RpcError::Remote`] with the handler's [`Fault`], and transport errors
    /// for timeouts, peer mismatches, or malformed frames.
    pub fn call<B: Serialize, R: DeserializeOwned>(&self, body: &B) -> Result<R, RpcError> {
        let deadline = Instant::now() + self.deadline;
        let id = request_id();
        let request = RpcRequest {
            protocol: self.protocol,
            id: id.clone(),
            body,
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "serializer errors can quote request data, which errors must not carry"
        )]
        let mut frame = serde_json::to_vec(&request).map_err(|_| RpcError::Encode)?;
        frame.push(b'\n');
        if frame.len() > self.limits.max_frame_bytes {
            return Err(RpcError::FrameTooLarge);
        }
        let stream = match self.connect_once(deadline) {
            Ok(stream) => stream,
            Err(RpcError::Unavailable) if self.auto_start.is_some() => {
                self.spawn_and_connect(deadline)?
            }
            Err(error) => return Err(error),
        };
        let uid = peer_uid(&stream).map_err(map_io_err)?;
        if !trusted_listener(uid) {
            return Err(RpcError::PeerMismatch);
        }
        write_blocking(&stream, Some(deadline), &frame).map_err(map_frame_err)?;
        stream.shutdown(Shutdown::Write).map_err(map_io_err)?;
        let line = read_blocking_oneshot(&stream, Some(deadline), self.limits.max_frame_bytes)
            .map_err(map_frame_err)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "parser errors can quote peer bytes, which errors must not carry"
        )]
        let response: RpcResponse<R> =
            serde_json::from_slice(&line).map_err(|_| RpcError::InvalidFrame)?;
        if response.id != id {
            return Err(RpcError::InvalidFrame);
        }
        match response.outcome {
            Outcome::Ok(_) if response.protocol != self.protocol => Err(RpcError::InvalidFrame),
            Outcome::Ok(value) => Ok(value),
            Outcome::Err(fault) => Err(RpcError::Remote(fault)),
        }
    }

    fn connect_once(&self, deadline: Instant) -> Result<UnixStream, RpcError> {
        let timeout = remaining(Some(deadline)).map_err(map_frame_err)?;
        connect_with_timeout(&self.socket, timeout).map_err(map_connect_err)
    }

    fn spawn_and_connect(&self, deadline: Instant) -> Result<UnixStream, RpcError> {
        let Some(auto) = &self.auto_start else {
            return Err(RpcError::Unavailable);
        };
        let dir = auto
            .resolve_dir(&self.socket)
            .ok_or(RpcError::Unavailable)?;
        let _start_lock = StartLock::acquire(dir.join(START_LOCK_NAME))?;
        match self.connect_once(deadline) {
            Ok(stream) => return Ok(stream),
            Err(RpcError::Unavailable) => {}
            Err(error) => return Err(error),
        }
        auto.spawn_and_wait()
            .map_err(|error| RpcError::Spawn(error.to_string()))?;
        self.connect_once(deadline)
    }
}

/// Why an [`RpcClient::call`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum RpcError {
    /// No daemon listens at the socket path.
    Unavailable,
    /// The deadline passed.
    Timeout,
    /// The socket belongs to another user.
    PeerMismatch,
    /// The request or response exceeded [`Limits::max_frame_bytes`].
    FrameTooLarge,
    /// The request body could not be serialized.
    Encode,
    /// The daemon closed the connection without a response.
    Closed,
    /// The response is not a valid envelope matching this request.
    InvalidFrame,
    /// The handler or transport returned a [`Fault`].
    Remote(Fault),
    /// Auto-starting the managed daemon failed.
    Spawn(String),
    /// Any other socket error.
    Io(io::Error),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("no daemon is listening"),
            Self::Timeout => f.write_str("the daemon did not answer in time"),
            Self::PeerMismatch => f.write_str("the daemon runs as another user"),
            Self::FrameTooLarge => f.write_str("a frame is larger than the cap"),
            Self::Encode => f.write_str("the request could not be serialized"),
            Self::Closed => f.write_str("the daemon closed the connection"),
            Self::InvalidFrame => f.write_str("the daemon sent an invalid response"),
            Self::Remote(fault) => write!(f, "{}: {}", fault.code, fault.message),
            Self::Spawn(reason) => write!(f, "failed to start daemon: {reason}"),
            Self::Io(error) => write!(f, "socket error: {error}"),
        }
    }
}

impl error::Error for RpcError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Unavailable
            | Self::Timeout
            | Self::PeerMismatch
            | Self::FrameTooLarge
            | Self::Encode
            | Self::Closed
            | Self::InvalidFrame
            | Self::Remote(_)
            | Self::Spawn(_) => None,
        }
    }
}

impl From<LockError> for RpcError {
    fn from(error: LockError) -> Self {
        Self::Spawn(error.to_string())
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non_exhaustive, so other kinds wrap as RpcError::Io"
)]
fn map_connect_err(error: io::Error) -> RpcError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => RpcError::Unavailable,
        _ => map_io_err(error),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non_exhaustive, so other kinds wrap as RpcError::Io"
)]
fn map_io_err(error: io::Error) -> RpcError {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => RpcError::Timeout,
        _ => RpcError::Io(error),
    }
}

fn map_frame_err(error: FrameIoError) -> RpcError {
    match error {
        FrameIoError::Timeout => RpcError::Timeout,
        FrameIoError::Closed => RpcError::Closed,
        FrameIoError::TooLarge => RpcError::FrameTooLarge,
        FrameIoError::Incomplete => RpcError::InvalidFrame,
        FrameIoError::Io(io_error) => map_io_err(io_error),
    }
}

fn request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}",
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
