//! Wire envelopes for persistent sessions and one-shot RPC.
//!
//! Every enum uses external tagging with no `#[serde(flatten)]` or internal
//! tag buffering, avoiding serde's private `Content` buffer and allowing
//! single-pass parsing with `&serde_json::value::RawValue`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Monotonic protocol version number carried in handshakes and RPC frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Protocol(u32);

impl Protocol {
    /// Creates a protocol version number.
    #[must_use]
    pub const fn new(number: u32) -> Self {
        Self(number)
    }

    /// Returns the raw integer version.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// First frame sent by a client connecting to a persistent [`crate::Mux`]
/// session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello<M = ()> {
    /// Client's protocol version.
    pub protocol: Protocol,
    /// Caller-defined metadata (such as pane role or view ID).
    pub meta: M,
}

/// Server reply to [`Hello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloReply<W = ()> {
    /// Handshake accepted; carries caller-defined welcome payload.
    Welcome(W),
    /// Handshake refused because the server speaks `protocol`.
    Refused {
        /// Server's protocol version.
        protocol: Protocol,
    },
}

/// One-shot RPC request envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcRequest<B> {
    /// Sender's protocol version.
    pub protocol: Protocol,
    /// Caller-chosen request identifier echoed in [`RpcResponse::id`].
    pub id: String,
    /// Caller's request payload.
    pub body: B,
}

/// One-shot RPC response envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcResponse<R> {
    /// Server's protocol version.
    pub protocol: Protocol,
    /// Identifier of the request this answers.
    pub id: String,
    /// Handler result as `{"ok": ...}` or `{"err": ...}`.
    pub outcome: Outcome<R>,
}

/// Handler result carried inside [`RpcResponse::outcome`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome<R> {
    /// Successful response payload.
    Ok(R),
    /// Handler or transport fault.
    Err(Fault),
}

/// Structured wire error returned in [`Outcome::Err`].
///
/// The transport reserves `unsupported_protocol` and `invalid_request`;
/// handlers define all other codes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    /// Stable machine-readable error code.
    pub code: String,
    /// Human-readable description.
    pub message: String,
    /// Whether retrying the same request may succeed later.
    pub retryable: bool,
    /// Optional structured context such as an upstream status code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}
