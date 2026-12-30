//! Externally-tagged handshake, RPC, and diagnostic envelopes with zero
//! `#[serde(flatten)]` so decoders parse in a single pass with `&RawValue`.

use std::fmt::Display;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::version::{Protocol, ProtocolRange};

/// First frame sent by a client opening a persistent session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello<M = ()> {
    /// Client's requested protocol version.
    pub protocol: Protocol,
    /// Caller-defined metadata (such as role, view ID, or build tag).
    pub meta: M,
}

/// Structured reason a daemon refused a [`Hello`] handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The client's protocol fell outside the daemon's supported range.
    ProtocolMismatch {
        /// Lowest protocol version the daemon accepts.
        min: Protocol,
        /// Highest protocol version the daemon accepts.
        max: Protocol,
    },
    /// The daemon's application handler rejected the client explicitly.
    Rejected {
        /// Machine-readable rejection code.
        code: String,
        /// Human-readable reason.
        message: String,
    },
}

impl Refusal {
    /// Builds a [`Self::ProtocolMismatch`] from `range`.
    #[must_use]
    pub const fn protocol_mismatch(range: ProtocolRange) -> Self {
        Self::ProtocolMismatch {
            min: range.min(),
            max: range.max(),
        }
    }

    /// Builds a [`Self::Rejected`] refusal with a code and message.
    #[must_use]
    pub fn rejected(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Rejected {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Server reply to [`Hello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloReply<W = ()> {
    /// Handshake accepted at `protocol`, carrying caller-defined welcome data.
    Welcome {
        /// Negotiated protocol version.
        protocol: Protocol,
        /// Application welcome payload.
        meta: W,
    },
    /// Handshake refused with a structured [`Refusal`].
    Refused(Refusal),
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
    /// Server's negotiated (or maximum supported) protocol version.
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
    /// Optional structured context such as an upstream HTTP status code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl Fault {
    const fn from_code_and_message(code: String, message: String) -> Self {
        Self {
            code,
            message,
            retryable: false,
            details: None,
        }
    }

    /// Standard transport fault for a client protocol outside `supported`.
    #[must_use]
    pub fn unsupported_protocol(requested: Protocol, supported: ProtocolRange) -> Self {
        Self {
            code: "unsupported_protocol".to_owned(),
            message: format!("this server speaks protocol {supported}, not {requested}"),
            retryable: false,
            details: Some(serde_json::json!({
                "requested_protocol": requested.get(),
                "min_protocol": supported.min().get(),
                "max_protocol": supported.max().get(),
            })),
        }
    }

    /// Standard transport fault when the RPC body cannot be decoded.
    #[must_use]
    pub fn invalid_request() -> Self {
        Self {
            code: "invalid_request".to_owned(),
            message: "the request body is not one this server answers".to_owned(),
            retryable: false,
            details: None,
        }
    }
}

/// Application error returned by sync and async RPC handlers.
///
/// Its `code`, `retryable`, and `details` are sent as-is, and its
/// `Display` output becomes [`Fault::message`].
pub trait Failure: Display {
    /// Stable machine-readable error code.
    fn code(&self) -> &str;
    /// Whether retrying the same request may succeed later.
    fn retryable(&self) -> bool;
    /// Optional structured context for [`Fault::details`].
    fn details(&self) -> Option<Value> {
        None
    }

    /// Converts this application error into a wire [`Fault`].
    fn to_fault(&self) -> Fault {
        let mut fault = Fault::from_code_and_message(self.code().to_owned(), self.to_string());
        fault.retryable = self.retryable();
        fault.details = self.details();
        fault
    }
}

/// Optional standard health and liveness payload reporting process identity,
/// supported protocol range, active work count, and age of the oldest held
/// work item (for liveness checks that detect stalled work).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonHealth {
    /// Process ID of the running daemon.
    pub pid: u32,
    /// Minimum supported protocol version.
    pub protocol_min: Protocol,
    /// Maximum supported protocol version.
    pub protocol_max: Protocol,
    /// Number of currently active connections or in-flight requests.
    pub active: usize,
    /// Age in milliseconds of the oldest in-flight work item, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_active_ms: Option<u64>,
}
