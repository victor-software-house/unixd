//! Sans-IO framing codecs: newline-delimited JSON ([`NdjsonCodec`]) and
//! 4-byte length-prefixed binary frames ([`LengthPrefixedCodec`]).

use std::{error::Error, fmt};

use memchr::memchr;

/// Failure encoding a payload into wire frame bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecError {
    /// The encoded frame exceeds `max_frame_bytes`.
    FrameTooLarge,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge => f.write_str("frame exceeds configured byte limit"),
        }
    }
}

impl Error for CodecError {}

/// Step outcome produced by [`FrameCodec::decode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeStep {
    /// A complete frame payload was extracted from the front of the buffer.
    Frame(Vec<u8>),
    /// More bytes are required before a complete frame is available.
    Incomplete,
    /// The incoming frame exceeds `max_frame_bytes`; close the peer without
    /// buffering more bytes.
    Oversize,
}

/// Sans-IO framing strategy turning raw payloads into bounded wire frames and
/// back.
pub trait FrameCodec: Clone + Default + Send + Sync + 'static {
    /// Appends the framed representation of `payload` to `out`.
    ///
    /// # Errors
    ///
    /// [`CodecError::FrameTooLarge`] if the encoded frame exceeds
    /// `max_frame_bytes`; `out` is left unchanged on error.
    fn encode(
        &self,
        payload: &[u8],
        out: &mut Vec<u8>,
        max_frame_bytes: usize,
    ) -> Result<(), CodecError>;

    /// Attempts to extract one complete frame from `buf`.
    ///
    /// `scan_from` is the byte offset where newly arrived bytes begin, so
    /// delimiter-based codecs avoid rescanning earlier bytes.
    fn decode(&self, buf: &mut Vec<u8>, scan_from: usize, max_frame_bytes: usize) -> DecodeStep;

    /// Maximum wire bytes that may sit in the read buffer before an incomplete
    /// frame is guaranteed to be oversize.
    fn max_wire_bytes(&self, max_frame_bytes: usize) -> usize {
        max_frame_bytes
    }
}

/// Newline-delimited JSON framing (`<payload>\n`).
///
/// `max_frame_bytes` counts the payload plus its trailing `\n`. Scanning uses
/// `memchr` on newly arrived bytes only (`O(n)` total across chunked reads).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NdjsonCodec;

impl FrameCodec for NdjsonCodec {
    fn encode(
        &self,
        payload: &[u8],
        out: &mut Vec<u8>,
        max_frame_bytes: usize,
    ) -> Result<(), CodecError> {
        let total = payload.len().saturating_add(1);
        if total > max_frame_bytes {
            return Err(CodecError::FrameTooLarge);
        }
        out.reserve(total);
        out.extend_from_slice(payload);
        out.push(b'\n');
        Ok(())
    }

    fn decode(&self, buf: &mut Vec<u8>, scan_from: usize, max_frame_bytes: usize) -> DecodeStep {
        let start = scan_from.min(buf.len());
        let tail = buf.get(start..).unwrap_or_default();
        if let Some(rel) = memchr(b'\n', tail) {
            let nl = start + rel;
            if nl >= max_frame_bytes {
                return DecodeStep::Oversize;
            }
            let mut frame: Vec<u8> = buf.drain(..=nl).collect();
            frame.pop();
            return DecodeStep::Frame(frame);
        }
        if buf.len() >= max_frame_bytes {
            DecodeStep::Oversize
        } else {
            DecodeStep::Incomplete
        }
    }
}

/// 4-byte big-endian length-prefixed binary framing (`[len: u32 BE][payload]`).
///
/// Checks the announced payload length against `max_frame_bytes` immediately
/// upon receiving the 4-byte header, rejecting oversize frames before
/// buffering them, and writes header + payload in one contiguous buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LengthPrefixedCodec;

impl LengthPrefixedCodec {
    /// Size in bytes of the big-endian length prefix.
    pub const HEADER_BYTES: usize = 4;
}

impl FrameCodec for LengthPrefixedCodec {
    fn encode(
        &self,
        payload: &[u8],
        out: &mut Vec<u8>,
        max_frame_bytes: usize,
    ) -> Result<(), CodecError> {
        if payload.len() > max_frame_bytes {
            return Err(CodecError::FrameTooLarge);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "payload length exceeding u32::MAX is reported as FrameTooLarge"
        )]
        let len = u32::try_from(payload.len()).map_err(|_| CodecError::FrameTooLarge)?;
        out.reserve(Self::HEADER_BYTES.saturating_add(payload.len()));
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        Ok(())
    }

    fn decode(&self, buf: &mut Vec<u8>, _scan_from: usize, max_frame_bytes: usize) -> DecodeStep {
        let Some(&header) = buf.first_chunk::<{ Self::HEADER_BYTES }>() else {
            return DecodeStep::Incomplete;
        };
        match usize::try_from(u32::from_be_bytes(header)) {
            Ok(payload_len) if payload_len <= max_frame_bytes => {
                let total = Self::HEADER_BYTES.saturating_add(payload_len);
                let Some(frame) = buf.get(Self::HEADER_BYTES..total).map(<[u8]>::to_vec) else {
                    return DecodeStep::Incomplete;
                };
                buf.drain(..total);
                DecodeStep::Frame(frame)
            }
            Ok(_) | Err(_) => DecodeStep::Oversize,
        }
    }

    fn max_wire_bytes(&self, max_frame_bytes: usize) -> usize {
        max_frame_bytes.saturating_add(Self::HEADER_BYTES)
    }
}
