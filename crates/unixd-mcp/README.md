# unixd-mcp

Zero-Tokio Streamable HTTP/1.1 + SSE Model Context Protocol (MCP) over private `0600` Unix sockets, one shared local loopback Streamable HTTP router, and a thin stateless stdio-to-UDS bridge.

## Overview

- **`McpUdsServer`**: serves Streamable HTTP MCP (`POST` JSON-RPC / SSE, `GET` SSE stream, `DELETE` session end, `Mcp-Session-Id`) over `0600` Unix sockets with `PeerPolicy` enforcement before reading a byte, `ActivityTransaction` guards for macOS `EnablePressuredExit`, and `unixd_os::events::Poller` idle/pressure management.
- **`McpRouter`**: binds strictly to a loopback TCP address (`127.0.0.1:<port>` or `[::1]:<port>`). It validates `Host`, `Origin` (empty allowlist by default), and constant-time 256-bit bearer tokens (`unixd-secrets`, Data Protection Keychain on signed macOS builds, `0600` runtime file on Linux and unsigned dev builds). It validates percent-decoded `/mcp/<tool>` segments (`^[a-z0-9][a-z0-9_-]{0,63}$`) before forwarding to `<runtime-dir>/<tool>/<tool>-mcp.sock`.
- **`stdio_bridge`**: connects stdio MCP clients to `<tool>-mcp.sock`, preserves `Mcp-Session-Id`, streams JSON and SSE replies to `stdout`, and drains pending responses cleanly on `stdin` EOF without terminating the shared daemon.
