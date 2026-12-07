//! Single integration test binary for `unixd`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

mod common;
mod mux;
mod rpc;
mod single_flight;
mod startup;
