# transport Specification

## Purpose

How one request and one response cross a unixd socket: capped frames, versioned envelopes, the peer check, deadlines, and the blocking client.

## Requirements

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

### Requirement: The peer is checked before any read

The server SHALL compare the peer's effective uid with its own before it reads
a frame, and SHALL close a mismatched connection without a reply and without
logging the peer's identity.

#### Scenario: Same user

- **WHEN** a process of the same user connects and sends a request
- **THEN** the handler runs

#### Scenario: Different user

- **WHEN** the peer check reports a uid other than the server's
- **THEN** the connection closes with no bytes written and the handler does not run

### Requirement: Connections have deadlines

The server SHALL close a connection that sends no complete frame within
`read_timeout`, or that does not accept the response within `write_timeout`.

#### Scenario: Silent client

- **WHEN** `read_timeout` is 1 s and a client connects and sends nothing
- **THEN** the server closes the connection after about 1 s and still serves the next client

### Requirement: The caller owns error codes

The handler SHALL return a caller error type that supplies an error code, a
retryable flag, and optional structured details, and the transport SHALL NOT
map codes to its own error type.

#### Scenario: Handler error

- **WHEN** the handler returns an error with code `not_found` and retryable false
- **THEN** the client receives an error envelope with code `not_found`, retryable false, and the handler's details

### Requirement: The client has one deadline

The blocking client SHALL apply one deadline to connect, write, and read, and
SHALL reject a reply whose request id differs from the request. It SHALL accept
only a listener whose uid is its own, or root on macOS where launchd creates
every agent's socket.

#### Scenario: No daemon

- **WHEN** the socket path does not exist
- **THEN** the client returns `Unavailable` without waiting for the deadline

#### Scenario: Wrong request id

- **WHEN** the server replies with a different request id
- **THEN** the client returns `InvalidFrame`

### Requirement: Persistent multiplexed sessions with bounded queues

`Mux` SHALL serve concurrent long-lived bidirectional connections with a per-client outbound cap (`Limits::client_queue`), dropping slow clients on overflow and supporting coalesced snapshot updates via `HubHandle::offer_coalesced`.

#### Scenario: Slow client is dropped without blocking others

- **WHEN** one connected client stops reading and more than `Limits::client_queue` messages are queued for it
- **THEN** `Mux` closes that client and continues delivering messages to healthy clients

### Requirement: Owned reconnecting link and native async RPC client

`ReconnectingLink` SHALL return `PumpEnd::Stop` cleanly when the callback returns `false`, wake immediately from backoff on `LinkHandle::close`, and allow joining its background thread; `unixd-tokio::AsyncRpcClient` SHALL execute non-blocking one-shot RPC calls without `spawn_blocking`.

#### Scenario: ReconnectingLink stops promptly during backoff

- **WHEN** `ReconnectingLink` is waiting in a 5-second backoff against an absent socket and the caller calls `handle.close()` then `handle.join()`
- **THEN** the background thread exits in under 200 ms with no further reconnect attempts
