//! Per-user Unix-socket daemon runtime and workspace facade.
//!
//! `unixd` is synchronous by default and requires no async runtime. Thin
//! clients can opt into `default-features = false, features = ["client"]` to
//! skip server loops entirely, while daemons turn on only the feature tiers
//! they use.
//!
//! ## Quick start
//!
//! ```no_run
//! use unixd::{
//!     Failure, Lifecycle, Limits, ListenerSource, Protocol, RpcHandler, RpcServer, Shutdown,
//! };
//!
//! struct Echo;
//!
//! #[derive(Debug)]
//! struct Never;
//!
//! impl std::fmt::Display for Never {
//!     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
//!         f.write_str("never")
//!     }
//! }
//!
//! impl Failure for Never {
//!     fn code(&self) -> &str {
//!         "never"
//!     }
//!     fn retryable(&self) -> bool {
//!         false
//!     }
//! }
//!
//! impl RpcHandler for Echo {
//!     type Request = String;
//!     type Response = String;
//!     type Error = Never;
//!
//!     fn handle(&self, request: String) -> Result<String, Never> {
//!         Ok(request)
//!     }
//! }
//!
//! let server = RpcServer::new(Echo, Protocol::new(1), Limits::default());
//! server.serve(
//!     ListenerSource::activated_named("Listener"),
//!     Lifecycle::default(),
//!     &Shutdown::new(),
//! )?;
//! # Ok::<(), unixd::StartupError>(())
//! ```
//!
//! ## Companion crates
//!
//! - [`os`] (`unixd-os`): `RuntimeDir`, `SocketKey`, private sockets and files,
//!   verified `(dev, ino)` locks, hardened `SpawnSpec`, process hardening,
//!   `Clock`, and `Shutdown`.
//! - [`protocol`] (`unixd-protocol`): `Protocol`, `ProtocolRange`,
//!   externally-tagged envelopes, pluggable `FrameCodec` (`NdjsonCodec`,
//!   `LengthPrefixedCodec`), 64 KiB `FrameStream`, and `Limits` / `Lifecycle`.
//! - `service` (`unixd-service`): `launchd` and `systemd --user` named socket
//!   activation, macOS `SMAppService` bundled agents, and dual-slot upgrades.
//! - `secrets` (`unixd-secrets`): zeroized `SecretStore` with epoch fencing.
//! - `cache` (`unixd-cache`): bounded on-disk stale-if-error cache.
//! - `mcp` (`unixd-mcp`): zero-Tokio Streamable HTTP MCP over Unix sockets,
//!   shared loopback router, and stateless stdio-to-UDS bridge.
//! - `tokio` (`unixd-tokio`): `Semaphore`-bounded `AsyncRpcServer`, native
//!   `AsyncRpcClient`, and lock-safe `AsyncSingleFlight`.
//!
//! ## Cargo features
#![doc = document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

use document_features::document_features;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
#[cfg(feature = "mux")]
#[cfg_attr(docsrs, doc(cfg(feature = "mux")))]
pub mod mux;
#[cfg(any(feature = "client", feature = "rpc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "client", feature = "rpc"))))]
pub mod rpc;
#[cfg(any(feature = "mux", feature = "rpc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "mux", feature = "rpc"))))]
pub mod startup;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use client::{
    AutoStart, ConnectError, ConnectOutcome, Connector, LinkConfig, LinkEvent, LinkHandle,
    ReconnectingLink, SessionClient,
};
#[cfg(feature = "mux")]
#[cfg_attr(docsrs, doc(cfg(feature = "mux")))]
pub use mux::{ClientId, HubHandle, Mux, SessionHandler};
#[cfg(feature = "rpc")]
#[cfg_attr(docsrs, doc(cfg(feature = "rpc")))]
pub use rpc::{FlightError, RpcHandler, RpcServer, SingleFlight};
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use rpc::{RpcClient, RpcError};
#[cfg(any(feature = "mux", feature = "rpc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "mux", feature = "rpc"))))]
pub use startup::{BoundListener, ListenerSource, ReadyNotify, StartupError};
#[cfg(feature = "cache")]
#[cfg_attr(docsrs, doc(cfg(feature = "cache")))]
#[doc(no_inline)]
pub use unixd_cache as cache;
#[cfg(feature = "mcp")]
#[cfg_attr(docsrs, doc(cfg(feature = "mcp")))]
#[doc(no_inline)]
pub use unixd_mcp as mcp;
#[doc(no_inline)]
pub use unixd_os as os;
#[doc(no_inline)]
pub use unixd_os::activation::{
    ActivatedSocket, ActivationError, DEFAULT_SOCKET_NAME, activate_named_socket,
    activate_named_sockets,
};
#[doc(no_inline)]
pub use unixd_os::activity::ActivityTransaction;
#[doc(no_inline)]
pub use unixd_os::events::{
    Event, EventKind, Interest, KernelSignal, MemoryPressureLevel, Poller, Readiness, Token,
    WatchId, WatchOptions,
};
#[doc(no_inline)]
pub use unixd_os::hardening::{deny_debugger_attach, harden_process, raise_nofile_limit};
#[doc(no_inline)]
pub use unixd_os::identity::{
    BinaryStatus, PeerAuthError, PeerIdentity, PeerPolicy, authorize_peer, check_process_binary,
    peer_identity,
};
#[doc(no_inline)]
pub use unixd_os::lock::{InstanceLock, LockError, StartLock};
#[doc(no_inline)]
pub use unixd_os::memory::reclaim as reclaim_memory;
#[doc(no_inline)]
pub use unixd_os::runtime::{RuntimeDir, RuntimeEnv, SocketKey};
#[doc(no_inline)]
pub use unixd_os::shutdown::Shutdown;
#[doc(no_inline)]
pub use unixd_protocol as protocol;
#[doc(no_inline)]
pub use unixd_protocol::{
    DaemonHealth, Failure, Fault, FrameCodec, Hello, HelloReply, LengthPrefixedCodec, Lifecycle,
    Limits, NdjsonCodec, Negotiation, Outcome, Protocol, ProtocolRange, Refusal, RpcRequest,
    RpcResponse,
};
#[cfg(feature = "secrets")]
#[cfg_attr(docsrs, doc(cfg(feature = "secrets")))]
#[doc(no_inline)]
pub use unixd_secrets as secrets;
#[cfg(feature = "secrets")]
#[cfg_attr(docsrs, doc(cfg(feature = "secrets")))]
#[doc(no_inline)]
pub use unixd_secrets::{
    CredentialsDir, Epoch, ExposeSecret, Keystore, KeystoreError, SecretBox, SecretLimits,
    SecretStore, Zeroize,
};
#[cfg(feature = "service")]
#[cfg_attr(docsrs, doc(cfg(feature = "service")))]
#[doc(no_inline)]
pub use unixd_service as service;
#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
#[doc(no_inline)]
pub use unixd_tokio as tokio;
#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
#[doc(no_inline)]
pub use unixd_tokio::{
    AsyncFlightError, AsyncFrameStream, AsyncRpcClient, AsyncRpcError, AsyncRpcHandler,
    AsyncRpcServer, AsyncSingleFlight,
};
