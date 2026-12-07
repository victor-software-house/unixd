//! HTTP/1.1 start-line and header encoding and parsing helpers.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::str;

use super::{HttpError, HttpResponse, HttpResponseHead, MessageRole, malformed};

pub(super) fn encode_request(
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Vec<u8>, HttpError> {
    if !is_valid_token(method) || contains_crlf(target) || target.is_empty() {
        return Err(HttpError::MalformedRequest(
            "invalid request method or target",
        ));
    }
    let mut head = String::with_capacity(128 + headers.len() * 32);
    let _ = write!(&mut head, "{method} {target} HTTP/1.1\r\n");
    let mut has_connection = false;
    let mut has_content_length = false;
    for (name, value) in headers {
        validate_header_pair(name, value, MessageRole::Request)?;
        if name.eq_ignore_ascii_case("connection") {
            has_connection = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        let _ = write!(&mut head, "{name}: {value}\r\n");
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    if !has_content_length && !body.is_empty() {
        let _ = write!(&mut head, "Content-Length: {}\r\n", body.len());
    }
    head.push_str("\r\n");
    let mut wire = head.into_bytes();
    wire.extend_from_slice(body);
    Ok(wire)
}

pub(super) fn encode_response(response: &HttpResponse) -> Result<Vec<u8>, HttpError> {
    let mut head = String::with_capacity(128 + response.headers.len() * 32);
    let _ = write!(
        &mut head,
        "HTTP/1.1 {} {}\r\n",
        response.status, response.reason
    );
    let mut has_connection = false;
    let mut has_content_length = false;
    for (name, value) in &response.headers {
        validate_header_pair(name, value, MessageRole::Response)?;
        if name.eq_ignore_ascii_case("connection") {
            has_connection = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        let _ = write!(&mut head, "{name}: {value}\r\n");
    }
    if !has_content_length {
        let _ = write!(&mut head, "Content-Length: {}\r\n", response.body.len());
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    let mut wire = head.into_bytes();
    wire.extend_from_slice(&response.body);
    Ok(wire)
}

pub(super) fn encode_sse_headers(extra_headers: &[(String, String)]) -> Result<Vec<u8>, HttpError> {
    let mut head = String::with_capacity(160);
    head.push_str("HTTP/1.1 200 OK\r\n");
    head.push_str("Content-Type: text/event-stream\r\n");
    head.push_str("Cache-Control: no-cache\r\n");
    head.push_str("Connection: close\r\n");
    for (name, value) in extra_headers {
        validate_header_pair(name, value, MessageRole::Response)?;
        if name.eq_ignore_ascii_case("content-type")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("cache-control")
        {
            continue;
        }
        let _ = write!(&mut head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    Ok(head.into_bytes())
}

pub(super) fn write_all_plain<W: Write>(writer: &mut W, mut buf: &[u8]) -> Result<(), HttpError> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => return Err(HttpError::Closed),
            Ok(written) => buf = &buf[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
    Ok(())
}

pub(super) struct ParsedRequestHead {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: Vec<(String, String)>,
}

pub(super) fn parse_request_head(
    head: &[u8],
    max_header_count: usize,
) -> Result<ParsedRequestHead, HttpError> {
    let Ok(text) = str::from_utf8(head) else {
        return Err(HttpError::MalformedRequest(
            "header block is not valid UTF-8",
        ));
    };
    let mut lines = text.split("\r\n");
    let start_line = lines
        .next()
        .ok_or(HttpError::MalformedRequest("missing request line"))?;
    let mut parts = start_line.split(' ');
    let method = parts
        .next()
        .filter(|part| is_valid_token(part))
        .ok_or(HttpError::MalformedRequest("invalid request method"))?;
    let target = parts
        .next()
        .filter(|part| !part.is_empty() && !contains_crlf(part))
        .ok_or(HttpError::MalformedRequest("invalid request target"))?;
    let version = parts
        .next()
        .ok_or(HttpError::MalformedRequest("missing HTTP version"))?;
    if parts.next().is_some() || (version != "HTTP/1.1" && version != "HTTP/1.0") {
        return Err(HttpError::MalformedRequest("unsupported HTTP version"));
    }
    let headers = parse_headers(lines, max_header_count, MessageRole::Request)?;
    Ok(ParsedRequestHead {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
    })
}

pub(super) fn parse_response_head(
    head: &[u8],
    max_header_count: usize,
) -> Result<HttpResponseHead, HttpError> {
    let Ok(text) = str::from_utf8(head) else {
        return Err(HttpError::MalformedResponse(
            "header block is not valid UTF-8",
        ));
    };
    let mut lines = text.split("\r\n");
    let start_line = lines
        .next()
        .ok_or(HttpError::MalformedResponse("missing status line"))?;
    let (version, rest) = start_line
        .split_once(' ')
        .ok_or(HttpError::MalformedResponse("malformed status line"))?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::MalformedResponse("unsupported HTTP version"));
    }
    let (code_str, reason) = rest.split_once(' ').unwrap_or((rest, ""));
    let Ok(status) = code_str.parse::<u16>() else {
        return Err(HttpError::MalformedResponse("invalid HTTP status code"));
    };
    let headers = parse_headers(lines, max_header_count, MessageRole::Response)?;
    Ok(HttpResponseHead {
        status,
        reason: reason.to_owned(),
        headers,
    })
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
    max_header_count: usize,
    role: MessageRole,
) -> Result<Vec<(String, String)>, HttpError> {
    let mut headers = Vec::new();
    for line in lines {
        if max_header_count > 0 && headers.len() >= max_header_count {
            return Err(HttpError::TooManyHeaders);
        }
        let Some((name, raw_value)) = line.split_once(':') else {
            return Err(malformed(role, "header line missing colon"));
        };
        if !is_valid_token(name) {
            return Err(malformed(role, "invalid header field name"));
        }
        let value = raw_value.trim_matches(|ch| ch == ' ' || ch == '\t');
        if value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
        {
            return Err(malformed(role, "header value contains control byte"));
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(headers)
}

fn validate_header_pair(name: &str, value: &str, role: MessageRole) -> Result<(), HttpError> {
    if !is_valid_token(name) {
        return Err(malformed(role, "invalid outgoing header name"));
    }
    if contains_crlf(value) || value.contains('\0') {
        return Err(malformed(role, "invalid outgoing header value"));
    }
    Ok(())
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

fn contains_crlf(value: &str) -> bool {
    value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}
