//! Bounded HTTP/1.1 body framing, `Content-Length`, `Transfer-Encoding:
//! chunked`, and incremental header-delimiter scanning.

use std::str;

use memchr::memchr;

use super::{HttpError, MessageRole, malformed};

const HEADER_DELIMITER: &[u8] = b"\r\n\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
    UntilEof,
}

pub(crate) fn determine_request_framing(
    headers: &[(String, String)],
) -> Result<BodyFraming, HttpError> {
    let te = parse_transfer_encoding(headers)?;
    let cl = parse_content_length(headers, MessageRole::Request)?;
    match (te, cl) {
        (true, Some(_)) => Err(HttpError::MalformedRequest(
            "conflicting Transfer-Encoding and Content-Length headers",
        )),
        (true, None) => Ok(BodyFraming::Chunked),
        (false, Some(0) | None) => Ok(BodyFraming::Empty),
        (false, Some(len)) => Ok(BodyFraming::ContentLength(len)),
    }
}

pub(crate) fn determine_response_framing(
    status: u16,
    headers: &[(String, String)],
) -> Result<BodyFraming, HttpError> {
    if (100..200).contains(&status) || status == 204 || status == 304 {
        return Ok(BodyFraming::Empty);
    }
    let te = parse_transfer_encoding(headers)?;
    let cl = parse_content_length(headers, MessageRole::Response)?;
    match (te, cl) {
        (true, Some(_)) => Err(HttpError::MalformedResponse(
            "conflicting Transfer-Encoding and Content-Length headers",
        )),
        (true, None) => Ok(BodyFraming::Chunked),
        (false, Some(0)) => Ok(BodyFraming::Empty),
        (false, Some(len)) => Ok(BodyFraming::ContentLength(len)),
        (false, None) => Ok(BodyFraming::UntilEof),
    }
}

fn parse_transfer_encoding(headers: &[(String, String)]) -> Result<bool, HttpError> {
    let mut chunked = false;
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if value.trim().eq_ignore_ascii_case("chunked") {
            chunked = true;
        } else {
            return Err(HttpError::UnsupportedTransferEncoding);
        }
    }
    Ok(chunked)
}

fn parse_content_length(
    headers: &[(String, String)],
    role: MessageRole,
) -> Result<Option<usize>, HttpError> {
    let mut parsed: Option<usize> = None;
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(malformed(role, "invalid Content-Length value"));
        }
        let Ok(length) = value.parse::<usize>() else {
            return Err(malformed(role, "Content-Length overflows usize"));
        };
        if let Some(previous) = parsed {
            if previous != length {
                return Err(malformed(role, "duplicate conflicting Content-Length"));
            }
        } else {
            parsed = Some(length);
        }
    }
    Ok(parsed)
}

pub(crate) fn read_head_with<F>(
    max_header_bytes: usize,
    mut read_chunk: F,
) -> Result<(Vec<u8>, Vec<u8>), HttpError>
where
    F: FnMut(&mut [u8]) -> Result<usize, HttpError>,
{
    let mut buf = Vec::with_capacity(1024);
    let mut scratch = [0_u8; 4096];
    let mut scan_from = 0_usize;
    loop {
        if max_header_bytes > 0 && buf.len() >= max_header_bytes {
            return Err(HttpError::HeaderTooLarge);
        }
        let count = read_chunk(&mut scratch)?;
        let chunk = (count > 0)
            .then(|| scratch.get(..count))
            .flatten()
            .ok_or(HttpError::Closed)?;
        buf.extend_from_slice(chunk);
        match find_header_end(&buf, scan_from) {
            Some(end)
                if max_header_bytes > 0 && end + HEADER_DELIMITER.len() > max_header_bytes =>
            {
                return Err(HttpError::HeaderTooLarge);
            }
            Some(end) => {
                let leftover = buf.split_off(end + HEADER_DELIMITER.len());
                buf.truncate(end);
                return Ok((buf, leftover));
            }
            None if max_header_bytes > 0 && buf.len() > max_header_bytes => {
                return Err(HttpError::HeaderTooLarge);
            }
            None => {
                scan_from = buf.len().saturating_sub(HEADER_DELIMITER.len() - 1);
            }
        }
    }
}

pub(crate) fn read_body_with<F>(
    leftover: Vec<u8>,
    framing: BodyFraming,
    max_body_bytes: usize,
    mut read_chunk: F,
) -> Result<Vec<u8>, HttpError>
where
    F: FnMut(&mut [u8]) -> Result<usize, HttpError>,
{
    match framing {
        BodyFraming::Empty => Ok(Vec::new()),
        BodyFraming::ContentLength(len) => {
            if max_body_bytes > 0 && len > max_body_bytes {
                return Err(HttpError::BodyTooLarge);
            }
            let mut body = leftover;
            if body.len() > len {
                body.truncate(len);
                return Ok(body);
            }
            body.reserve(len - body.len());
            let mut scratch = [0_u8; 8192];
            while body.len() < len {
                let want = (len - body.len()).min(scratch.len());
                let Some(dst) = scratch.get_mut(..want) else {
                    break;
                };
                let count = read_chunk(dst)?;
                if count == 0 {
                    return Err(HttpError::Closed);
                }
                if let Some(chunk) = scratch.get(..count) {
                    body.extend_from_slice(chunk);
                }
            }
            Ok(body)
        }
        BodyFraming::Chunked => decode_chunked(leftover, max_body_bytes, |buf| {
            let mut scratch = [0_u8; 4096];
            let count = read_chunk(&mut scratch)?;
            if count == 0 {
                return Err(HttpError::Closed);
            }
            if let Some(chunk) = scratch.get(..count) {
                buf.extend_from_slice(chunk);
            }
            Ok(())
        }),
        BodyFraming::UntilEof => {
            let mut body = leftover;
            if max_body_bytes > 0 && body.len() > max_body_bytes {
                return Err(HttpError::BodyTooLarge);
            }
            let mut scratch = [0_u8; 8192];
            loop {
                let count = read_chunk(&mut scratch)?;
                if count == 0 {
                    return Ok(body);
                }
                if max_body_bytes > 0 && body.len().saturating_add(count) > max_body_bytes {
                    return Err(HttpError::BodyTooLarge);
                }
                if let Some(chunk) = scratch.get(..count) {
                    body.extend_from_slice(chunk);
                }
            }
        }
    }
}

fn parse_chunk_len(line_bytes: &[u8]) -> Result<usize, HttpError> {
    let size_line = str::from_utf8(line_bytes)
        .ok()
        .ok_or(HttpError::MalformedRequest("chunk size is not valid UTF-8"))?;
    let hex = size_line.split(';').next().unwrap_or("").trim();
    usize::from_str_radix(hex, 16)
        .ok()
        .ok_or(HttpError::MalformedRequest("invalid hex chunk size"))
}

fn decode_chunked<F>(
    mut raw: Vec<u8>,
    max_body_bytes: usize,
    mut fill: F,
) -> Result<Vec<u8>, HttpError>
where
    F: FnMut(&mut Vec<u8>) -> Result<(), HttpError>,
{
    let mut out = Vec::new();
    let mut cursor = 0_usize;
    loop {
        let line_end = loop {
            if let Some(pos) = raw.get(cursor..).and_then(find_crlf) {
                break cursor + pos;
            }
            if raw.len() - cursor > 1024 {
                return Err(HttpError::MalformedRequest("chunk size line too long"));
            }
            fill(&mut raw)?;
        };
        let size_bytes = raw
            .get(cursor..line_end)
            .ok_or(HttpError::MalformedRequest("chunk size out of bounds"))?;
        let chunk_len = parse_chunk_len(size_bytes)?;
        cursor = line_end + 2;
        if chunk_len == 0 {
            break;
        }
        if max_body_bytes > 0 && out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(HttpError::BodyTooLarge);
        }
        while raw.len() < cursor.saturating_add(chunk_len).saturating_add(2) {
            fill(&mut raw)?;
        }
        let chunk_data = raw
            .get(cursor..cursor + chunk_len)
            .ok_or(HttpError::MalformedRequest("truncated chunk body"))?;
        out.extend_from_slice(chunk_data);
        cursor += chunk_len;
        (raw.get(cursor..cursor + 2) == Some(b"\r\n".as_slice()))
            .then_some(())
            .ok_or(HttpError::MalformedRequest("missing CRLF after chunk body"))?;
        cursor += 2;
        if cursor > 4096 {
            raw.drain(..cursor);
            cursor = 0;
        }
    }
    Ok(out)
}

fn find_header_end(buf: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    while index + HEADER_DELIMITER.len() <= buf.len() {
        let offset = memchr(b'\r', buf.get(index..)?)?;
        let candidate = index + offset;
        if candidate + HEADER_DELIMITER.len() > buf.len() {
            return None;
        }
        if buf.get(candidate..candidate + HEADER_DELIMITER.len()) == Some(HEADER_DELIMITER) {
            return Some(candidate);
        }
        index = candidate + 1;
    }
    None
}

fn find_crlf(slice: &[u8]) -> Option<usize> {
    let mut idx = 0_usize;
    while idx + 2 <= slice.len() {
        let pos = memchr(b'\r', slice.get(idx..)?)?;
        let cand = idx + pos;
        if slice.get(cand + 1) == Some(&b'\n') {
            return Some(cand);
        }
        idx = cand + 1;
    }
    None
}
