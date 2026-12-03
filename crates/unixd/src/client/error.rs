//! Error and frame encoding helpers for [`super::Connector`] and
//! [`super::SessionClient`].

use std::{error, fmt, io};

use serde::Serialize;

use crate::frame::FrameIoError;
use crate::platform::lock::LockError;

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
    /// A frame exceeded [`crate::Limits::max_frame_bytes`].
    FrameTooLarge,
    /// The outbound frame could not be serialized.
    Encode,
    /// The peer closed the connection cleanly without a reply.
    Closed,
    /// The peer sent malformed JSON or an unexpected envelope.
    InvalidFrame,
    /// Spawning the daemon executable failed.
    Spawn(io::Error),
    /// The spawned daemon exited or timed out before printing `ready`.
    NotReady,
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
            Self::NotReady => f.write_str("the spawned daemon did not become ready"),
            Self::Lock(error) => write!(f, "daemon lock error: {error}"),
            Self::Io(error) => write!(f, "socket error: {error}"),
        }
    }
}

impl error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Spawn(error) | Self::Io(error) => Some(error),
            Self::Lock(error) => Some(error),
            Self::Unavailable
            | Self::Timeout
            | Self::PeerMismatch
            | Self::FrameTooLarge
            | Self::Encode
            | Self::Closed
            | Self::InvalidFrame
            | Self::NotReady => None,
        }
    }
}

impl From<LockError> for ConnectError {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

pub(crate) fn encode_frame<T: Serialize>(
    value: &T,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, ConnectError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "serializer errors can quote request data, which transport errors must not echo"
    )]
    let mut frame = serde_json::to_vec(value).map_err(|_| ConnectError::Encode)?;
    frame.push(b'\n');
    if frame.len() > max_frame_bytes {
        return Err(ConnectError::FrameTooLarge);
    }
    Ok(frame)
}

pub(crate) fn map_frame_err(error: FrameIoError) -> ConnectError {
    match error {
        FrameIoError::Timeout => ConnectError::Timeout,
        FrameIoError::Closed => ConnectError::Closed,
        FrameIoError::TooLarge => ConnectError::FrameTooLarge,
        FrameIoError::Incomplete => ConnectError::InvalidFrame,
        FrameIoError::Io(io_error) => ConnectError::Io(io_error),
    }
}
