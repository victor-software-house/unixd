//! Per-user Unix-socket daemon runtime.
//!
//! `unixd` is synchronous by default and requires no async runtime. A single
//! `rustix::event::poll` thread multiplexes the listening socket, a wakeup
//! pipe, `SIGINT`/`SIGTERM`, and every accepted client connection:
//!
//! - **Persistent bidirectional sessions ([`Mux`], [`SessionHandler`],
//!   [`HubHandle`]):** long-lived NDJSON connections with an explicit
//!   [`Hello`]/[`HelloReply`] protocol handshake, bounded per-client outbound
//!   queues, slow-client eviction, coalesced updates, idle exit with OS
//!   allocator reclamation, and bounded drain.
//! - **One-shot RPC ([`RpcServer`], [`RpcClient`], [`RpcHandler`]):** one
//!   bounded request and response per connection dispatched onto a fixed worker
//!   pool, paired with synchronous [`SingleFlight`] deduplication.
//! - **Unified startup ([`ListenerSource`], [`Connector`], [`AutoStart`]):**
//!   supports both service-manager socket activation on stdin (`launchd` and
//!   `systemd --user`) and hardened self-spawn behind verified `(dev, ino)`
//!   `flock` locks and atomic `0600` socket creation.
//! - **Reconnecting clients ([`ReconnectingLink`]):** event-driven client links
//!   with exponential backoff and zero idle polling.
//!
//! Every accepted peer is verified for the same effective UID before any byte
//! is read, and every frame is capped before buffering.
//!
//! Optional features:
//!
//! - `service`: [`service::install`] and [`service::uninstall`] for `launchd`
//!   and `systemd --user` units.
//! - `secrets`: [`SecretStore`] for in-memory zeroized secrets with
//!   `RLIMIT_CORE = 0` and Linux `PR_SET_DUMPABLE = 0`.
//! - `tokio`: [`async_rpc`] for async RPC handlers and [`AsyncSingleFlight`].

#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
pub mod async_rpc;
mod client;
mod frame;
mod limits;
mod platform;
mod rpc;
#[cfg(feature = "secrets")]
mod secrets;
mod server;
#[cfg(feature = "service")]
#[cfg_attr(docsrs, doc(cfg(feature = "service")))]
pub mod service;
mod wire;

#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
pub use async_rpc::{AsyncRpcHandler, AsyncSingleFlight, serve_async, serve_listener_async};
pub use client::{
    AutoStart, ConnectError, ConnectOutcome, Connector, LinkConfig, LinkEvent, LinkHandle,
    ReconnectingLink, SessionClient,
};
pub use limits::{Lifecycle, Limits, Shutdown};
pub use platform::lock::{InstanceLock, LockError, StartLock};
pub use platform::memory::reclaim as reclaim_memory;
pub use platform::sys::{harden_process, raise_nofile_limit};
pub use rpc::{Failure, FlightError, RpcClient, RpcError, RpcHandler, RpcServer, SingleFlight};
#[cfg(feature = "secrets")]
#[cfg_attr(docsrs, doc(cfg(feature = "secrets")))]
pub use secrecy::SecretBox;
#[cfg(feature = "secrets")]
#[cfg_attr(docsrs, doc(cfg(feature = "secrets")))]
pub use secrecy::zeroize::Zeroize;
#[cfg(feature = "secrets")]
#[cfg_attr(docsrs, doc(cfg(feature = "secrets")))]
pub use secrets::{SecretLimits, SecretStore};
pub use server::{
    BoundListener, ClientId, HubHandle, ListenerSource, Mux, Refuse, SessionHandler, StartupError,
};
pub use wire::{Fault, Hello, HelloReply, Outcome, Protocol, RpcRequest, RpcResponse};
