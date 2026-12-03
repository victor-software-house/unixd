//! Native non-blocking Tokio one-shot RPC client with peer-UID check, single
//! deadline, and optional hardened `SpawnSpec` auto-start.

use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{error, fmt, io, process};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;
use tokio::{task, time};
use unixd_os::identity::{peer_uid, trusted_listener};
use unixd_os::lock::{LockError, StartLock};
use unixd_os::process::{SpawnError, SpawnSpec, spawn_and_wait_ready};
use unixd_protocol::{Fault, FrameIoError, Limits, Outcome, Protocol, RpcRequest, RpcResponse};

use crate::stream::AsyncFrameStream;

const START_LOCK_NAME: &str = "start.lock";

/// Native non-blocking Tokio client for one-shot RPC calls over a Unix socket.
#[derive(Clone, Debug)]
pub struct AsyncRpcClient {
    socket: PathBuf,
    protocol: Protocol,
    limits: Limits,
    deadline: Duration,
    auto_start: Option<(SpawnSpec, Option<PathBuf>)>,
}

impl AsyncRpcClient {
    /// Creates an async RPC client for `socket` speaking `protocol`, with
    /// default [`Limits`] and a 5-second total deadline.
    pub fn new(socket: impl Into<PathBuf>, protocol: Protocol) -> Self {
        Self {
            socket: socket.into(),
            protocol,
            limits: Limits::default(),
            deadline: Duration::from_secs(5),
            auto_start: None,
        }
    }

    /// Sets the single deadline covering connect, auto-start, write, and read.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sets framing limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Enables hardened self-spawn behind `start.lock` when no daemon answers.
    #[must_use]
    pub fn with_auto_start(mut self, spec: SpawnSpec, runtime_dir: Option<PathBuf>) -> Self {
        self.auto_start = Some((spec, runtime_dir));
        self
    }

    /// Sends `body` asynchronously and returns the handler's decoded response.
    ///
    /// # Errors
    ///
    /// [`AsyncRpcError::Unavailable`] when no daemon listens and auto-start is
    /// off, [`AsyncRpcError::Remote`] with the handler's [`Fault`], or a
    /// transport error on timeout, peer mismatch, or invalid frame.
    pub async fn call<B: Serialize, R: DeserializeOwned>(
        &self,
        body: &B,
    ) -> Result<R, AsyncRpcError> {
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
        let payload = serde_json::to_vec(&request).map_err(|_| AsyncRpcError::Encode)?;
        if payload.len().saturating_add(1) > self.limits.max_frame_bytes {
            return Err(AsyncRpcError::FrameTooLarge);
        }

        let fut = async {
            let stream = match self.connect_once().await {
                Ok(stream) => stream,
                Err(AsyncRpcError::Unavailable) if self.auto_start.is_some() => {
                    self.spawn_and_connect(deadline).await?
                }
                Err(error) => return Err(error),
            };
            let uid = peer_uid(&stream).map_err(AsyncRpcError::Io)?;
            if !trusted_listener(uid) {
                return Err(AsyncRpcError::PeerMismatch);
            }
            let mut framed = AsyncFrameStream::new(
                stream,
                self.limits.max_frame_bytes,
                self.limits.retained_buffer_bytes,
            );
            framed.write_frame(&payload).await.map_err(map_frame_err)?;
            framed.shutdown().await.map_err(AsyncRpcError::Io)?;
            let response: RpcResponse<R> = framed.read_json().await.map_err(map_frame_err)?;
            if response.id != id {
                return Err(AsyncRpcError::InvalidFrame);
            }
            match response.outcome {
                Outcome::Ok(_) if response.protocol != self.protocol => {
                    Err(AsyncRpcError::InvalidFrame)
                }
                Outcome::Ok(value) => Ok(value),
                Outcome::Err(fault) => Err(AsyncRpcError::Remote(fault)),
            }
        };

        time::timeout(self.deadline, fut)
            .await
            .map_err(|_| AsyncRpcError::Timeout)?
    }

    async fn connect_once(&self) -> Result<UnixStream, AsyncRpcError> {
        UnixStream::connect(&self.socket).await.map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) {
                AsyncRpcError::Unavailable
            } else {
                AsyncRpcError::Io(error)
            }
        })
    }

    async fn spawn_and_connect(&self, deadline: Instant) -> Result<UnixStream, AsyncRpcError> {
        let Some((spec, runtime_dir)) = self.auto_start.clone() else {
            return Err(AsyncRpcError::Unavailable);
        };
        let dir = runtime_dir
            .or_else(|| self.socket.parent().map(Path::to_path_buf))
            .ok_or(AsyncRpcError::Unavailable)?;
        let socket = self.socket.clone();
        task::spawn_blocking(move || -> Result<(), AsyncRpcError> {
            let _lock = StartLock::acquire(dir.join(START_LOCK_NAME))?;
            if StdUnixStream::connect(&socket).is_ok() {
                return Ok(());
            }
            spawn_and_wait_ready(&spec, Some(deadline))?;
            Ok(())
        })
        .await
        .map_err(|_| AsyncRpcError::Io(io::Error::other("auto-start task aborted")))??;
        self.connect_once().await
    }
}

/// Why an [`AsyncRpcClient::call`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum AsyncRpcError {
    /// No daemon listens at the socket path.
    Unavailable,
    /// The total call deadline passed.
    Timeout,
    /// The socket belongs to another user.
    PeerMismatch,
    /// The request or response exceeded [`Limits::max_frame_bytes`].
    FrameTooLarge,
    /// The request body could not be serialized.
    Encode,
    /// The daemon closed the connection without a response.
    Closed,
    /// The response is malformed or mismatched in request ID / protocol.
    InvalidFrame,
    /// The handler or transport returned a [`Fault`].
    Remote(Fault),
    /// Auto-starting the managed daemon failed.
    Spawn(SpawnError),
    /// Acquiring `start.lock` failed.
    Lock(LockError),
    /// Any other socket I/O error.
    Io(io::Error),
}

impl fmt::Display for AsyncRpcError {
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

impl error::Error for AsyncRpcError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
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

impl From<SpawnError> for AsyncRpcError {
    fn from(error: SpawnError) -> Self {
        Self::Spawn(error)
    }
}

impl From<LockError> for AsyncRpcError {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "unixd_protocol::FrameIoError is non_exhaustive across crate boundaries"
)]
fn map_frame_err(error: FrameIoError) -> AsyncRpcError {
    match error {
        FrameIoError::Timeout => AsyncRpcError::Timeout,
        FrameIoError::Closed => AsyncRpcError::Closed,
        FrameIoError::FrameTooLarge => AsyncRpcError::FrameTooLarge,
        FrameIoError::InvalidFrame => AsyncRpcError::InvalidFrame,
        FrameIoError::Encode => AsyncRpcError::Encode,
        FrameIoError::Io(io_error) => AsyncRpcError::Io(io_error),
        _ => AsyncRpcError::InvalidFrame,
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
