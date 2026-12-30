//! Integration tests for `unixd-mcp`: HTTP/1.1 + SSE framing, UDS MCP server,
//! shared loopback router security boundaries, bearer token persistence &
//! peer-gated export, and concurrent stdio-to-UDS bridge sessions.

#![expect(
    clippy::expect_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

mod bridge;
mod common;
mod http;
mod router;
mod router_errors;
mod token;
