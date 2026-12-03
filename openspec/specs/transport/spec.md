# transport Specification

## Purpose

How one request and one response cross a unixd socket: capped frames, versioned envelopes, the peer check, deadlines, and the blocking client.

## Requirements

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

The blocking client SHALL apply one deadline to connect, write, and read, SHALL
accept only a listener whose uid is its own, or root on macOS, where launchd
creates every agent's socket, and SHALL reject a reply whose request id
differs from the request.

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
