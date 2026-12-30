//! Zero-Tokio local Streamable HTTP/1.1 + Server-Sent Events (SSE) Model
//! Context Protocol (MCP) server over private `0600` Unix sockets, shared local
//! loopback MCP router, and stateless stdio-to-UDS bridge.
//!
//! `unixd-mcp` eliminates per-session MCP server multiplication: ten concurrent
//! agent sessions share one idle-exiting tool daemon behind either:
//!
//! - [`McpRouter`]: one loopback HTTP/1.1 router
//!   (`127.0.0.1:<port>/mcp/<tool>`). It enforces strict `Host`, `Origin`,
//!   constant-time 256-bit bearer token (`unixd-secrets`, macOS Data Protection
//!   Keychain on signed macOS builds, `0600` runtime file on Linux and unsigned
//!   dev builds), and path containment before forwarding to
//!   `<runtime-dir>/<tool>/<tool>-mcp.sock`.
//! - [`stdio_bridge`]: a thin stateless stdio-to-UDS bridge connecting stdio
//!   MCP clients directly to `<tool>-mcp.sock`, preserving `Mcp-Session-Id` and
//!   flushing pending responses cleanly on `stdin` EOF without terminating the
//!   shared daemon.
//!
//! ## Cargo features
#![doc = document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod bridge;
pub mod http;
pub mod limits;
pub mod router;
pub mod server;
pub mod token;

pub use bridge::{
    BridgeConfig, BridgeError, DEFAULT_BRIDGE_MAX_IN_FLIGHT, run_stdio_bridge, stdio_bridge,
};
use document_features::document_features;
pub use http::{
    HttpError, HttpRequest, HttpResponse, HttpResponseHead, SseEvent, SseParser, read_http_request,
    read_http_response, read_http_response_head, read_sse_stream, status_reason,
    write_http_request, write_http_response, write_sse_event, write_sse_response_headers,
};
pub use limits::{
    DEFAULT_BODY_TIMEOUT, DEFAULT_DRAIN_TIMEOUT, DEFAULT_HEADER_TIMEOUT, DEFAULT_IDLE_TIMEOUT,
    DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_CONCURRENT_CONNECTIONS, DEFAULT_MAX_HEADER_BYTES,
    DEFAULT_MAX_HEADER_COUNT, DEFAULT_WRITE_TIMEOUT, HttpLimits,
};
pub use router::{
    BearerAuth, DEFAULT_DISCOVERY_FILENAME, DEFAULT_SOCKET_SUFFIX, LISTEN_ENV_VAR, McpRouter,
    RouterDiscovery, RouterError, RouterPolicy, ToolName, decode_mcp_tool_path,
    extract_bearer_token, is_valid_tool_name, listen_addr_from_env, parse_listen_addr,
    validate_host_header, validate_origin_header,
};
pub use server::{
    DEFAULT_MAX_SESSIONS, DEFAULT_SESSION_TTL, MCP_SESSION_HEADER, McpHandler, McpReply,
    McpRequestContext, McpServerConfig, McpUdsServer,
};
pub use token::{
    BearerToken, DEFAULT_KEYCHAIN_ACCOUNT, DEFAULT_KEYCHAIN_SERVICE, DEFAULT_TOKEN_FILENAME,
    TokenBackend, TokenError, TokenExportServer, TokenStorage, TokenStore, constant_time_str_eq,
    delete_keychain_token, export_token_from_socket, is_signed_macos_build,
};

const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}

    assert_send::<HttpLimits>();
    assert_sync::<HttpLimits>();
    assert_send::<HttpRequest>();
    assert_send::<HttpResponse>();
    assert_send::<SseEvent>();
    assert_send::<BearerToken>();
    assert_sync::<BearerToken>();
    assert_send::<TokenStore>();
    assert_sync::<TokenStore>();
    assert_send::<RouterPolicy>();
    assert_sync::<RouterPolicy>();
    assert_send::<McpRouter>();
    assert_send::<BridgeConfig>();
    assert_sync::<BridgeConfig>();
};
