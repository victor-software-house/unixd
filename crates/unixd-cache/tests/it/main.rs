//! Integration tests for `unixd-cache`.

#![expect(
    clippy::unwrap_used,
    reason = "integration test helpers panic on setup failure like tests do"
)]

mod blobs;
mod blobs_gc;
mod cache;
mod common;
mod maintenance;
