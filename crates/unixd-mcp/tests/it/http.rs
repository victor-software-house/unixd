//! Unit and framing integration tests for HTTP/1.1 caps, chunked decoding,
//! smuggling rejection, and incremental SSE parsing.

use std::io::Cursor;

use unixd_mcp::{
    HttpError, HttpLimits, SseEvent, SseParser, read_http_request, read_http_response,
};

#[test]
fn http_request_parses_content_length_and_case_insensitive_headers() {
    let raw = b"POST /mcp/kiban HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"jsonrpc\":\"2.0\"}";
    let req = read_http_request(Cursor::new(raw), &HttpLimits::default())
        .expect("parse valid POST request");
    assert_eq!(req.method, "POST", "parsed HTTP method");
    assert_eq!(req.target, "/mcp/kiban", "parsed request target");
    assert_eq!(
        req.header("content-type"),
        Some("application/json"),
        "case-insensitive header lookup"
    );
    assert_eq!(req.body, br#"{"jsonrpc":"2.0"}"#, "exact body bytes");
}

#[test]
fn http_request_decodes_chunked_transfer_encoding() {
    let raw = b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    let req =
        read_http_request(Cursor::new(raw), &HttpLimits::default()).expect("decode chunked body");
    assert_eq!(req.body, b"hello world", "decoded chunked payload");
}

#[test]
fn http_request_rejects_conflicting_te_and_content_length() {
    let raw = b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    let err = read_http_request(Cursor::new(raw), &HttpLimits::default())
        .expect_err("must reject TE+CL smuggling attempt");
    assert!(
        matches!(err, HttpError::MalformedRequest(_)),
        "expected MalformedRequest, got {err:?}"
    );
}

#[test]
fn http_request_rejects_duplicate_conflicting_content_length() {
    let raw = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello";
    let err = read_http_request(Cursor::new(raw), &HttpLimits::default())
        .expect_err("must reject conflicting Content-Length values");
    assert!(
        matches!(err, HttpError::MalformedRequest(_)),
        "expected MalformedRequest, got {err:?}"
    );
}

#[test]
fn http_request_enforces_header_byte_header_count_and_body_caps() {
    let small_head = HttpLimits::default().with_max_header_bytes(32);
    let raw_head = b"GET /mcp/tool HTTP/1.1\r\nHost: 127.0.0.1:9999\r\nX-Extra: 1234567890\r\n\r\n";
    assert!(
        matches!(
            read_http_request(Cursor::new(raw_head), &small_head),
            Err(HttpError::HeaderTooLarge)
        ),
        "oversized header block must fail with HeaderTooLarge"
    );

    let small_count = HttpLimits::default().with_max_header_count(1);
    assert!(
        matches!(
            read_http_request(Cursor::new(raw_head), &small_count),
            Err(HttpError::TooManyHeaders)
        ),
        "excess header lines must fail with TooManyHeaders"
    );

    let small_body = HttpLimits::default().with_max_body_bytes(4);
    let raw_body = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello";
    assert!(
        matches!(
            read_http_request(Cursor::new(raw_body), &small_body),
            Err(HttpError::BodyTooLarge)
        ),
        "oversized body must fail with BodyTooLarge"
    );
}

#[test]
fn http_response_parses_status_and_body() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n{\"ok\":1}\n";
    let (head, body) =
        read_http_response(Cursor::new(raw), &HttpLimits::default()).expect("parse HTTP response");
    assert_eq!(head.status, 200, "status code");
    assert_eq!(body, b"{\"ok\":1}\n", "response body");
}

#[test]
fn sse_parser_handles_split_chunks_multiline_data_and_crlf_injection_guard() {
    let bad = SseEvent::data("ok").with_event("bad\r\nevent");
    assert!(
        matches!(bad, Err(HttpError::MalformedResponse(_))),
        "SSE event field must reject CRLF"
    );

    let ev1 = SseEvent::data(r#"{"step":1}"#)
        .with_event("progress")
        .expect("valid event")
        .with_id("evt-1")
        .expect("valid id");
    let ev2 =
        SseEvent::data(include_str!("fixtures/multiline_sse_data.txt").trim_end_matches('\n'));

    let mut wire = ev1.encode().expect("encode ev1");
    wire.extend_from_slice(&ev2.encode().expect("encode ev2"));

    let mut parser = SseParser::new(4096);
    let mut parsed = Vec::new();
    for chunk in wire.chunks(3) {
        parser
            .push(chunk, &mut parsed)
            .expect("incremental SSE chunk");
    }
    parser.finish(&mut parsed).expect("finish SSE stream");
    assert_eq!(parsed, vec![ev1, ev2], "round-tripped SSE events");

    let mut tiny = SseParser::new(8);
    let mut out = Vec::new();
    assert!(
        matches!(tiny.push(&wire, &mut out), Err(HttpError::BodyTooLarge)),
        "oversized SSE event must fail with BodyTooLarge"
    );
}
