//! Error mapping for [`super::Connector`] and [`super::SessionClient`].

use std::{error, fmt, io};

use unixd_os::lock::LockError;
use unixd_os::process::SpawnError;
use unixd_protocol::FrameIoError;

/// Why connecting to or speaking with a persistent daemon failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConnectError {
    /// No daemon listens at the socket path.
    Unavailable,
    /// The operation exceeded its deadline.
    Timeout,
    /// The listening socket belongs to another user.
    PeerMismatch,
    /// A frame exceeded [`unixd_protocol::Limits::max_frame_bytes`].
    FrameTooLarge,
    /// The outbound frame could not be serialized.
    Encode,
    /// The peer closed the connection cleanly without a reply.
    Closed,
    /// The peer sent malformed JSON or an unexpected envelope.
    InvalidFrame,
    /// Spawning the managed daemon failed.
    Spawn(SpawnError),
    /// Acquiring or waiting on `start.lock` / `daemon.lock` failed.
    Lock(LockError),
    /// Any other socket I/O error.
    Io(io::Error),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("no daemon is listening"),
            Self::Timeout => f.write_str("the daemon did not answer in time"),
            Self::PeerMismatch => f.write_str("the daemon runs as another user"),
            Self::FrameTooLarge => f.write_str("a frame exceeded the size cap"),
            Self::Encode => f.write_str("the message could not be serialized"),
            Self::Closed => f.write_str("the daemon closed the connection"),
            Self::InvalidFrame => f.write_str("the daemon sent an invalid frame"),
            Self::Spawn(error) => write!(f, "failed to spawn daemon: {error}"),
            Self::Lock(error) => write!(f, "daemon lock error: {error}"),
            Self::Io(error) => write!(f, "socket error: {error}"),
        }
    }
}

impl error::Error for ConnectError {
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
            | Self::InvalidFrame => None,
        }
    }
}

impl From<LockError> for ConnectError {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

impl From<SpawnError> for ConnectError {
    fn from(error: SpawnError) -> Self {
        Self::Spawn(error)
    }
}

pub(crate) fn map_frame_err(error: FrameIoError) -> ConnectError {
    match error {
        FrameIoError::Timeout => ConnectError::Timeout,
        FrameIoError::Closed => ConnectError::Closed,
        FrameIoError::FrameTooLarge => ConnectError::FrameTooLarge,
        FrameIoError::Encode => ConnectError::Encode,
        FrameIoError::Io(io_error) => ConnectError::Io(io_error),
        FrameIoError::InvalidFrame | _ => ConnectError::InvalidFrame,
    }
}
