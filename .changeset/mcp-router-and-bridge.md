---
unixd: patch
---

Add zero-Tokio `unixd-mcp` crate with Streamable HTTP/1.1 + SSE MCP over private `0600` Unix sockets (`McpUdsServer`), shared local loopback MCP router (`McpRouter`) with strict `Host`/`Origin`/constant-time 256-bit bearer-token defenses (`unixd-secrets`, Data Protection Keychain + `LocalAuthentication` / `PeerPolicy` export socket on signed macOS builds, `0600` runtime file on Linux), and stateless multi-session `stdio_bridge`, wired into `unixd` under the optional `mcp` feature.
