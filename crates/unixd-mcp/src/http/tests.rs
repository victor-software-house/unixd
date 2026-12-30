use std::{
    io::{self, Cursor, Error as IoError, ErrorKind, Read, Write},
    sync::Arc,
    thread,
    time::Duration,
};

use rstest::rstest;
use unixd_os::events::{Poller, Token};

use super::{
    HttpError,
    body::{
        BodyFraming, determine_request_framing, determine_response_framing, read_body_with,
        read_head_with,
    },
    io_util::{DeadlineStream, attach_active_requests, flush_retry, write_all_with_deadline},
    sse::{SseEvent, SseParser, read_sse_stream, write_sse_event},
    wire::{parse_request_head, parse_response_head, write_all_plain},
};

struct ClosedWriter;

impl Write for ClosedWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Ok(0)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChunkReader<'a> {
    chunks: &'a [&'a [u8]],
    index: usize,
}

impl<'a> ChunkReader<'a> {
    const fn new(chunks: &'a [&'a [u8]]) -> Self {
        Self { chunks, index: 0 }
    }

    fn next_chunk(&mut self, dst: &mut [u8]) -> usize {
        let Some(chunk) = self.chunks.get(self.index) else {
            return 0;
        };
        self.index += 1;
        let len = chunk.len().min(dst.len());
        dst[..len].copy_from_slice(&chunk[..len]);
        len
    }
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(self.next_chunk(buf))
    }
}

struct ZeroWriteDeadlineStream;

impl Read for ZeroWriteDeadlineStream {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
}

impl Write for ZeroWriteDeadlineStream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Ok(0)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl DeadlineStream for ZeroWriteDeadlineStream {
    fn set_read_deadline(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    fn set_write_deadline(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn active_requests_enforces_cap_wakes_drain_and_times_out() {
    let mut poller = Poller::new().expect("create poller");
    let (active, mut watcher) =
        attach_active_requests(&mut poller, Token::new(42)).expect("attach active requests");
    let active = Arc::new(active);

    // Immediate return when empty or zero timeout.
    active.wait_drained(Duration::from_millis(50));
    assert!(active.enter(2));
    assert!(active.enter(2));
    assert!(!active.enter(2), "cap of 2 rejects third admission");
    assert_eq!(active.in_flight(), 2);

    // Zero timeout returns without waiting.
    active.wait_drained(Duration::ZERO);
    // Short timeout expires while requests remain active.
    active.wait_drained(Duration::from_millis(15));
    assert_eq!(active.in_flight(), 2);

    // Releasing both requests wakes wait_drained and writes the drain pipe.
    let releaser = Arc::clone(&active);
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        releaser.leave();
        releaser.leave();
    });
    active.wait_drained(Duration::from_secs(2));
    handle.join().expect("join releaser");
    assert_eq!(active.in_flight(), 0);
    watcher.drain();
}

#[test]
fn write_helpers_report_closed_on_zero_byte_write() {
    let mut plain = ClosedWriter;
    assert!(matches!(
        write_all_plain(&mut plain, b"hello"),
        Err(HttpError::Closed)
    ));
    let mut sse_writer = ClosedWriter;
    assert!(matches!(
        write_sse_event(&mut sse_writer, &SseEvent::data("hi")),
        Err(HttpError::Closed)
    ));
    let mut deadline_stream = ZeroWriteDeadlineStream;
    assert!(matches!(
        write_all_with_deadline(&mut deadline_stream, b"hi", Duration::from_secs(1)),
        Err(HttpError::Closed)
    ));
}

#[derive(Clone, Copy)]
enum RequestFramingFailure {
    MalformedRequest,
    UnsupportedTe,
}

#[rstest]
#[case::empty(&[], Ok(BodyFraming::Empty))]
#[case::zero_cl(&[("Content-Length", "0")], Ok(BodyFraming::Empty))]
#[case::content_len(&[("Content-Length", "12")], Ok(BodyFraming::ContentLength(12)))]
#[case::chunked(&[("Transfer-Encoding", "chunked")], Ok(BodyFraming::Chunked))]
#[case::conflict(&[("Transfer-Encoding", "chunked"), ("Content-Length", "4")], Err(RequestFramingFailure::MalformedRequest))]
#[case::bad_te(&[("Transfer-Encoding", "gzip")], Err(RequestFramingFailure::UnsupportedTe))]
#[case::bad_cl(&[("Content-Length", "abc")], Err(RequestFramingFailure::MalformedRequest))]
#[case::conflicting_cl(&[("Content-Length", "4"), ("Content-Length", "5")], Err(RequestFramingFailure::MalformedRequest))]
#[case::matching_cl(&[("Content-Length", "4"), ("Content-Length", "4")], Ok(BodyFraming::ContentLength(4)))]
fn request_framing_cases(
    #[case] raw_headers: &[(&str, &str)],
    #[case] expected: Result<BodyFraming, RequestFramingFailure>,
) {
    let headers: Vec<(String, String)> = raw_headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let actual = determine_request_framing(&headers);
    match expected {
        Ok(framing) => assert_eq!(actual.expect("valid framing"), framing),
        Err(RequestFramingFailure::MalformedRequest) => {
            let err = actual.expect_err("expected malformed request");
            assert!(matches!(err, HttpError::MalformedRequest(_)), "got {err:?}");
        }
        Err(RequestFramingFailure::UnsupportedTe) => {
            let err = actual.expect_err("expected unsupported transfer-encoding");
            assert!(
                matches!(err, HttpError::UnsupportedTransferEncoding),
                "got {err:?}"
            );
        }
    }
}

#[rstest]
#[case::no_content(204, &[("Content-Length", "10")], Some(BodyFraming::Empty))]
#[case::not_modified(304, &[], Some(BodyFraming::Empty))]
#[case::informational(100, &[], Some(BodyFraming::Empty))]
#[case::zero_cl(200, &[("Content-Length", "0")], Some(BodyFraming::Empty))]
#[case::chunked(200, &[("Transfer-Encoding", "chunked")], Some(BodyFraming::Chunked))]
#[case::until_eof(200, &[], Some(BodyFraming::UntilEof))]
#[case::conflict(200, &[("Transfer-Encoding", "chunked"), ("Content-Length", "3")], None)]
fn response_framing_cases(
    #[case] status: u16,
    #[case] raw_headers: &[(&str, &str)],
    #[case] expected: Option<BodyFraming>,
) {
    let headers: Vec<(String, String)> = raw_headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let actual = determine_response_framing(status, &headers);
    if let Some(framing) = expected {
        assert_eq!(actual.expect("valid response framing"), framing);
    } else {
        let err = actual.expect_err("expected malformed response");
        assert!(
            matches!(err, HttpError::MalformedResponse(_)),
            "got {err:?}"
        );
    }
}

#[derive(Clone, Copy)]
enum HeadFailure {
    TooLarge,
    Closed,
}

#[rstest]
#[case::head_too_large(16, &[b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice()], HeadFailure::TooLarge)]
#[case::head_closed(128, &[b"GET / HTTP/1.1\r\n".as_slice()], HeadFailure::Closed)]
fn read_head_error_cases(
    #[case] limit: usize,
    #[case] chunks: &[&[u8]],
    #[case] expected: HeadFailure,
) {
    let mut reader = ChunkReader::new(chunks);
    let err = read_head_with(limit, |dst| Ok(reader.next_chunk(dst))).expect_err("head must fail");
    match expected {
        HeadFailure::TooLarge => assert!(matches!(err, HttpError::HeaderTooLarge), "got {err:?}"),
        HeadFailure::Closed => assert!(matches!(err, HttpError::Closed), "got {err:?}"),
    }
}

#[derive(Clone, Copy)]
enum BodyFailure {
    Closed,
    TooLarge,
    Malformed,
}

#[rstest]
#[case::cl_truncated(b"abcde".to_vec(), BodyFraming::ContentLength(3), 64, &[], Ok(b"abc".as_slice()))]
#[case::cl_closed(Vec::new(), BodyFraming::ContentLength(10), 64, &[b"hi".as_slice()], Err(BodyFailure::Closed))]
#[case::cl_too_large(Vec::new(), BodyFraming::ContentLength(100), 16, &[], Err(BodyFailure::TooLarge))]
#[case::eof_ok(b"a".to_vec(), BodyFraming::UntilEof, 64, &[b"bc".as_slice()], Ok(b"abc".as_slice()))]
#[case::eof_leftover_too_large(b"abcdef".to_vec(), BodyFraming::UntilEof, 3, &[], Err(BodyFailure::TooLarge))]
#[case::eof_stream_too_large(b"ab".to_vec(), BodyFraming::UntilEof, 3, &[b"cd".as_slice()], Err(BodyFailure::TooLarge))]
#[case::chunked_ok(Vec::new(), BodyFraming::Chunked, 64, &[b"4\r\nwiki\r\n0\r\n\r\n".as_slice()], Ok(b"wiki".as_slice()))]
#[case::chunked_bad_hex(Vec::new(), BodyFraming::Chunked, 64, &[b"zz\r\n".as_slice()], Err(BodyFailure::Malformed))]
#[case::chunked_missing_crlf(Vec::new(), BodyFraming::Chunked, 64, &[b"2\r\nhixx0\r\n\r\n".as_slice()], Err(BodyFailure::Malformed))]
#[case::chunked_too_large(Vec::new(), BodyFraming::Chunked, 2, &[b"4\r\nwiki\r\n0\r\n\r\n".as_slice()], Err(BodyFailure::TooLarge))]
fn read_body_cases(
    #[case] leftover: Vec<u8>,
    #[case] framing: BodyFraming,
    #[case] max_body: usize,
    #[case] chunks: &[&[u8]],
    #[case] expected: Result<&[u8], BodyFailure>,
) {
    let mut reader = ChunkReader::new(chunks);
    let actual = read_body_with(
        leftover,
        framing,
        max_body,
        |dst| Ok(reader.next_chunk(dst)),
    );
    match expected {
        Ok(bytes) => assert_eq!(actual.expect("body read succeeds"), bytes),
        Err(BodyFailure::Closed) => {
            let err = actual.expect_err("expected closed body error");
            assert!(matches!(err, HttpError::Closed), "got {err:?}");
        }
        Err(BodyFailure::TooLarge) => {
            let err = actual.expect_err("expected body too large error");
            assert!(matches!(err, HttpError::BodyTooLarge), "got {err:?}");
        }
        Err(BodyFailure::Malformed) => {
            let err = actual.expect_err("expected malformed body error");
            assert!(matches!(err, HttpError::MalformedRequest(_)), "got {err:?}");
        }
    }
}

#[test]
fn sse_and_wire_edge_cases() {
    let mut parser = SseParser::new(8);
    let mut events = Vec::new();
    assert!(matches!(
        parser.push(b"data: 123456789\r\n\r\n", &mut events),
        Err(HttpError::BodyTooLarge)
    ));

    let mut multi_parser = SseParser::new(10);
    assert!(matches!(
        multi_parser.push(
            b"retry: 1000\r\ndata: 12345\r\ndata: 67890\r\n\r\n",
            &mut events
        ),
        Err(HttpError::BodyTooLarge)
    ));

    let mut utf8_parser = SseParser::new(64);
    assert!(matches!(
        utf8_parser.push(b"data: \xff\r\n\r\n", &mut events),
        Err(HttpError::MalformedResponse(_))
    ));

    let mut streamed = Vec::new();
    let chunks: &[&[u8]] = &[
        b"retry: 500\n",
        b"event: msg\n",
        b"data: hello\r\n\r\n",
        b"data: tail",
    ];
    read_sse_stream(b"data: init\r\n\r\n", ChunkReader::new(chunks), 128, |ev| {
        streamed.push(ev.data);
        Ok(())
    })
    .expect("read multi-chunk SSE stream");
    assert_eq!(streamed, vec!["init", "hello", "tail"]);

    let req_err = parse_request_head(b"\xff\xfe", 16).expect_err("invalid UTF-8 request fails");
    assert!(matches!(req_err, HttpError::MalformedRequest(_)));
    let resp_err = parse_response_head(b"\xff\xfe", 16).expect_err("invalid UTF-8 response fails");
    assert!(matches!(resp_err, HttpError::MalformedResponse(_)));
}

struct InterruptedOnce<T> {
    inner: T,
    interrupted_read: bool,
    interrupted_write: bool,
    interrupted_flush: bool,
}

impl<T> InterruptedOnce<T> {
    const fn new(inner: T) -> Self {
        Self {
            inner,
            interrupted_read: false,
            interrupted_write: false,
            interrupted_flush: false,
        }
    }
}

impl<T: Read> Read for InterruptedOnce<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.interrupted_read {
            self.interrupted_read = true;
            return Err(IoError::new(ErrorKind::Interrupted, "eintr"));
        }
        self.inner.read(buf)
    }
}

impl<T: Write> Write for InterruptedOnce<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.interrupted_write {
            self.interrupted_write = true;
            return Err(IoError::new(ErrorKind::Interrupted, "eintr"));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.interrupted_flush {
            self.interrupted_flush = true;
            return Err(IoError::new(ErrorKind::Interrupted, "eintr"));
        }
        self.inner.flush()
    }
}

impl<T: Read + Write> DeadlineStream for InterruptedOnce<T> {
    fn set_read_deadline(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    fn set_write_deadline(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn io_and_sse_helpers_retry_on_eintr_and_drain_eof() {
    let mut writer = InterruptedOnce::new(Cursor::new(Vec::<u8>::new()));
    write_all_with_deadline(&mut writer, b"hello", Duration::from_secs(1))
        .expect("write retries eintr");
    flush_retry(&mut writer).expect("flush retries eintr");
    assert_eq!(writer.inner.into_inner(), b"hello");

    let mut sse_out = InterruptedOnce::new(Vec::<u8>::new());
    let ev = SseEvent::data("ping");
    write_sse_event(&mut sse_out, &ev).expect("sse write retries eintr");
    let mut got = Vec::new();
    read_sse_stream(
        b"",
        InterruptedOnce::new(sse_out.inner.as_slice()),
        128,
        |e| {
            got.push(e.data);
            Ok(())
        },
    )
    .expect("sse read retries eintr");
    assert_eq!(got, vec!["ping"]);

    let mut poller = Poller::new().expect("create poller");
    let (active, mut watcher) = attach_active_requests(&mut poller, Token::new(9)).expect("attach");
    drop(active);
    watcher.drain();
}
