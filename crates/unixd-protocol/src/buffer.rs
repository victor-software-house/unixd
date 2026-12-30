//! Non-blocking incremental frame buffer for `poll`-driven servers.

use std::{
    io::{ErrorKind, Read as _, Write as _},
    os::unix::net::UnixStream,
};

use serde::Serialize;

use crate::codec::{DecodeStep, FrameCodec, NdjsonCodec};

/// Result of reading non-blocking bytes into [`FrameBuffer`].
#[derive(Debug)]
pub struct ReadOutcome {
    /// Decoded complete frame payloads ready for dispatch.
    pub frames: Vec<Vec<u8>>,
    /// Peer closed the socket or encountered an I/O error.
    pub closed: bool,
    /// A frame exceeded `max_frame_bytes`.
    pub oversize: bool,
}

/// Result of flushing queued outbound bytes from [`FrameBuffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushOutcome {
    /// Bytes written to the kernel socket buffer in this pass.
    pub wrote_bytes: usize,
    /// Socket broke or returned EOF and should be closed.
    pub closed: bool,
}

/// Non-blocking incremental reader and buffered writer with size caps and
/// buffer reclamation after draining past `retained_buffer_bytes`.
#[derive(Debug)]
pub struct FrameBuffer<C = NdjsonCodec> {
    codec: C,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    write_pos: usize,
    max_frame_bytes: usize,
    retained_buffer_bytes: usize,
}

impl FrameBuffer<NdjsonCodec> {
    /// Creates an NDJSON frame buffer with the given frame and retention caps.
    #[must_use]
    pub const fn new(max_frame_bytes: usize, retained_buffer_bytes: usize) -> Self {
        Self::with_codec(NdjsonCodec, max_frame_bytes, retained_buffer_bytes)
    }
}

impl<C: FrameCodec> FrameBuffer<C> {
    /// Creates a frame buffer using `codec`.
    #[must_use]
    pub const fn with_codec(
        codec: C,
        max_frame_bytes: usize,
        retained_buffer_bytes: usize,
    ) -> Self {
        Self {
            codec,
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            write_pos: 0,
            max_frame_bytes,
            retained_buffer_bytes,
        }
    }

    /// Returns whether unsent outbound bytes remain buffered.
    #[must_use]
    pub const fn has_pending_write(&self) -> bool {
        self.write_pos < self.write_buf.len()
    }

    /// Number of unsent outbound bytes currently buffered.
    #[must_use]
    pub const fn pending_write_len(&self) -> usize {
        self.write_buf.len().saturating_sub(self.write_pos)
    }

    /// Frames raw `payload` bytes into the outbound buffer. Returns `false` if
    /// framing exceeded `max_frame_bytes`.
    pub fn queue_payload(&mut self, payload: &[u8]) -> bool {
        self.codec
            .encode(payload, &mut self.write_buf, self.max_frame_bytes)
            .is_ok()
    }

    /// Serializes `value` as JSON and frames it into the outbound buffer.
    /// Returns `false` if serialization failed or exceeded `max_frame_bytes`.
    pub fn queue_json<T: Serialize>(&mut self, value: &T) -> bool {
        let Ok(payload) = serde_json::to_vec(value) else {
            return false;
        };
        self.queue_payload(&payload)
    }

    /// Reads available bytes from a non-blocking `stream`, enforcing
    /// `max_frame_bytes` before buffering past the cap.
    pub fn read_nonblocking(&mut self, stream: &mut UnixStream) -> ReadOutcome {
        let mut frames = Vec::new();
        let mut closed = false;
        let mut oversize = false;
        let mut chunk = [0_u8; 8192];
        let wire_cap = self.codec.max_wire_bytes(self.max_frame_bytes);

        loop {
            let room = wire_cap
                .saturating_add(1)
                .saturating_sub(self.read_buf.len());
            if room == 0 {
                oversize = true;
                closed = true;
                break;
            }
            let to_read = chunk.len().min(room);
            let Some(dst) = chunk.get_mut(..to_read) else {
                break;
            };
            match stream.read(dst) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(read) => {
                    let prev_len = self.read_buf.len();
                    if let Some(slice) = chunk.get(..read) {
                        self.read_buf.extend_from_slice(slice);
                    }
                    let mut scan_from = prev_len;
                    loop {
                        match self
                            .codec
                            .decode(&mut self.read_buf, scan_from, self.max_frame_bytes)
                        {
                            DecodeStep::Frame(frame) => {
                                frames.push(frame);
                                scan_from = 0;
                            }
                            DecodeStep::Incomplete => break,
                            DecodeStep::Oversize => {
                                #[cfg(feature = "tracing")]
                                tracing::debug!(
                                    max_frame_bytes = self.max_frame_bytes,
                                    "unixd.frame.oversize"
                                );
                                oversize = true;
                                closed = true;
                                break;
                            }
                        }
                    }
                    if closed {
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
            frames,
            closed,
            oversize,
        }
    }

    /// Flushes queued bytes to a non-blocking `stream`, returning both bytes
    /// written and whether the connection broke.
    pub fn flush_nonblocking(&mut self, stream: &mut UnixStream) -> FlushOutcome {
        let mut wrote_bytes = 0;
        while let Some(pending) = self
            .write_buf
            .get(self.write_pos..)
            .filter(|slice| !slice.is_empty())
        {
            match stream.write(pending) {
                Ok(0) => {
                    return FlushOutcome {
                        wrote_bytes,
                        closed: true,
                    };
                }
                Ok(written) => {
                    self.write_pos += written;
                    wrote_bytes += written;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    return FlushOutcome {
                        wrote_bytes,
                        closed: false,
                    };
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    return FlushOutcome {
                        wrote_bytes,
                        closed: true,
                    };
                }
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
        FlushOutcome {
            wrote_bytes,
            closed: false,
        }
    }
}
