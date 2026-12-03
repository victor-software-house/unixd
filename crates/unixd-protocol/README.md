# unixd-protocol

Protocol version ranges, externally-tagged handshake and RPC envelopes, pluggable framing codecs, and 64 KiB buffered Unix stream I/O with zero async runtime.

## Capabilities

- **Version negotiation (`version`):** `Protocol(u32)` and `ProtocolRange { min, max }` so a daemon can admit a compatible range of clients and report its exact supported range on refusal.
- **Externally-tagged envelopes (`envelope`):** `Hello`, `HelloReply` (with structured `Refusal::ProtocolMismatch` vs `Refusal::Rejected`), `RpcRequest`, `RpcResponse`, `Outcome`, `Fault`, `Failure`, and `DaemonHealth`, with zero `#[serde(flatten)]` for single-pass `&RawValue` decoding.
- **Pluggable codecs (`codec`):** sans-IO `FrameCodec` with `NdjsonCodec` (incremental `memchr` scan) and `LengthPrefixedCodec` (4-byte big-endian length checked before allocation).
- **Buffered stream & non-blocking buffer (`stream`, `buffer`, `limits`):** 64 KiB `FrameStream` preserving pipelined bytes across handshakes, non-blocking `FrameBuffer` with buffer shrink past `retained_buffer_bytes`, and `Limits` / `Lifecycle` config structs.

## Example

```rust
use unixd_protocol::codec::{DecodeStep, FrameCodec as _, LengthPrefixedCodec};

let codec = LengthPrefixedCodec;
let mut wire = Vec::new();
codec.encode(b"hello", &mut wire, 1024).unwrap();
assert_eq!(codec.decode(&mut wire, 0, 1024), DecodeStep::Frame(b"hello".to_vec()));
```

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-protocol).

## License

MIT.
