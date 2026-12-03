## MODIFIED Requirements

### Requirement: Frames have a size cap

`unixd-protocol` SHALL expose a pluggable `FrameCodec` (`NdjsonCodec` default and `LengthPrefixedCodec` for binary frames) and a 64 KiB buffered `FrameStream` that enforces `Limits::max_frame_bytes` before buffering, refreshes per-syscall timeouts, retries `EINTR`, and preserves unread bytes after handshake into the live session.

#### Scenario: Round trip

- **WHEN** a client sends one request frame under the cap
- **THEN** the handler receives the decoded request and the client receives one response frame

#### Scenario: Oversize frame

- **WHEN** `Limits::max_frame_bytes` is 1024 and a peer writes 64 KiB without a newline
- **THEN** the server closes the connection without a reply after reading at most the cap

#### Scenario: Length-prefixed binary frame round trip and oversize rejection

- **WHEN** a client sends a 4 KiB binary frame with `LengthPrefixedCodec` under a 16 KiB cap followed by an announced 32 KiB header
- **THEN** the first frame decodes cleanly in one read pass and the second is rejected as `FrameTooLarge` before allocating 32 KiB

#### Scenario: Buffered handshake preserves pipelined post-welcome frame

- **WHEN** a server writes `HelloReply::Welcome` and an initial push frame in the same socket write
- **THEN** `Connector::connect` parses the welcome and `SessionClient::recv` yields the initial push frame with no bytes lost

### Requirement: Envelopes carry the protocol version

`unixd-protocol` SHALL support `ProtocolRange { min, max }` negotiation on servers and structured `HelloReply::Refused(Refusal)` distinguishing `Refusal::ProtocolMismatch { min, max }` from handler `Refusal::Rejected { code, message }`.

#### Scenario: Unsupported major

- **WHEN** a protocol-1 RPC server receives a request carrying protocol 2
- **THEN** it replies with an error envelope whose code is `unsupported_protocol` and closes

#### Scenario: Newer client replaces older daemon

- **WHEN** a protocol-2 client connects to a protocol-1 managed daemon with `AutoStart`
- **THEN** the daemon replies `Refusal::ProtocolMismatch { min: 1, max: 1 }`, the client stops the older daemon and waits on `daemon.lock`, and starts a protocol-2 daemon

#### Scenario: Older client leaves newer daemon running

- **WHEN** a protocol-1 client connects to a protocol-2 daemon
- **THEN** `Connector` returns `ConnectOutcome::DaemonNewer { min: 2, max: 2 }` and does not stop the daemon

#### Scenario: Range server admits older compatible client and rejects out-of-range client

- **WHEN** a server advertises `ProtocolRange::new(Protocol::new(2), Protocol::new(3))`
- **THEN** a protocol-2 client is admitted at protocol 2, and a protocol-1 client receives `Refusal::ProtocolMismatch { min: 2, max: 3 }`

## ADDED Requirements

### Requirement: Owned reconnecting link and native async RPC client

`ReconnectingLink` SHALL return `PumpEnd::Stop` cleanly when the callback returns `false`, wake immediately from backoff on `LinkHandle::close`, and allow joining its background thread; `unixd-tokio::AsyncRpcClient` SHALL execute non-blocking one-shot RPC calls without `spawn_blocking`.

#### Scenario: ReconnectingLink stops promptly during backoff

- **WHEN** `ReconnectingLink` is waiting in a 5-second backoff against an absent socket and the caller calls `handle.close()` then `handle.join()`
- **THEN** the background thread exits in under 200 ms with no further reconnect attempts
