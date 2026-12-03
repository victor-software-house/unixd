//! Bounded NDJSON framing for both non-blocking multiplexed connections and
//! blocking deadline-bounded clients.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use memchr::memchr;
use serde::Serialize;

/// Non-blocking incremental line reader and buffered writer with size caps and
/// buffer reclamation.
#[derive(Debug)]
pub(crate) struct FrameBuffer {
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    write_pos: usize,
    max_frame_bytes: usize,
    retained_buffer_bytes: usize,
}

/// Result of reading non-blocking bytes into [`FrameBuffer`].
#[derive(Debug)]
pub(crate) struct ReadOutcome {
    pub(crate) lines: Vec<Vec<u8>>,
    pub(crate) closed: bool,
    pub(crate) oversize: bool,
}

impl FrameBuffer {
    pub(crate) const fn new(max_frame_bytes: usize, retained_buffer_bytes: usize) -> Self {
        Self {
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            write_pos: 0,
            max_frame_bytes,
            retained_buffer_bytes,
        }
    }

    pub(crate) const fn has_pending_write(&self) -> bool {
        self.write_pos < self.write_buf.len()
    }

    pub(crate) const fn pending_write_len(&self) -> usize {
        self.write_buf.len().saturating_sub(self.write_pos)
    }

    /// Serializes `value` as one newline-terminated JSON frame into the write
    /// buffer. Returns `false` if serialization failed or exceeded
    /// `max_frame_bytes`.
    pub(crate) fn queue_json<T: Serialize>(&mut self, value: &T) -> bool {
        let start = self.write_buf.len();
        if serde_json::to_writer(&mut self.write_buf, value).is_err() {
            self.write_buf.truncate(start);
            return false;
        }
        self.write_buf.push(b'\n');
        let frame_len = self.write_buf.len() - start;
        if frame_len > self.max_frame_bytes {
            self.write_buf.truncate(start);
            return false;
        }
        true
    }

    /// Reads available bytes from a non-blocking `stream`, scanning only newly
    /// arrived bytes for `\n` and enforcing `max_frame_bytes` before buffering
    /// past the cap.
    pub(crate) fn read_nonblocking(&mut self, stream: &mut UnixStream) -> ReadOutcome {
        let mut lines = Vec::new();
        let mut closed = false;
        let mut oversize = false;
        let mut chunk = [0_u8; 8192];
        loop {
            let room = self
                .max_frame_bytes
                .saturating_add(1)
                .saturating_sub(self.read_buf.len());
            if room == 0 {
                oversize = true;
                closed = true;
                break;
            }
            let to_read = chunk.len().min(room);
            match stream.read(&mut chunk[..to_read]) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(read) => {
                    let prev_len = self.read_buf.len();
                    self.read_buf.extend_from_slice(&chunk[..read]);
                    let mut scan_from = prev_len;
                    while let Some(rel) = memchr(b'\n', &self.read_buf[scan_from..]) {
                        let nl = scan_from + rel;
                        if nl >= self.max_frame_bytes {
                            oversize = true;
                            closed = true;
                            break;
                        }
                        let mut line: Vec<u8> = self.read_buf.drain(..=nl).collect();
                        line.pop();
                        lines.push(line);
                        scan_from = 0;
                    }
                    if closed {
                        break;
                    }
                    if self.read_buf.len() >= self.max_frame_bytes {
                        oversize = true;
                        closed = true;
                        break;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if self.read_buf.is_empty() && self.read_buf.capacity() > self.retained_buffer_bytes {
            self.read_buf = Vec::new();
        }
        ReadOutcome {
            lines,
            closed,
            oversize,
        }
    }

    /// Flushes queued bytes to a non-blocking `stream`. Returns `true` if the
    /// connection broke and should be closed.
    pub(crate) fn flush_nonblocking(&mut self, stream: &mut UnixStream) -> bool {
        while self.write_pos < self.write_buf.len() {
            match stream.write(&self.write_buf[self.write_pos..]) {
                Ok(0) => return true,
                Ok(written) => self.write_pos += written,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return false,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return true,
            }
        }
        if self.write_pos == self.write_buf.len() {
            self.write_pos = 0;
            if self.write_buf.capacity() > self.retained_buffer_bytes {
                self.write_buf = Vec::new();
            } else {
                self.write_buf.clear();
            }
        }
        false
    }
}

/// Blocking frame I/O failure.
#[derive(Debug)]
pub(crate) enum FrameIoError {
    Timeout,
    Closed,
    TooLarge,
    Incomplete,
    Io(io::Error),
}

/// Writes one already-framed buffer (ending in `\n`) to a blocking `stream`,
/// refreshing the socket write timeout before every syscall and retrying
/// `EINTR`.
pub(crate) fn write_blocking(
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

/// Reads one newline-terminated frame up to `max_frame_bytes` (newline
/// included) from a blocking `stream` without reading past the newline into a
/// dropped buffer, refreshing the read timeout before every syscall.
pub(crate) fn read_blocking_exact(
    stream: &UnixStream,
    deadline: Option<Instant>,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, FrameIoError> {
    let mut reader = stream;
    let mut frame = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        let timeout = remaining(deadline)?;
        stream.set_read_timeout(timeout).map_err(map_io_timeout)?;
        let read = match reader.read(&mut byte) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            read => read.map_err(map_io_timeout)?,
        };
        if read == 0 {
            return Err(if frame.is_empty() {
                FrameIoError::Closed
            } else {
                FrameIoError::Incomplete
            });
        }
        if byte[0] == b'\n' {
            return Ok(frame);
        }
        if frame.len() + 1 >= max_frame_bytes {
            return Err(FrameIoError::TooLarge);
        }
        frame.push(byte[0]);
    }
}

/// Reads one newline-terminated frame using 8 KiB chunks (for one-shot
/// connections where nothing follows the reply). Scans only newly arrived
/// bytes with `memchr`.
pub(crate) fn read_blocking_oneshot(
    stream: &UnixStream,
    deadline: Option<Instant>,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, FrameIoError> {
    let mut reader = stream;
    let mut frame = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let timeout = remaining(deadline)?;
        stream.set_read_timeout(timeout).map_err(map_io_timeout)?;
        let read = match reader.read(&mut chunk) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            read => read.map_err(map_io_timeout)?,
        };
        if read == 0 {
            return Err(if frame.is_empty() {
                FrameIoError::Closed
            } else {
                FrameIoError::Incomplete
            });
        }
        let start = frame.len();
        frame.extend_from_slice(&chunk[..read]);
        if let Some(offset) = memchr(b'\n', &chunk[..read]) {
            let newline = start + offset;
            if newline >= max_frame_bytes {
                return Err(FrameIoError::TooLarge);
            }
            frame.truncate(newline);
            return Ok(frame);
        }
        if frame.len() >= max_frame_bytes {
            return Err(FrameIoError::TooLarge);
        }
    }
}

pub(crate) fn remaining(deadline: Option<Instant>) -> Result<Option<Duration>, FrameIoError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .map(Some)
        .ok_or(FrameIoError::Timeout)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non_exhaustive, so other kinds wrap as FrameIoError::Io"
)]
fn map_io_timeout(error: io::Error) -> FrameIoError {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => FrameIoError::Timeout,
        _ => FrameIoError::Io(error),
    }
}
