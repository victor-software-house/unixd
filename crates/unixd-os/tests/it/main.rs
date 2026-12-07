//! Single integration test binary for `unixd-os`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

mod activation;
mod common;
mod events;
mod os;
