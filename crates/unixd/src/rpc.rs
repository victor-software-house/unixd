//! Synchronous one-shot RPC client, server, and single-flight deduplication.

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "rpc")]
mod server;
#[cfg(feature = "rpc")]
mod single_flight;

#[cfg(feature = "client")]
pub use client::{RpcClient, RpcError};
#[cfg(feature = "rpc")]
pub use server::{RpcHandler, RpcServer};
#[cfg(feature = "rpc")]
pub use single_flight::{FlightError, SingleFlight};
