# Single-daemon Streamable HTTP MCP router and stdio bridge

## Purpose

Define local Streamable HTTP MCP over Unix sockets, one shared loopback MCP router, and a stateless stdio-to-UDS bridge in `unixd-mcp`.

## ADDED Requirements

### Requirement: Local Streamable HTTP MCP over Unix domain sockets

`unixd-mcp` SHALL serve Streamable HTTP/1.1 MCP (`POST` JSON-RPC / SSE, `GET` SSE stream, `DELETE` session end, `Mcp-Session-Id`) directly over `unixd` `0600` Unix sockets with `PeerPolicy` enforcement and zero per-tool TCP ports.

#### Scenario: Tool daemon handles MCP initialize and tool call over UDS

- **WHEN** a client sends an HTTP `POST /` MCP `initialize` request followed by `tools/call` over the tool's Unix socket
- **THEN** the daemon returns a valid `Mcp-Session-Id` header and streams or returns the JSON-RPC response

### Requirement: Shared local loopback Streamable HTTP router

`unixd-mcp` SHALL provide one shared local router listening on `127.0.0.1:<port>` (override: `--listen` or `UNIXD_MCP_LISTEN`) that proxies `/mcp/<tool>` to `<runtime-dir>/<tool>/<tool>-mcp.sock`, waking socket-activated tool daemons on demand.

#### Scenario: First HTTP request wakes an idle tool daemon

- **WHEN** an MCP client sends `POST http://127.0.0.1:<port>/mcp/kiban` while the `kiban` daemon is idle
- **THEN** the router connects to `kiban`'s socket, `launchd` or `systemd` starts one `kiban` daemon, and the response returns to the client

### Requirement: Tool path validation and confused-deputy boundary

The router SHALL reject (HTTP `400`) any percent-decoded `<tool>` segment not matching `^[a-z0-9][a-z0-9_-]{0,63}$` and SHALL verify the resolved socket path stays under `<runtime-dir>`.
Because proxied connections carry the router's own UID and code signature, tools enforcing per-client code-signing `PeerPolicy` SHALL either reject router-proxied sockets or require a matching per-tool `RouterPolicy`.

#### Scenario: Path traversal tool segment is rejected

- **WHEN** a client requests `POST http://127.0.0.1:<port>/mcp/..%2Fother`
- **THEN** the router returns HTTP `400 Bad Request` without opening any socket

### Requirement: Loopback bind, Host, and Origin defense

The router SHALL reject non-loopback `--listen` bind addresses, reject requests whose `Host` does not match the bound loopback literal (`127.0.0.1:<port>` or `[::1]:<port>`) or `localhost:<port>`, and reject disallowed `Origin` headers (empty allowlist by default).

#### Scenario: Cross-origin browser request is rejected

- **WHEN** a request arrives with `Origin: https://evil.example`
- **THEN** the router returns HTTP `403 Forbidden` without opening any backend Unix socket

#### Scenario: Bound IPv6 loopback Host header is accepted

- **WHEN** the router binds `--listen [::1]:<port>` and receives a request with `Host: [::1]:<port>`
- **THEN** the `Host` check accepts the request

### Requirement: Bearer-token provisioning and constant-time verification

The router SHALL verify a constant-time 256-bit bearer token from `unixd-secrets` and fail closed if provisioning fails unless `RouterPolicy::without_bearer_auth()` is set.
Developer ID signed macOS builds SHALL store the token only in the Data Protection Keychain (never in a plaintext discovery file) and gate `unixd-mcp token` export on interactive confirmation or peer code-signing checks; Linux and unsigned local dev macOS builds SHALL use a `0600` per-user runtime file.

#### Scenario: Missing bearer token is rejected

- **WHEN** a request arrives without the configured `Authorization: Bearer` header
- **THEN** the router returns HTTP `401 Unauthorized` without forwarding to any backend

### Requirement: Stateless stdio-to-UDS bridge

`unixd-mcp::stdio_bridge` SHALL connect a stdio MCP client to a tool's `<tool>-mcp.sock`, translate newline-delimited JSON-RPC frames from `stdin` into Streamable HTTP `POST` requests (reusing `Mcp-Session-Id`), and write response or SSE JSON-RPC messages to `stdout`.
On `stdin` EOF, the bridge SHALL flush pending in-flight daemon responses to `stdout` (bounded by a configurable drain timeout) and then exit `0` without terminating the shared daemon.

#### Scenario: Multiple stdio sessions share one daemon process

- **WHEN** three stdio MCP clients run `stdio_bridge` against the same tool socket concurrently
- **THEN** all three talk to the single shared daemon PID and each bridge flushes pending responses and exits `0` when its `stdin` closes
