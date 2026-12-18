//! Integration tests for `unixd-cache`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

mod blobs;
mod cache;
mod common;
mod maintenance;
