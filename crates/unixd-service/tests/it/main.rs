//! Single integration test binary for `unixd-service`.

#![expect(
    clippy::unwrap_used,
    reason = "integration tests unwrap fixture setup directly"
)]

mod handoff;
mod service;
