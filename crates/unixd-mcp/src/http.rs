//! Strict, bounded HTTP/1.1 framing and Server-Sent Events (SSE) for local
//! Streamable HTTP MCP over Unix sockets and loopback TCP.

mod body;
pub(crate) mod io_util;
pub mod sse;
mod wire;

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};
use std::{error, fmt};

use body::{determine_request_framing, determine_response_framing, read_body_with, read_head_with};
use io_util::{
    DeadlineStream, flush_retry, non_zero_timeout, read_some_retry, refresh_read_deadline,
    write_all_with_deadline,
};
use serde_json::Value;
pub use sse::{SseEvent, SseParser, read_sse_stream, write_sse_event};
use wire::{
    encode_request, encode_response, encode_sse_headers, parse_request_head, parse_response_head,
    write_all_plain,
};

use crate::limits::HttpLimits;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageRole {
    Request,
    Response,
}

/// Why parsing, reading, or writing an HTTP/1.1 or SSE message failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum HttpError {
    /// Peer closed the connection cleanly before sending a complete message.
    Closed,
    /// HTTP start line and headers exceeded [`HttpLimits::max_header_bytes`].
    HeaderTooLarge,
    /// Header line count exceeded [`HttpLimits::max_header_count`].
    TooManyHeaders,
    /// Body or SSE event exceeded [`HttpLimits::max_body_bytes`].
    BodyTooLarge,
    /// Request start line, header, or body framing was invalid or ambiguous.
    MalformedRequest(&'static str),
    /// Response status line, header, or body framing was invalid or ambiguous.
    MalformedResponse(&'static str),
    /// Unsupported `Transfer-Encoding` value.
    UnsupportedTransferEncoding,
    /// A phase deadline (`header_timeout`, `body_timeout`, `write_timeout`)
    /// elapsed.
    Timeout,
    /// Underlying OS I/O error.
    Io(io::Error),
}

impl HttpError {
    pub(crate) fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::Timeout,
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe => Self::Closed,
            _ => Self::Io(error),
        }
    }

    /// Maps a client-side HTTP request parsing error to the appropriate HTTP
    /// status code, or `None` when the connection closed or suffered I/O error.
    #[must_use]
    pub const fn status_code(&self) -> Option<u16> {
        match self {
            Self::HeaderTooLarge | Self::TooManyHeaders => Some(431),
            Self::BodyTooLarge => Some(413),
            Self::MalformedRequest(_)
            | Self::MalformedResponse(_)
            | Self::UnsupportedTransferEncoding => Some(400),
            Self::Timeout => Some(408),
            Self::Closed | Self::Io(_) => None,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("connection closed before message completed"),
            Self::HeaderTooLarge => f.write_str("HTTP headers exceed configured byte limit"),
            Self::TooManyHeaders => f.write_str("HTTP header count exceeds configured limit"),
            Self::BodyTooLarge => f.write_str("HTTP body exceeds configured byte limit"),
            Self::MalformedRequest(detail) => write!(f, "malformed HTTP request: {detail}"),
            Self::MalformedResponse(detail) => write!(f, "malformed HTTP response: {detail}"),
            Self::UnsupportedTransferEncoding => f.write_str("unsupported HTTP transfer-encoding"),
            Self::Timeout => f.write_str("HTTP phase deadline elapsed"),
            Self::Io(error) => write!(f, "HTTP I/O failed: {error}"),
        }
    }
}

impl error::Error for HttpError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Closed
            | Self::HeaderTooLarge
            | Self::TooManyHeaders
            | Self::BodyTooLarge
            | Self::MalformedRequest(_)
            | Self::MalformedResponse(_)
            | Self::UnsupportedTransferEncoding
            | Self::Timeout => None,
        }
    }
}

/// Decoded HTTP/1.1 request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// Request method (`POST`, `GET`, `DELETE`, ...).
    pub method: String,
    /// Raw request target (for example `/mcp/kiban`).
    pub target: String,
    /// Parsed header `(name, value)` pairs in wire order.
    pub headers: Vec<(String, String)>,
    /// Fully read request body bytes.
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Returns the first header matching `name` ASCII case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Returns an iterator over every header value matching `name` ASCII
    /// case-insensitively.
    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// HTTP/1.1 response head (status line and headers) read prior to streaming or
/// buffering the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponseHead {
    /// Numeric HTTP status code (`200`, `202`, `401`, ...).
    pub status: u16,
    /// Status reason phrase.
    pub reason: String,
    /// Parsed header `(name, value)` pairs in wire order.
    pub headers: Vec<(String, String)>,
}

impl HttpResponseHead {
    /// Returns the first header matching `name` ASCII case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Whether the response declares `Content-Type: text/event-stream`.
    #[must_use]
    pub fn is_event_stream(&self) -> bool {
        self.header("content-type").is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
        })
    }
}

/// Complete buffered HTTP/1.1 response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// Numeric HTTP status code.
    pub status: u16,
    /// Static reason phrase.
    pub reason: &'static str,
    /// Header `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Complete response body bytes.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Constructs a JSON response with `Content-Type: application/json`.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if serializing `value` fails.
    pub fn json(status: u16, value: &Value) -> Result<Self, serde_json::Error> {
        let body = serde_json::to_vec(value)?;
        Ok(Self {
            status,
            reason: status_reason(status),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
        })
    }

    /// Constructs a plain-text status response (used for HTTP error replies).
    #[must_use]
    pub fn text(status: u16, message: &str) -> Self {
        Self {
            status,
            reason: status_reason(status),
            headers: vec![(
                "Content-Type".to_owned(),
                "text/plain; charset=utf-8".to_owned(),
            )],
            body: message.as_bytes().to_vec(),
        }
    }

    /// Constructs an empty response (`202 Accepted`, `204 No Content`, ...).
    #[must_use]
    pub const fn empty(status: u16) -> Self {
        Self {
            status,
            reason: status_reason(status),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Appends a header `(name, value)` pair.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Returns the first header matching `name` ASCII case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Maps common HTTP status codes used by Streamable HTTP MCP to standard reason
/// phrases.
#[must_use]
pub const fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

/// Reads one bounded HTTP/1.1 request from any [`Read`] stream.
///
/// # Errors
///
/// Returns [`HttpError`] if the connection closes early, headers or body exceed
/// `limits`, or framing is malformed or ambiguous.
pub fn read_http_request<R: Read>(
    mut reader: R,
    limits: &HttpLimits,
) -> Result<HttpRequest, HttpError> {
    let (head_bytes, leftover) = read_head_with(limits.max_header_bytes, |buf| {
        read_some_retry(&mut reader, buf)
    })?;
    let (method, target, headers) = parse_request_head(&head_bytes, limits.max_header_count)?;
    let framing = determine_request_framing(&headers)?;
    let body = read_body_with(leftover, framing, limits.max_body_bytes, |buf| {
        read_some_retry(&mut reader, buf)
    })?;
    Ok(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

/// Reads one bounded HTTP/1.1 request from a socket while enforcing separate
/// [`HttpLimits::header_timeout`] and [`HttpLimits::body_timeout`] phase
/// deadlines.
pub(crate) fn read_http_request_timed<S: DeadlineStream>(
    stream: &mut S,
    limits: &HttpLimits,
) -> Result<HttpRequest, HttpError> {
    let header_deadline = non_zero_timeout(limits.header_timeout).map(|span| Instant::now() + span);
    let (head_bytes, leftover) = read_head_with(limits.max_header_bytes, |buf| {
        refresh_read_deadline(stream, header_deadline)?;
        read_some_retry(stream, buf)
    })?;
    let (method, target, headers) = parse_request_head(&head_bytes, limits.max_header_count)?;
    let framing = determine_request_framing(&headers)?;
    let body_deadline = non_zero_timeout(limits.body_timeout).map(|span| Instant::now() + span);
    let body = read_body_with(leftover, framing, limits.max_body_bytes, |buf| {
        refresh_read_deadline(stream, body_deadline)?;
        read_some_retry(stream, buf)
    })?;
    Ok(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

/// Reads the HTTP/1.1 response status line and headers, returning the parsed
/// [`HttpResponseHead`] plus any body bytes already received in the same read.
///
/// # Errors
///
/// Returns [`HttpError`] on closed connection, oversized headers, or malformed
/// status/header syntax.
pub fn read_http_response_head<R: Read>(
    mut reader: R,
    limits: &HttpLimits,
) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    let (head_bytes, leftover) = read_head_with(limits.max_header_bytes, |buf| {
        read_some_retry(&mut reader, buf)
    })?;
    let head = parse_response_head(&head_bytes, limits.max_header_count)?;
    Ok((head, leftover))
}

/// Reads the HTTP/1.1 response status line and headers from a socket under
/// [`HttpLimits::header_timeout`].
pub(crate) fn read_http_response_head_timed<S: DeadlineStream>(
    stream: &mut S,
    limits: &HttpLimits,
) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    let header_deadline = non_zero_timeout(limits.header_timeout).map(|span| Instant::now() + span);
    let (head_bytes, leftover) = read_head_with(limits.max_header_bytes, |buf| {
        refresh_read_deadline(stream, header_deadline)?;
        read_some_retry(stream, buf)
    })?;
    let head = parse_response_head(&head_bytes, limits.max_header_count)?;
    Ok((head, leftover))
}

/// Reads the body of an already-parsed HTTP/1.1 response from a socket under
/// [`HttpLimits::body_timeout`].
pub(crate) fn read_http_response_body_timed<S: DeadlineStream>(
    stream: &mut S,
    head: &HttpResponseHead,
    leftover: Vec<u8>,
    limits: &HttpLimits,
) -> Result<Vec<u8>, HttpError> {
    let framing = determine_response_framing(head.status, &head.headers)?;
    let body_deadline = non_zero_timeout(limits.body_timeout).map(|span| Instant::now() + span);
    read_body_with(leftover, framing, limits.max_body_bytes, |buf| {
        refresh_read_deadline(stream, body_deadline)?;
        read_some_retry(stream, buf)
    })
}

/// Reads one complete buffered HTTP/1.1 response from `reader`.
///
/// # Errors
///
/// Returns [`HttpError`] on malformed response, oversized headers or body, or
/// I/O error.
pub fn read_http_response<R: Read>(
    mut reader: R,
    limits: &HttpLimits,
) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    let (head, leftover) = read_http_response_head(&mut reader, limits)?;
    let framing = determine_response_framing(head.status, &head.headers)?;
    let body = read_body_with(leftover, framing, limits.max_body_bytes, |buf| {
        read_some_retry(&mut reader, buf)
    })?;
    Ok((head, body))
}

/// Encodes and writes an HTTP/1.1 request in a single buffered write.
///
/// # Errors
///
/// Returns [`HttpError`] on invalid header characters or write failure.
pub fn write_http_request<W: Write>(
    mut writer: W,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<(), HttpError> {
    let wire = encode_request(method, target, headers, body)?;
    write_all_plain(&mut writer, &wire)?;
    flush_retry(&mut writer)
}

/// Encodes and writes an HTTP/1.1 request to a socket with per-write deadline
/// refresh.
pub(crate) fn write_http_request_timed<S: DeadlineStream>(
    stream: &mut S,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    write_timeout: Duration,
) -> Result<(), HttpError> {
    let wire = encode_request(method, target, headers, body)?;
    write_all_with_deadline(stream, &wire, write_timeout)?;
    flush_retry(stream)
}

/// Encodes and writes a complete HTTP/1.1 response with `Connection: close`
/// and exact `Content-Length`.
///
/// # Errors
///
/// Returns [`HttpError`] on header validation or write failure.
pub fn write_http_response<W: Write>(
    mut writer: W,
    response: &HttpResponse,
) -> Result<(), HttpError> {
    let wire = encode_response(response)?;
    write_all_plain(&mut writer, &wire)?;
    flush_retry(&mut writer)
}

/// Encodes and writes a complete HTTP/1.1 response to a socket with per-write
/// deadline refresh.
pub(crate) fn write_http_response_timed<S: DeadlineStream>(
    stream: &mut S,
    response: &HttpResponse,
    write_timeout: Duration,
) -> Result<(), HttpError> {
    let wire = encode_response(response)?;
    write_all_with_deadline(stream, &wire, write_timeout)?;
    flush_retry(stream)
}

/// Writes an HTTP/1.1 `200 OK` SSE response header block (`Content-Type:
/// text/event-stream`, `Cache-Control: no-cache`, `Connection: close`).
///
/// # Errors
///
/// Returns [`HttpError`] on header validation or write failure.
pub fn write_sse_response_headers<W: Write>(
    mut writer: W,
    extra_headers: &[(String, String)],
) -> Result<(), HttpError> {
    let wire = encode_sse_headers(extra_headers)?;
    write_all_plain(&mut writer, &wire)?;
    flush_retry(&mut writer)
}

pub(crate) fn write_sse_response_headers_timed<S: DeadlineStream>(
    stream: &mut S,
    extra_headers: &[(String, String)],
    write_timeout: Duration,
) -> Result<(), HttpError> {
    let wire = encode_sse_headers(extra_headers)?;
    write_all_with_deadline(stream, &wire, write_timeout)?;
    flush_retry(stream)
}

pub(crate) const fn malformed(role: MessageRole, detail: &'static str) -> HttpError {
    match role {
        MessageRole::Request => HttpError::MalformedRequest(detail),
        MessageRole::Response => HttpError::MalformedResponse(detail),
    }
}
