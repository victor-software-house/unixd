use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde_json::value::RawValue;
use unixd_protocol::{
    DecodeStep, Fault, FrameBuffer, FrameCodec as _, FrameIoError, FrameStream, Hello, HelloReply,
    InvalidRangeError, LengthPrefixedCodec, Lifecycle, Limits, NdjsonCodec, Negotiation, Outcome,
    Protocol, ProtocolRange, Refusal, RpcRequest, RpcResponse,
};

#[test]
fn protocol_range_negotiation_and_structured_refusals() {
    let range = ProtocolRange::try_new(Protocol::new(2), Protocol::new(4)).unwrap();
    assert_eq!(range.negotiate(Protocol::new(1)), Negotiation::ClientOlder);
    assert_eq!(
        range.negotiate(Protocol::new(2)),
        Negotiation::Admitted(Protocol::new(2))
    );
    assert_eq!(
        range.negotiate(Protocol::new(4)),
        Negotiation::Admitted(Protocol::new(4))
    );
    assert_eq!(range.negotiate(Protocol::new(5)), Negotiation::ClientNewer);
    assert_eq!(
        ProtocolRange::try_new(Protocol::new(4), Protocol::new(2)),
        Err(InvalidRangeError {
            min: Protocol::new(4),
            max: Protocol::new(2),
        })
    );

    // Handshake envelopes round-trip without serde(flatten).
    let hello = Hello {
        protocol: Protocol::new(3),
        meta: "window-1".to_owned(),
    };
    let encoded = serde_json::to_vec(&hello).unwrap();
    let decoded: Hello<String> = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, hello);

    let mismatch: HelloReply<()> = HelloReply::Refused(Refusal::protocol_mismatch(range));
    let raw = serde_json::to_vec(&mismatch).unwrap();
    let parsed: HelloReply<()> = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed, mismatch);

    let rejected: HelloReply<()> =
        HelloReply::Refused(Refusal::rejected("unauthorized", "bad role"));
    let raw = serde_json::to_vec(&rejected).unwrap();
    let parsed: HelloReply<()> = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed, rejected);

    // RPC envelopes round-trip cleanly with RawValue single-pass support.
    let req = RpcRequest {
        protocol: Protocol::new(2),
        id: "req-1".to_owned(),
        body: "ping".to_owned(),
    };
    let req_bytes = serde_json::to_vec(&req).unwrap();
    let raw_req: RpcRequest<&RawValue> = serde_json::from_slice(&req_bytes).unwrap();
    assert_eq!(raw_req.id, "req-1");
    assert_eq!(raw_req.body.get(), r#""ping""#);

    let fault = Fault::unsupported_protocol(Protocol::new(1), range);
    assert_eq!(fault.code, "unsupported_protocol");
    let resp: RpcResponse<String> = RpcResponse {
        protocol: Protocol::new(4),
        id: "req-1".to_owned(),
        outcome: Outcome::Err(fault),
    };
    let resp_bytes = serde_json::to_vec(&resp).unwrap();
    let parsed_resp: RpcResponse<String> = serde_json::from_slice(&resp_bytes).unwrap();
    assert_eq!(parsed_resp, resp);
}

#[test]
fn length_prefixed_codec_round_trips_and_rejects_oversize_before_buffering() {
    let codec = LengthPrefixedCodec;
    let payload = vec![0xab_u8; 4096];
    let mut wire = Vec::new();
    codec.encode(&payload, &mut wire, 16 * 1024).unwrap();
    assert_eq!(
        codec.decode(&mut wire, 0, 16 * 1024),
        DecodeStep::Frame(payload)
    );
    assert_eq!(wire, b"");

    // Header announcing 32 KiB under a 16 KiB cap fails immediately with only 4
    // bytes received.
    let mut header_only = (32_768_u32).to_be_bytes().to_vec();
    assert_eq!(
        codec.decode(&mut header_only, 0, 16 * 1024),
        DecodeStep::Oversize
    );
}

#[test]
fn buffered_frame_stream_preserves_pipelined_frames_and_enforces_caps() {
    let (mut server, client) = UnixStream::pair().unwrap();
    // Write Welcome + pipelined push frame in a single socket write.
    let mut batch = Vec::new();
    let welcome: HelloReply<String> = HelloReply::Welcome {
        protocol: Protocol::new(2),
        meta: "ok".to_owned(),
    };
    NdjsonCodec
        .encode(&serde_json::to_vec(&welcome).unwrap(), &mut batch, 4096)
        .unwrap();
    NdjsonCodec
        .encode(&serde_json::to_vec(&"push-1").unwrap(), &mut batch, 4096)
        .unwrap();
    server.write_all(&batch).unwrap();

    let mut stream = FrameStream::new(client, 4096, 1024);
    let deadline = Some(Instant::now() + Duration::from_secs(2));
    let got_welcome: HelloReply<String> = stream.read_json(deadline).unwrap();
    assert_eq!(got_welcome, welcome);
    let got_push: String = stream.read_json(deadline).unwrap();
    assert_eq!(got_push, "push-1");

    // Length-prefixed FrameStream round trip with cloned writer.
    let (s2, c2) = UnixStream::pair().unwrap();
    let mut reader = FrameStream::with_codec(s2, LengthPrefixedCodec, 8192, 1024);
    let mut writer = FrameStream::with_codec(c2, LengthPrefixedCodec, 8192, 1024)
        .clone_writer()
        .unwrap();
    writer.write_frame(b"binary-bytes", deadline).unwrap();
    assert_eq!(reader.read_frame(deadline).unwrap(), b"binary-bytes");

    // Oversize rejected without hanging.
    let (mut s3, c3) = UnixStream::pair().unwrap();
    s3.write_all(&vec![b'x'; 2048]).unwrap();
    let mut small = FrameStream::new(c3, 128, 128);
    assert!(matches!(
        small.read_frame(deadline),
        Err(FrameIoError::FrameTooLarge)
    ));
}

#[test]
fn nonblocking_frame_buffer_reports_wrote_bytes_and_handles_oversize() {
    let (mut a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    b.set_nonblocking(true).unwrap();

    let mut writer = FrameBuffer::new(256, 128);
    assert!(writer.queue_json(&"hello"));
    let flushed = writer.flush_nonblocking(&mut a);
    assert!(!flushed.closed);
    assert!(flushed.wrote_bytes > 0);

    let mut reader = FrameBuffer::new(256, 128);
    let read = reader.read_nonblocking(&mut b);
    assert!(!read.oversize);
    assert_eq!(read.frames, vec![br#""hello""#.to_vec()]);
}

#[test]
fn limits_and_lifecycle_deserialize_friendly_durations_and_reject_unknown() {
    let limits: Limits = serde_json::from_str(
        r#"{"max_frame_bytes":4096,"handshake_timeout":"2s","max_concurrent_rpc":16}"#,
    )
    .unwrap();
    assert_eq!(limits.max_frame_bytes, 4096);
    assert_eq!(limits.handshake_timeout, Duration::from_secs(2));
    assert_eq!(limits.max_concurrent_rpc, 16);

    let lifecycle: Lifecycle = serde_json::from_str(
        r#"{"idle_timeout":"5m","drain_timeout":"3s","reclaim_on_idle":false}"#,
    )
    .unwrap();
    assert_eq!(lifecycle.idle_timeout, Duration::from_mins(5));
    assert_eq!(lifecycle.drain_timeout, Duration::from_secs(3));
    assert!(!lifecycle.reclaim_on_idle);
    assert!(lifecycle.reclaim_on_pressure);

    let no_pressure: Lifecycle = serde_json::from_str(r#"{"reclaim_on_pressure":false}"#).unwrap();
    assert!(!no_pressure.reclaim_on_pressure);

    let bad: Result<Limits, _> = serde_json::from_str(r#"{"unknown_field":1}"#);
    assert!(bad.unwrap_err().is_data());
}
