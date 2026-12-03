## MODIFIED Requirements

### Requirement: Frames have a size cap

The server and client SHALL read newline-delimited JSON frames capped at `Limits::max_frame_bytes` before buffering, scanning only newly read bytes, and SHALL shrink drained buffers larger than `Limits::retained_buffer_bytes`.

#### Scenario: Round trip

- **WHEN** a client sends one request frame under the cap
- **THEN** the handler receives the decoded request and the client receives one response frame

#### Scenario: Oversize frame

- **WHEN** `Limits::max_frame_bytes` is 1024 and a peer writes 64 KiB without a newline
- **THEN** the server closes the connection without a reply after reading at most the cap

### Requirement: Envelopes carry the protocol version

Every handshake (`Hello`, `HelloReply`) and RPC (`RpcRequest`, `RpcResponse`) envelope SHALL carry a `Protocol(u32)` version using externally tagged enums with no `#[serde(flatten)]`, and a mismatched protocol SHALL be refused or returned as `unsupported_protocol`.

#### Scenario: Unsupported major

- **WHEN** a protocol-1 RPC server receives a request carrying protocol 2
- **THEN** it replies with an error envelope whose code is `unsupported_protocol` and closes

#### Scenario: Newer client replaces older daemon

- **WHEN** a protocol-2 client connects to a protocol-1 managed daemon with `AutoStart`
- **THEN** the daemon replies `Refused { protocol: 1 }`, the client stops the older daemon and waits on `daemon.lock`, and starts a protocol-2 daemon

#### Scenario: Older client leaves newer daemon running

- **WHEN** a protocol-1 client connects to a protocol-2 daemon
- **THEN** `Connector` returns `ConnectOutcome::DaemonNewer { daemon_protocol: 2 }` and does not stop the daemon

## ADDED Requirements

### Requirement: Persistent multiplexed sessions with bounded queues

`Mux` SHALL serve concurrent long-lived bidirectional connections with a per-client outbound cap (`Limits::client_queue`), dropping slow clients on overflow and supporting coalesced snapshot updates via `HubHandle::offer_coalesced`.

#### Scenario: Slow client is dropped without blocking others

- **WHEN** one connected client stops reading and more than `Limits::client_queue` messages are queued for it
- **THEN** `Mux` closes that client and continues delivering messages to healthy clients
