//! Server-Sent Events (SSE) formatting and incremental sans-IO parsing for
//! Streamable HTTP MCP.

use std::{
    io::{self, ErrorKind, Write},
    mem, str,
};

use memchr::memchr;
use serde_json::Value;

use super::{HttpError, read_some_retry};

/// One Server-Sent Event frame (`event`, optional `id`, and UTF-8 `data`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    /// Optional SSE `event:` type (must not contain CR or LF).
    pub event: Option<String>,
    /// Optional SSE `id:` cursor (must not contain CR, LF, or NUL).
    pub id: Option<String>,
    /// Event payload (typically one serialized JSON-RPC 2.0 object).
    pub data: String,
}

impl SseEvent {
    /// Constructs a plain `data:` event with no custom `event:` or `id:`.
    #[must_use]
    pub fn data(payload: impl Into<String>) -> Self {
        Self {
            event: None,
            id: None,
            data: payload.into(),
        }
    }

    /// Constructs a `message` event carrying a JSON-RPC value.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if serializing `value` fails.
    pub fn json(value: &Value) -> Result<Self, serde_json::Error> {
        Ok(Self::data(serde_json::to_string(value)?))
    }

    /// Attaches a validated `event:` field.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::MalformedResponse`] if `event` contains CR or LF.
    pub fn with_event(mut self, event: impl Into<String>) -> Result<Self, HttpError> {
        let value = event.into();
        if contains_line_break(&value) {
            return Err(HttpError::MalformedResponse(
                "SSE event field contains line break",
            ));
        }
        self.event = Some(value);
        Ok(self)
    }

    /// Attaches a validated `id:` field.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::MalformedResponse`] if `id` contains CR, LF, or
    /// NUL.
    pub fn with_id(mut self, id: impl Into<String>) -> Result<Self, HttpError> {
        let value = id.into();
        if contains_line_break(&value) || value.contains('\0') {
            return Err(HttpError::MalformedResponse(
                "SSE id field contains invalid control character",
            ));
        }
        self.id = Some(value);
        Ok(self)
    }

    /// Encodes this event into wire SSE bytes ending with a blank line.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::MalformedResponse`] if `event` or `id` contains
    /// forbidden control characters.
    pub fn encode(&self) -> Result<Vec<u8>, HttpError> {
        let mut out = Vec::with_capacity(self.data.len().saturating_add(32));
        if let Some(event) = &self.event {
            if contains_line_break(event) {
                return Err(HttpError::MalformedResponse(
                    "SSE event field contains line break",
                ));
            }
            out.extend_from_slice(b"event: ");
            out.extend_from_slice(event.as_bytes());
            out.push(b'\n');
        }
        if let Some(id) = &self.id {
            if contains_line_break(id) || id.contains('\0') {
                return Err(HttpError::MalformedResponse(
                    "SSE id field contains invalid control character",
                ));
            }
            out.extend_from_slice(b"id: ");
            out.extend_from_slice(id.as_bytes());
            out.push(b'\n');
        }
        if self.data.is_empty() {
            out.extend_from_slice(b"data:\n");
        } else {
            for line in self.data.split('\n') {
                let clean = line.strip_suffix('\r').unwrap_or(line);
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(clean.as_bytes());
                out.push(b'\n');
            }
        }
        out.push(b'\n');
        Ok(out)
    }
}

fn contains_line_break(value: &str) -> bool {
    value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
}

/// Incremental sans-IO Server-Sent Events parser with a configurable per-event
/// byte limit.
#[derive(Debug)]
pub struct SseParser {
    max_event_bytes: usize,
    line_buf: Vec<u8>,
    event: Option<String>,
    id: Option<String>,
    data_lines: Vec<String>,
    buffered_event_bytes: usize,
}

impl SseParser {
    /// Creates an incremental SSE parser enforcing `max_event_bytes` (`0`
    /// disables the cap).
    #[must_use]
    pub const fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            line_buf: Vec::new(),
            event: None,
            id: None,
            data_lines: Vec::new(),
            buffered_event_bytes: 0,
        }
    }

    /// Feeds newly read `bytes` and pushes every completed [`SseEvent`] into
    /// `out`.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::BodyTooLarge`] if one event exceeds
    /// `max_event_bytes`, or [`HttpError::MalformedResponse`] on invalid UTF-8.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<SseEvent>) -> Result<(), HttpError> {
        let mut cursor = bytes;
        while !cursor.is_empty() {
            if let Some(pos) = memchr(b'\n', cursor) {
                let Some((segment, rest)) = cursor.split_at_checked(pos) else {
                    break;
                };
                self.append_line_bytes(segment)?;
                let line_bytes = mem::take(&mut self.line_buf);
                self.process_line(&line_bytes, out)?;
                cursor = rest.get(1..).unwrap_or_default();
            } else {
                self.append_line_bytes(cursor)?;
                break;
            }
        }
        Ok(())
    }

    /// Finishes parsing at stream EOF and flushes any pending event whose
    /// trailing blank line was omitted by the peer.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::MalformedResponse`] on invalid UTF-8.
    pub fn finish(&mut self, out: &mut Vec<SseEvent>) -> Result<(), HttpError> {
        if !self.line_buf.is_empty() {
            let line_bytes = mem::take(&mut self.line_buf);
            self.process_line(&line_bytes, out)?;
        }
        if let Some(event) = self.take_event() {
            out.push(event);
        }
        Ok(())
    }

    fn append_line_bytes(&mut self, segment: &[u8]) -> Result<(), HttpError> {
        if self.max_event_bytes > 0
            && self
                .buffered_event_bytes
                .saturating_add(self.line_buf.len())
                .saturating_add(segment.len())
                > self.max_event_bytes
        {
            return Err(HttpError::BodyTooLarge);
        }
        self.line_buf.extend_from_slice(segment);
        Ok(())
    }

    fn process_line(&mut self, raw: &[u8], out: &mut Vec<SseEvent>) -> Result<(), HttpError> {
        let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
        if stripped.is_empty() {
            if let Some(event) = self.take_event() {
                out.push(event);
            }
            return Ok(());
        }
        let line = str::from_utf8(stripped)
            .ok()
            .ok_or(HttpError::MalformedResponse("SSE frame is not valid UTF-8"))?;
        if !line.starts_with(':') {
            let (field, value) = line.split_once(':').map_or((line, ""), |(name, rest)| {
                (name, rest.strip_prefix(' ').unwrap_or(rest))
            });
            self.buffered_event_bytes = self.buffered_event_bytes.saturating_add(line.len());
            if self.max_event_bytes > 0 && self.buffered_event_bytes > self.max_event_bytes {
                return Err(HttpError::BodyTooLarge);
            }
            match field {
                "data" => self.data_lines.push(value.to_owned()),
                "event" => self.event = Some(value.to_owned()),
                "id" if !value.contains('\0') => self.id = Some(value.to_owned()),
                _ => {}
            }
        }
        Ok(())
    }

    fn take_event(&mut self) -> Option<SseEvent> {
        self.buffered_event_bytes = 0;
        let event = self.event.take();
        let id = self.id.take();
        if self.data_lines.is_empty() {
            return None;
        }
        let data = mem::take(&mut self.data_lines).join("\n");
        Some(SseEvent { event, id, data })
    }
}

/// Writes one [`SseEvent`] frame to `writer` and flushes immediately.
///
/// # Errors
///
/// Returns [`HttpError`] on validation or write failure.
pub fn write_sse_event<W: Write>(mut writer: W, event: &SseEvent) -> Result<(), HttpError> {
    let encoded = event.encode()?;
    write_all_retry(&mut writer, &encoded)?;
    flush_retry(&mut writer)?;
    Ok(())
}

/// Streams SSE events from an already-buffered remainder plus `reader`,
/// invoking `on_event` as each event completes.
///
/// # Errors
///
/// Returns [`HttpError`] on malformed SSE data, oversized event, or I/O error.
pub fn read_sse_stream<R, F>(
    initial: &[u8],
    mut reader: R,
    max_event_bytes: usize,
    mut on_event: F,
) -> Result<(), HttpError>
where
    R: io::Read,
    F: FnMut(SseEvent) -> Result<(), HttpError>,
{
    let mut parser = SseParser::new(max_event_bytes);
    let mut events = Vec::new();
    if !initial.is_empty() {
        parser.push(initial, &mut events)?;
        for event in mem::take(&mut events) {
            on_event(event)?;
        }
    }
    let mut scratch = [0_u8; 8192];
    loop {
        let count = read_some_retry(&mut reader, &mut scratch)?;
        if count == 0 {
            parser.finish(&mut events)?;
            for event in events {
                on_event(event)?;
            }
            return Ok(());
        }
        if let Some(chunk) = scratch.get(..count) {
            parser.push(chunk, &mut events)?;
        }
        for event in mem::take(&mut events) {
            on_event(event)?;
        }
    }
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> Result<(), HttpError> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => return Err(HttpError::Closed),
            Ok(written) => buf = buf.get(written..).unwrap_or_default(),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
    Ok(())
}

fn flush_retry<W: Write>(writer: &mut W) -> Result<(), HttpError> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
}
