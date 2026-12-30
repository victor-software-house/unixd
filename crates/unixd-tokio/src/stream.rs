//! Buffered async Unix-socket frame reader and writer over any
//! [`unixd_protocol::FrameCodec`].

use std::io;

use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};
use unixd_protocol::{DecodeStep, FrameCodec, FrameIoError, NdjsonCodec};

/// Chunk size read per async socket read (64 KiB).
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Buffered async Unix-socket stream using `C` for framing.
#[derive(Debug)]
pub struct AsyncFrameStream<C = NdjsonCodec> {
    stream: UnixStream,
    codec: C,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    max_frame_bytes: usize,
    retained_buffer_bytes: usize,
}

impl AsyncFrameStream<NdjsonCodec> {
    /// Wraps a Tokio `UnixStream` using [`NdjsonCodec`].
    #[must_use]
    pub const fn new(
        stream: UnixStream,
        max_frame_bytes: usize,
        retained_buffer_bytes: usize,
    ) -> Self {
        Self::with_codec(stream, NdjsonCodec, max_frame_bytes, retained_buffer_bytes)
    }
}

impl<C: FrameCodec> AsyncFrameStream<C> {
    /// Wraps a Tokio `UnixStream` using a custom [`FrameCodec`].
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

    /// Borrows the underlying Tokio `UnixStream`.
    #[must_use]
    pub const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Reads the next complete frame payload.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::Closed`], [`FrameIoError::FrameTooLarge`],
    /// [`FrameIoError::InvalidFrame`], or [`FrameIoError::Io`].
    pub async fn read_frame(&mut self) -> Result<Vec<u8>, FrameIoError> {
        let mut scan_from = 0;
        let wire_cap = self.codec.max_wire_bytes(self.max_frame_bytes);

        loop {
            match self
                .codec
                .decode(&mut self.read_buf, scan_from, self.max_frame_bytes)
            {
                DecodeStep::Frame(frame) => {
                    if self.read_buf.is_empty()
                        && self.read_buf.capacity() > self.retained_buffer_bytes
                    {
                        self.read_buf = Vec::new();
                    }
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
            let start = self.read_buf.len();
            let to_read = READ_CHUNK_BYTES.min(room);
            self.read_buf.resize(start + to_read, 0);
            let Some(dst) = self.read_buf.get_mut(start..) else {
                self.read_buf.truncate(start);
                return Err(FrameIoError::FrameTooLarge);
            };
            match self.stream.read(dst).await {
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
                Err(error) => {
                    self.read_buf.truncate(start);
                    return Err(FrameIoError::Io(error));
                }
            }
        }
    }

    /// Reads the next frame and decodes it from JSON into `T`.
    ///
    /// # Errors
    ///
    /// Any [`FrameIoError`] from [`Self::read_frame`] or
    /// [`FrameIoError::InvalidFrame`] on invalid JSON.
    pub async fn read_json<T: DeserializeOwned>(&mut self) -> Result<T, FrameIoError> {
        let payload = self.read_frame().await?;
        #[expect(
            clippy::map_err_ignore,
            reason = "parser errors can quote peer bytes, which transport errors must not echo"
        )]
        serde_json::from_slice(&payload).map_err(|_| FrameIoError::InvalidFrame)
    }

    /// Encodes and writes one framed payload.
    ///
    /// # Errors
    ///
    /// [`FrameIoError::FrameTooLarge`] or [`FrameIoError::Io`].
    pub async fn write_frame(&mut self, payload: &[u8]) -> Result<(), FrameIoError> {
        self.write_buf.clear();
        self.codec
            .encode(payload, &mut self.write_buf, self.max_frame_bytes)?;
        let result = self
            .stream
            .write_all(&self.write_buf)
            .await
            .map_err(FrameIoError::Io);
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
    #[expect(
        clippy::future_not_send,
        reason = "value is serialized before the first await; requiring T: Sync would break semver"
    )]
    pub async fn write_json<T: Serialize>(&mut self, value: &T) -> Result<(), FrameIoError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "serializer errors can quote secrets, which transport errors must not echo"
        )]
        let payload = serde_json::to_vec(value).map_err(|_| FrameIoError::Encode)?;
        self.write_frame(&payload).await
    }

    /// Shuts down the write half of the socket.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if shutdown fails.
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.stream.shutdown().await
    }
}
