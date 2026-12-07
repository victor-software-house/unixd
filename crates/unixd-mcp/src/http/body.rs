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
    if te && cl.is_some() {
        return Err(HttpError::MalformedRequest(
            "conflicting Transfer-Encoding and Content-Length headers",
        ));
    }
    if te {
        return Ok(BodyFraming::Chunked);
    }
    Ok(match cl {
        Some(0) | None => BodyFraming::Empty,
        Some(len) => BodyFraming::ContentLength(len),
    })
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
    if te && cl.is_some() {
        return Err(HttpError::MalformedResponse(
            "conflicting Transfer-Encoding and Content-Length headers",
        ));
    }
    if te {
        return Ok(BodyFraming::Chunked);
    }
    Ok(match cl {
        Some(0) => BodyFraming::Empty,
        Some(len) => BodyFraming::ContentLength(len),
        None => BodyFraming::UntilEof,
    })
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
        if let Some(end) = find_header_end(&buf, scan_from) {
            let leftover = buf.split_off(end + HEADER_DELIMITER.len());
            buf.truncate(end);
            return Ok((buf, leftover));
        }
        scan_from = buf.len().saturating_sub(HEADER_DELIMITER.len() - 1);
        if max_header_bytes > 0 && buf.len() >= max_header_bytes {
            return Err(HttpError::HeaderTooLarge);
        }
        let count = read_chunk(&mut scratch)?;
        if count == 0 {
            return Err(HttpError::Closed);
        }
        buf.extend_from_slice(&scratch[..count]);
        if max_header_bytes > 0 {
            if let Some(end) = find_header_end(&buf, scan_from) {
                if end + HEADER_DELIMITER.len() > max_header_bytes {
                    return Err(HttpError::HeaderTooLarge);
                }
                let leftover = buf.split_off(end + HEADER_DELIMITER.len());
                buf.truncate(end);
                return Ok((buf, leftover));
            }
            if buf.len() > max_header_bytes {
                return Err(HttpError::HeaderTooLarge);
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
                let count = read_chunk(&mut scratch[..want])?;
                if count == 0 {
                    return Err(HttpError::Closed);
                }
                body.extend_from_slice(&scratch[..count]);
            }
            Ok(body)
        }
        BodyFraming::Chunked => decode_chunked(leftover, max_body_bytes, |buf| {
            let mut scratch = [0_u8; 4096];
            let count = read_chunk(&mut scratch)?;
            if count == 0 {
                return Err(HttpError::Closed);
            }
            buf.extend_from_slice(&scratch[..count]);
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
                body.extend_from_slice(&scratch[..count]);
            }
        }
    }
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
            if let Some(pos) = find_crlf(&raw[cursor..]) {
                break cursor + pos;
            }
            if raw.len() - cursor > 1024 {
                return Err(HttpError::MalformedRequest("chunk size line too long"));
            }
            fill(&mut raw)?;
        };
        let Ok(size_line) = str::from_utf8(&raw[cursor..line_end]) else {
            return Err(HttpError::MalformedRequest("chunk size is not valid UTF-8"));
        };
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
            return Err(HttpError::MalformedRequest("invalid hex chunk size"));
        };
        cursor = line_end + 2;
        if chunk_len == 0 {
            return Ok(out);
        }
        if max_body_bytes > 0 && out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(HttpError::BodyTooLarge);
        }
        while raw.len() < cursor.saturating_add(chunk_len).saturating_add(2) {
            fill(&mut raw)?;
        }
        out.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        cursor += chunk_len;
        if &raw[cursor..cursor + 2] != b"\r\n" {
            return Err(HttpError::MalformedRequest("missing CRLF after chunk body"));
        }
        cursor += 2;
        if cursor > 4096 {
            raw.drain(..cursor);
            cursor = 0;
        }
    }
}

fn find_header_end(buf: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    while index + HEADER_DELIMITER.len() <= buf.len() {
        let offset = memchr(b'\r', &buf[index..])?;
        let candidate = index + offset;
        if candidate + HEADER_DELIMITER.len() > buf.len() {
            return None;
        }
        if &buf[candidate..candidate + HEADER_DELIMITER.len()] == HEADER_DELIMITER {
            return Some(candidate);
        }
        index = candidate + 1;
    }
    None
}

fn find_crlf(slice: &[u8]) -> Option<usize> {
    let mut idx = 0_usize;
    while idx + 2 <= slice.len() {
        let pos = memchr(b'\r', &slice[idx..])?;
        let cand = idx + pos;
        if cand + 1 < slice.len() && slice[cand + 1] == b'\n' {
            return Some(cand);
        }
        idx = cand + 1;
    }
    None
}
