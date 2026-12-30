//! Blocking one-shot RPC client over 64 KiB buffered [`FrameStream`], with
//! peer-UID validation, single deadline, and optional hardened [`AutoStart`].

use std::{
    error::Error,
    fmt, io,
    os::unix::net::UnixStream,
    path::PathBuf,
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use bok::With;
use serde::{Serialize, de::DeserializeOwned};
use unixd_os::{
    identity::{peer_uid, trusted_listener},
    lock::{LockError, StartLock},
    socket::connect_with_timeout,
};
use unixd_protocol::{
    Fault, FrameIoError, FrameStream, Limits, Outcome, Protocol, RpcRequest, RpcResponse,
    stream::remaining,
};

use crate::client::{AutoStart, ConnectError};

const START_LOCK_NAME: &str = "start.lock";

/// Blocking client for one-shot RPC calls over a Unix socket.
#[derive(Clone, Debug, With)]
#[bok(with(only(limits, deadline, auto_start)))]
pub struct RpcClient {
    socket: PathBuf,
    protocol: Protocol,
    /// Framing limits.
    #[bok(with(const))]
    limits: Limits,
    /// Single deadline covering connect, auto-start, write, and read.
    #[bok(with(const))]
    deadline: Duration,
    /// Hardened self-spawn behind `start.lock` when no daemon answers.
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

    /// Sends `body` and returns the handler's decoded response.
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
            reason = "serializer errors can quote secrets, which transport errors must not carry"
        )]
        let payload = serde_json::to_vec(&request).map_err(|_| RpcError::Encode)?;
        if payload.len().saturating_add(1) > self.limits.max_frame_bytes {
            return Err(RpcError::FrameTooLarge);
        }
        let stream = self.connect_verified(deadline)?;
        let mut framed = FrameStream::new(
            stream,
            self.limits.max_frame_bytes,
            self.limits.retained_buffer_bytes,
        );
        framed
            .write_frame(&payload, Some(deadline))
            .map_err(map_frame_err)?;
        framed.shutdown_write().map_err(map_io_err)?;
        let response: RpcResponse<R> = framed.read_json(Some(deadline)).map_err(map_frame_err)?;
        if response.id == id {
            match response.outcome {
                Outcome::Ok(_) if response.protocol != self.protocol => Err(RpcError::InvalidFrame),
                Outcome::Ok(value) => Ok(value),
                Outcome::Err(fault) => Err(RpcError::Remote(fault)),
            }
        } else {
            Err(RpcError::InvalidFrame)
        }
    }

    fn connect_verified(&self, deadline: Instant) -> Result<UnixStream, RpcError> {
        let stream = match self.connect_once(deadline) {
            Ok(stream) => stream,
            Err(RpcError::Unavailable) if self.auto_start.is_some() => {
                self.spawn_and_connect(deadline)?
            }
            Err(error) => return Err(error),
        };
        let uid = peer_uid(&stream).map_err(map_io_err)?;
        if trusted_listener(uid) { Ok(stream) } else { Err(RpcError::PeerMismatch) }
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
        auto.spawn_and_wait(Some(deadline))
            .map_err(RpcError::Spawn)?;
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
    Spawn(ConnectError),
    /// Acquiring `start.lock` failed.
    Lock(LockError),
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
            Self::Spawn(error) => write!(f, "failed to start daemon: {error}"),
            Self::Lock(error) => write!(f, "daemon start lock failed: {error}"),
            Self::Io(error) => write!(f, "socket error: {error}"),
        }
    }
}

impl Error for RpcError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Spawn(error) => Some(error),
            Self::Lock(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Unavailable
            | Self::Timeout
            | Self::PeerMismatch
            | Self::FrameTooLarge
            | Self::Encode
            | Self::Closed
            | Self::InvalidFrame
            | Self::Remote(_) => None,
        }
    }
}

impl From<LockError> for RpcError {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

fn map_connect_err(error: io::Error) -> RpcError {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) {
        RpcError::Unavailable
    } else {
        map_io_err(error)
    }
}

fn map_io_err(error: io::Error) -> RpcError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        RpcError::Timeout
    } else {
        RpcError::Io(error)
    }
}

fn map_frame_err(error: FrameIoError) -> RpcError {
    match error {
        FrameIoError::Timeout => RpcError::Timeout,
        FrameIoError::Closed => RpcError::Closed,
        FrameIoError::FrameTooLarge => RpcError::FrameTooLarge,
        FrameIoError::Encode => RpcError::Encode,
        FrameIoError::Io(io_error) => map_io_err(io_error),
        FrameIoError::InvalidFrame | _ => RpcError::InvalidFrame,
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
