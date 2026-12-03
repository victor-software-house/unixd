//! 64 KiB buffered blocking Unix stream framing with per-syscall deadline
//! refresh, `EINTR` retries, and preserved trailing bytes across handshakes.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use std::{error, fmt};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::codec::{CodecError, DecodeStep, FrameCodec, NdjsonCodec};

/// Chunk size read per `read(2)` syscall (64 KiB per daemon framing standard).
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Why a blocking framed read or write failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FrameIoError {
    /// Deadline expired before the frame finished.
    Timeout,
    /// Peer closed the stream cleanly at a frame boundary.
    Closed,
    /// Outbound or inbound frame exceeded `max_frame_bytes`.
    FrameTooLarge,
    /// Peer closed mid-frame or sent bytes that failed JSON decoding.
    InvalidFrame,
    /// Outbound JSON serialization failed.
    Encode,
    /// Underlying OS socket I/O error.
    Io(io::Error),
}

impl fmt::Display for FrameIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("frame I/O timed out"),
            Self::Closed => f.write_str("peer closed the connection"),
            Self::FrameTooLarge => f.write_str("frame exceeded the configured byte limit"),
            Self::InvalidFrame => f.write_str("peer sent an invalid or truncated frame"),
            Self::Encode => f.write_str("payload could not be serialized"),
            Self::Io(error) => write!(f, "socket I/O failed: {error}"),
        }
    }
}

impl error::Error for FrameIoError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Timeout
            | Self::Closed
            | Self::FrameTooLarge
            | Self::InvalidFrame
            | Self::Encode => None,
        }
    }
}

impl From<CodecError> for FrameIoError {
    fn from(error: CodecError) -> Self {
        match error {
            CodecError::FrameTooLarge => Self::FrameTooLarge,
        }
    }
}

/// Buffered blocking Unix stream reader and writer.
///
/// Reads in 64 KiB chunks and retains unread trailing bytes between calls, so
/// a handshake reply and a pipelined first server push arriving in the same
/// packet are both delivered with zero byte loss and minimal syscalls.
#[derive(Debug)]
pub struct FrameStream<C = NdjsonCodec> {
    stream: UnixStream,
    codec: C,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    max_frame_bytes: usize,
    retained_buffer_bytes: usize,
}

impl FrameStream<NdjsonCodec> {
    /// Wraps `stream` with [`NdjsonCodec`].
    #[must_use]
    pub const fn new(
        stream: UnixStream,
        max_frame_bytes: usize,
        retained_buffer_bytes: usize,
    ) -> Self {
        Self::with_codec(stream, NdjsonCodec, max_frame_bytes, retained_buffer_bytes)
    }
}

impl<C: FrameCodec> FrameStream<C> {
    /// Wraps `stream` with a custom [`FrameCodec`].
    #[must_use]
    pub const fn with_codec(
        stream: UnixStream,
        codec: C,
        max_frame_bytes: usize,
        retained_buffer_bytes: usize,
    ) -> Self {
        Self {
            stream,
            codec,
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            max_frame_bytes,
            retained_buffer_bytes,
        }
    }

    /// Borrows the underlying `UnixStream`.
    #[must_use]
    pub const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Writes raw `payload` framed by `C` under an optional `deadline`,
    /// refreshing `SO_SNDTIMEO` before each write syscall and retrying `EINTR`.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::FrameTooLarge`], [`FrameIoError::Timeout`],
    /// [`FrameIoError::Closed`], or [`FrameIoError::Io`].
    pub fn write_frame(
        &mut self,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), FrameIoError> {
        self.write_buf.clear();
        self.codec
            .encode(payload, &mut self.write_buf, self.max_frame_bytes)?;
        let result = write_all_blocking(&self.stream, deadline, &self.write_buf);
        if self.write_buf.capacity() > self.retained_buffer_bytes {
            self.write_buf = Vec::new();
        } else {
            self.write_buf.clear();
        }
        result
    }

    /// Serializes `value` as JSON and writes it as one frame.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::Encode`] or any error from [`Self::write_frame`].
    pub fn write_json<T: Serialize>(
        &mut self,
        value: &T,
        deadline: Option<Instant>,
    ) -> Result<(), FrameIoError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "serializer errors can quote caller secrets, which transport errors must not echo"
        )]
        let payload = serde_json::to_vec(value).map_err(|_| FrameIoError::Encode)?;
        self.write_frame(&payload, deadline)
    }

    /// Reads the next complete frame payload under an optional `deadline`,
    /// pulling up to 64 KiB per `read(2)` syscall while checking any already
    /// buffered bytes first.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::Closed`], [`FrameIoError::Timeout`],
    /// [`FrameIoError::FrameTooLarge`], [`FrameIoError::InvalidFrame`], or
    /// [`FrameIoError::Io`].
    pub fn read_frame(&mut self, deadline: Option<Instant>) -> Result<Vec<u8>, FrameIoError> {
        let mut scan_from = 0;
        let wire_cap = self.codec.max_wire_bytes(self.max_frame_bytes);

        loop {
            match self
                .codec
                .decode(&mut self.read_buf, scan_from, self.max_frame_bytes)
            {
                DecodeStep::Frame(frame) => {
                    self.maybe_shrink_read_buf();
                    return Ok(frame);
                }
                DecodeStep::Oversize => return Err(FrameIoError::FrameTooLarge),
                DecodeStep::Incomplete => {}
            }

            let room = wire_cap
                .saturating_add(1)
                .saturating_sub(self.read_buf.len());
            if room == 0 {
                return Err(FrameIoError::FrameTooLarge);
            }
            let timeout = remaining(deadline)?;
            self.stream
                .set_read_timeout(timeout)
                .map_err(map_io_timeout)?;
            let start = self.read_buf.len();
            let to_read = READ_CHUNK_BYTES.min(room);
            self.read_buf.resize(start + to_read, 0);
            let read_result = (&self.stream).read(&mut self.read_buf[start..]);
            match read_result {
                Ok(0) => {
                    self.read_buf.truncate(start);
                    return Err(if self.read_buf.is_empty() {
                        FrameIoError::Closed
                    } else {
                        FrameIoError::InvalidFrame
                    });
                }
                Ok(read) => {
                    self.read_buf.truncate(start + read);
                    scan_from = start;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {
                    self.read_buf.truncate(start);
                }
                Err(error) => {
                    self.read_buf.truncate(start);
                    return Err(map_io_timeout(error));
                }
            }
        }
    }

    /// Reads the next frame and decodes it from JSON into `T`.
    ///
    /// # Errors
    ///
    /// Any error from [`Self::read_frame`], or [`FrameIoError::InvalidFrame`]
    /// if JSON deserialization fails.
    pub fn read_json<T: DeserializeOwned>(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<T, FrameIoError> {
        let payload = self.read_frame(deadline)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "parser errors can quote peer bytes, which transport errors must not echo"
        )]
        serde_json::from_slice(&payload).map_err(|_| FrameIoError::InvalidFrame)
    }

    /// Clears socket read and write timeouts on the underlying descriptor.
    pub fn clear_timeouts(&self) {
        let _ = self.stream.set_read_timeout(None);
        let _ = self.stream.set_write_timeout(None);
    }

    /// Shuts down the write half of the socket (used by one-shot RPC clients
    /// after sending the request frame).
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if `shutdown(SHUT_WR)` fails.
    pub fn shutdown_write(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Write)
    }

    /// Shuts down both directions of the socket, waking any blocked reader or
    /// writer immediately.
    pub fn shutdown_both(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Clones the write half into an independent [`FrameWriter`] so a reader
    /// thread can keep [`Self`]'s buffered unread bytes while a writer thread
    /// sends outbound frames concurrently.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if cloning the descriptor fails.
    pub fn clone_writer(&self) -> io::Result<FrameWriter<C>> {
        Ok(FrameWriter {
            stream: self.stream.try_clone()?,
            codec: self.codec.clone(),
            write_buf: Vec::new(),
            max_frame_bytes: self.max_frame_bytes,
            retained_buffer_bytes: self.retained_buffer_bytes,
        })
    }

    fn maybe_shrink_read_buf(&mut self) {
        if self.read_buf.is_empty() && self.read_buf.capacity() > self.retained_buffer_bytes {
            self.read_buf = Vec::new();
        }
    }
}

/// Independent write-side handle created by [`FrameStream::clone_writer`].
#[derive(Debug)]
pub struct FrameWriter<C = NdjsonCodec> {
    stream: UnixStream,
    codec: C,
    write_buf: Vec<u8>,
    max_frame_bytes: usize,
    retained_buffer_bytes: usize,
}

impl<C: FrameCodec> FrameWriter<C> {
    /// Writes raw `payload` framed by `C` under an optional `deadline`.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::FrameTooLarge`], [`FrameIoError::Timeout`],
    /// [`FrameIoError::Closed`], or [`FrameIoError::Io`].
    pub fn write_frame(
        &mut self,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), FrameIoError> {
        self.write_buf.clear();
        self.codec
            .encode(payload, &mut self.write_buf, self.max_frame_bytes)?;
        let result = write_all_blocking(&self.stream, deadline, &self.write_buf);
        if self.write_buf.capacity() > self.retained_buffer_bytes {
            self.write_buf = Vec::new();
        } else {
            self.write_buf.clear();
        }
        result
    }

    /// Serializes `value` as JSON and writes it as one frame.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::Encode`] or any error from [`Self::write_frame`].
    pub fn write_json<T: Serialize>(
        &mut self,
        value: &T,
        deadline: Option<Instant>,
    ) -> Result<(), FrameIoError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "serializer errors can quote caller secrets, which transport errors must not echo"
        )]
        let payload = serde_json::to_vec(value).map_err(|_| FrameIoError::Encode)?;
        self.write_frame(&payload, deadline)
    }

    /// Shuts down both directions of the socket.
    pub fn shutdown_both(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Computes remaining time before `deadline`, returning
/// [`FrameIoError::Timeout`] if expired.
///
/// # Errors
///
/// [`FrameIoError::Timeout`] when `deadline` has already elapsed.
pub fn remaining(deadline: Option<Instant>) -> Result<Option<Duration>, FrameIoError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .map(Some)
        .ok_or(FrameIoError::Timeout)
}

fn write_all_blocking(
    stream: &UnixStream,
    deadline: Option<Instant>,
    frame: &[u8],
) -> Result<(), FrameIoError> {
    let mut writer = stream;
    let mut rest = frame;
    while !rest.is_empty() {
        let timeout = remaining(deadline)?;
        stream.set_write_timeout(timeout).map_err(map_io_timeout)?;
        let written = match writer.write(rest) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            written => written.map_err(map_io_timeout)?,
        };
        if written == 0 {
            return Err(FrameIoError::Closed);
        }
        rest = &rest[written..];
    }
    Ok(())
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non_exhaustive, so non-timeout errors wrap as FrameIoError::Io"
)]
fn map_io_timeout(error: io::Error) -> FrameIoError {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => FrameIoError::Timeout,
        _ => FrameIoError::Io(error),
    }
}
