//! Tokio async Unix-socket RPC server, native async RPC client, lock-safe
//! [`AsyncSingleFlight`], and [`AsyncFrameStream`].
//!
//! `unixd-tokio` is the sole crate in the `unixd` workspace that depends on
//! `tokio` and `tokio-util`, keeping all other crates completely runtime-free.
//!
//! ## Quick start
//!
//! ```no_run
//! use std::os::unix::net::UnixListener;
//!
//! use unixd_os::shutdown::Shutdown;
//! use unixd_protocol::{Failure, Lifecycle, Limits, Protocol};
//! use unixd_tokio::{AsyncRpcHandler, AsyncRpcServer};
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
//! impl AsyncRpcHandler for Echo {
//!     type Request = String;
//!     type Response = String;
//!     type Error = Never;
//!
//!     async fn handle(&self, request: String) -> Result<String, Never> {
//!         Ok(request)
//!     }
//! }
//!
//! # async fn demo(listener: UnixListener) -> Result<(), std::io::Error> {
//! let server = AsyncRpcServer::new(Echo, Protocol::new(1), Limits::default());
//! server
//!     .serve_std(listener, Lifecycle::default(), &Shutdown::new())
//!     .await
//! # }
//! ```
//!
//! ## Cargo features
#![doc = document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

use document_features::document_features;

pub mod client;
pub mod server;
pub mod single_flight;
pub mod stream;

pub use client::{AsyncRpcClient, AsyncRpcError};
pub use server::{AsyncRpcHandler, AsyncRpcServer};
pub use single_flight::{AsyncFlightError, AsyncSingleFlight};
pub use stream::AsyncFrameStream;
