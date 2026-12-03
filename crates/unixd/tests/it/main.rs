//! Single integration test binary for `unixd`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

#[cfg(feature = "tokio")]
mod async_rpc;
mod mux;
mod rpc;
#[cfg(feature = "secrets")]
mod secrets;
#[cfg(feature = "service")]
mod service;
mod single_flight;
mod startup;
