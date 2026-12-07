---
unixd: patch
---

Add zero-Tokio `unixd-mcp` crate with Streamable HTTP/1.1 + SSE MCP over private `0600` Unix sockets (`McpUdsServer`) and a stateless multi-session `stdio_bridge`. Add `McpRouter` with strict `Host`, `Origin`, and constant-time 256-bit bearer-token checks backed by `unixd-secrets`, Data Protection Keychain on signed macOS builds, and `0600` runtime files on Linux. Wire `unixd-mcp` into `unixd` under the optional `mcp` feature.
