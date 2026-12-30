//! Protocol versions, envelopes, pluggable framing codecs, and 64 KiB buffered
//! Unix stream I/O.
//!
//! `unixd-protocol` has no async runtime and no signal or server-loop
//! dependencies, so thin CLI clients can depend on it directly without pulling
//! in server machinery.
//!
//! ## Quick start
//!
//! ```
//! use unixd_protocol::{
//!     DecodeStep, FrameCodec as _, LengthPrefixedCodec, Negotiation, Protocol, ProtocolRange,
//! };
//!
//! let range = ProtocolRange::try_new(Protocol::new(2), Protocol::new(3))?;
//! assert_eq!(
//!     range.negotiate(Protocol::new(2)),
//!     Negotiation::Admitted(Protocol::new(2))
//! );
//!
//! let mut buf = Vec::new();
//! LengthPrefixedCodec.encode(b"payload", &mut buf, 1024)?;
//! assert_eq!(
//!     LengthPrefixedCodec.decode(&mut buf, 0, 1024),
//!     DecodeStep::Frame(b"payload".to_vec())
//! );
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Modules
//!
//! - [`version`]: [`Protocol`], [`ProtocolRange`], and [`Negotiation`].
//! - [`envelope`]: [`Hello`], [`HelloReply`], [`Refusal`], [`RpcRequest`],
//!   [`RpcResponse`], [`Outcome`], [`Fault`], [`Failure`], and
//!   [`DaemonHealth`].
//! - [`codec`]: sans-IO [`FrameCodec`], [`NdjsonCodec`], and
//!   [`LengthPrefixedCodec`].
//! - [`buffer`]: non-blocking [`FrameBuffer`] with cap enforcement and buffer
//!   shrinking.
//! - [`stream`]: 64 KiB buffered blocking [`FrameStream`] and split
//!   [`FrameWriter`].
//! - [`limits`]: [`Limits`] and [`Lifecycle`] configuration structs.
//!
//! ## Cargo features
#![doc = document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

use document_features::document_features;

pub mod buffer;
pub mod codec;
pub mod envelope;
pub mod limits;
pub mod stream;
pub mod version;

pub use buffer::{FlushOutcome, FrameBuffer, ReadOutcome};
pub use codec::{CodecError, DecodeStep, FrameCodec, LengthPrefixedCodec, NdjsonCodec};
pub use envelope::{
    DaemonHealth, Failure, Fault, Hello, HelloReply, Outcome, Refusal, RpcRequest, RpcResponse,
};
pub use limits::{Lifecycle, Limits};
pub use stream::{FrameIoError, FrameStream, FrameWriter};
pub use version::{InvalidRangeError, Negotiation, Protocol, ProtocolRange};
