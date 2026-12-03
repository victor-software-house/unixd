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

### Requirement: DNS-rebinding, origin, and bearer-token defense

The loopback router SHALL reject requests whose `Host` is not `127.0.0.1` or `localhost`, reject requests with any disallowed `Origin` header (empty allowlist by default), and require a 256-bit `Authorization: Bearer <token>` stored in `unixd-secrets` unless explicitly disabled with `RouterPolicy::without_bearer_auth()`.

#### Scenario: Cross-origin browser request is rejected

- **WHEN** a request arrives with `Origin: https://evil.example`
- **THEN** the router returns HTTP `403 Forbidden` without opening any backend Unix socket

#### Scenario: Missing bearer token is rejected

- **WHEN** a request arrives without the configured `Authorization: Bearer` header
- **THEN** the router returns HTTP `401 Unauthorized` without forwarding to any backend

### Requirement: Stateless stdio-to-UDS bridge

`unixd-mcp::stdio_bridge` SHALL connect a stdio MCP client to a tool's `unixd` socket, forward JSON-RPC lines bidirectionally, and exit `0` on `stdin` EOF without terminating the shared daemon.

#### Scenario: Multiple stdio sessions share one daemon process

- **WHEN** three stdio MCP clients run `stdio_bridge` against the same tool socket concurrently
- **THEN** all three talk to the single shared daemon PID and each bridge exits `0` when its `stdin` closes
