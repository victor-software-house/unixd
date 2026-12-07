//! Sans-IO request validation for [`crate::McpRouter`]: loopback bind
//! addresses, strict `Host` and `Origin` checks, constant-time bearer header
//! parsing, percent-decoded tool names, and symlink-safe runtime containment.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::{env, fmt, fs};

use super::RouterError;

/// Environment variable overriding the router's loopback bind address.
pub const LISTEN_ENV_VAR: &str = "UNIXD_MCP_LISTEN";

/// Validated MCP tool segment matching `^[a-z0-9][a-z0-9_-]{0,63}$`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolName(String);

impl ToolName {
    /// Returns the validated tool name slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ToolName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ToolName {
    type Err = RouterError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value)
    }
}

impl TryFrom<&str> for ToolName {
    type Error = RouterError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if !is_valid_tool_name(value) {
            return Err(RouterError::InvalidToolName(value.to_owned()));
        }
        Ok(Self(value.to_owned()))
    }
}

/// Validates whether `value` satisfies `^[a-z0-9][a-z0-9_-]{0,63}$`.
#[must_use]
pub fn is_valid_tool_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !matches!(first, b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Parses a `--listen` / `UNIXD_MCP_LISTEN` bind address and rejects any
/// non-loopback IP address before opening a socket.
///
/// # Errors
///
/// Returns [`RouterError::InvalidListenAddr`] on parse error or
/// [`RouterError::NonLoopbackListenAddr`] when the IP is not loopback.
pub fn parse_listen_addr(raw: &str) -> Result<SocketAddr, RouterError> {
    let Ok(addr) = raw.trim().parse::<SocketAddr>() else {
        return Err(RouterError::InvalidListenAddr(raw.to_owned()));
    };
    if !addr.ip().is_loopback() {
        return Err(RouterError::NonLoopbackListenAddr(addr));
    }
    Ok(addr)
}

/// Resolves the router bind address from `UNIXD_MCP_LISTEN`, defaulting to
/// `127.0.0.1:0` (ephemeral loopback port).
///
/// # Errors
///
/// Returns [`RouterError`] if `UNIXD_MCP_LISTEN` is set to a malformed or
/// non-loopback address.
pub fn listen_addr_from_env() -> Result<SocketAddr, RouterError> {
    match env::var(LISTEN_ENV_VAR) {
        Ok(raw) if !raw.trim().is_empty() => parse_listen_addr(&raw),
        _ => Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
    }
}

/// Validates the HTTP `Host` header against the router's actual bound loopback
/// socket address (`127.0.0.1:<port>` or `[::1]:<port>`) or `localhost:<port>`.
#[must_use]
pub fn validate_host_header(host: Option<&str>, bound: SocketAddr) -> bool {
    let Some(raw) = host else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    let port = bound.port();
    let expected_literal = match bound.ip() {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    };
    if trimmed.eq_ignore_ascii_case(&expected_literal) {
        return true;
    }
    let expected_localhost = format!("localhost:{port}");
    trimmed.eq_ignore_ascii_case(&expected_localhost)
}

/// Validates the optional HTTP `Origin` header against `allowed_origins`.
///
/// Absent `Origin` is accepted (non-browser local clients); any present
/// `Origin` must match an entry in `allowed_origins` verbatim.
#[must_use]
pub fn validate_origin_header(origin: Option<&str>, allowed_origins: &[String]) -> bool {
    let Some(value) = origin else {
        return true;
    };
    let trimmed = value.trim();
    allowed_origins.iter().any(|allowed| allowed == trimmed)
}

/// Extracts the bearer token from `Authorization: Bearer <token>`.
#[must_use]
pub fn extract_bearer_token(authorization: Option<&str>) -> Option<&str> {
    let raw = authorization?.trim();
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty() && !token.bytes().any(|b| b.is_ascii_whitespace())).then_some(token)
}

/// Parses and percent-decodes `/mcp/<tool>` from `target` (ignoring an
/// optional `?query` suffix), rejecting traversal segments, extra slashes,
/// invalid percent escapes, and names failing `^[a-z0-9][a-z0-9_-]{0,63}$`.
///
/// # Errors
///
/// Returns [`RouterError::InvalidToolName`] when the path does not match
/// `/mcp/<tool>` or the decoded tool segment is invalid.
pub fn decode_mcp_tool_path(target: &str) -> Result<ToolName, RouterError> {
    let path_only = target.split_once('?').map_or(target, |(path, _)| path);
    let Some(rest) = path_only.strip_prefix("/mcp/") else {
        return Err(RouterError::InvalidToolName(target.to_owned()));
    };
    if rest.is_empty() || rest.contains('/') {
        return Err(RouterError::InvalidToolName(rest.to_owned()));
    }
    let decoded = percent_decode(rest)?;
    ToolName::try_from(decoded.as_str())
}

fn percent_decode(input: &str) -> Result<String, RouterError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0_usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(RouterError::InvalidToolName(input.to_owned()));
            }
            let Some(hi) = hex_digit(bytes[idx + 1]) else {
                return Err(RouterError::InvalidToolName(input.to_owned()));
            };
            let Some(lo) = hex_digit(bytes[idx + 2]) else {
                return Err(RouterError::InvalidToolName(input.to_owned()));
            };
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    let Ok(text) = String::from_utf8(out) else {
        return Err(RouterError::InvalidToolName(input.to_owned()));
    };
    Ok(text)
}

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Resolves `<runtime_dir>/<tool>/<tool><suffix>` and verifies that neither
/// `<runtime_dir>/<tool>` nor the resolved socket parent escapes canonical
/// `runtime_dir` via a symlink.
///
/// Returns `Ok(None)` when the tool directory or socket does not exist,
/// `Err(RouterError::PathEscape)` when a symlink escapes `runtime_dir`.
pub(crate) fn resolve_tool_socket_path(
    canonical_root: &Path,
    tool: &ToolName,
    socket_suffix: &str,
) -> Result<Option<PathBuf>, RouterError> {
    let tool_dir = canonical_root.join(tool.as_str());
    let Ok(dir_meta) = fs::symlink_metadata(&tool_dir) else {
        return Ok(None);
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(RouterError::PathEscape);
    }
    let Ok(canonical_dir) = fs::canonicalize(&tool_dir) else {
        return Err(RouterError::PathEscape);
    };
    if !canonical_dir.starts_with(canonical_root) {
        return Err(RouterError::PathEscape);
    }
    let socket_name = format!("{}{socket_suffix}", tool.as_str());
    let socket_path = canonical_dir.join(socket_name);
    let Ok(sock_meta) = fs::symlink_metadata(&socket_path) else {
        return Ok(None);
    };
    if sock_meta.file_type().is_symlink() {
        return Err(RouterError::PathEscape);
    }
    Ok(Some(socket_path))
}
