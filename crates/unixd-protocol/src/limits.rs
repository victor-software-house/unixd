//! Configuration structs for framing caps, queues, timeouts, concurrency, and
//! daemon lifecycle.

use std::time::Duration;

use serde::Deserialize;

/// Bounds on connections, framing, queues, timeouts, and RPC concurrency.
///
/// Deserializes from a consumer's config: every field is optional and defaults
/// as documented below, durations accept friendly strings (`10s`, `1m`,
/// `500ms`, `0s`), and unknown fields fail deserialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Largest frame in either direction (newline included for NDJSON). 16 MiB.
    pub max_frame_bytes: usize,
    /// Maximum per-connection read or write buffer capacity retained after
    /// draining to empty. 32 KiB.
    pub retained_buffer_bytes: usize,
    /// Maximum outbound frames queued per connected session client before the
    /// daemon drops that client as too slow. 64 frames.
    pub client_queue: usize,
    /// Deadline for a newly accepted client to complete its handshake. 5 s;
    /// `0s` disables.
    #[serde(deserialize_with = "unixd_os::duration::deserialize")]
    pub handshake_timeout: Duration,
    /// Deadline for reading one RPC request frame. 10 s; `0s` disables.
    #[serde(deserialize_with = "unixd_os::duration::deserialize")]
    pub read_timeout: Duration,
    /// Deadline for writing one RPC response frame. 10 s; `0s` disables.
    #[serde(deserialize_with = "unixd_os::duration::deserialize")]
    pub write_timeout: Duration,
    /// Worker threads for synchronous one-shot RPC servers. 4 workers.
    pub rpc_workers: usize,
    /// Maximum concurrent in-flight RPC connections for async servers (and
    /// queued connections for sync servers). 64 connections.
    pub max_concurrent_rpc: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame_bytes: 16 * 1024 * 1024,
            retained_buffer_bytes: 32 * 1024,
            client_queue: 64,
            handshake_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            rpc_workers: 4,
            max_concurrent_rpc: 64,
        }
    }
}

/// When a daemon drains, exits idle, and reclaims freed heap pages.
///
/// Embeds in a consumer's config beside [`Limits`], with durations such as
/// `10m`, `5s`, or `0s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lifecycle {
    /// Exit after this long with zero active clients or requests. 10 minutes;
    /// `0s` disables idle exit.
    #[serde(deserialize_with = "unixd_os::duration::deserialize")]
    pub idle_timeout: Duration,
    /// Hard deadline for draining open connections and flushing queued replies
    /// once shutdown starts. 5 seconds.
    #[serde(deserialize_with = "unixd_os::duration::deserialize")]
    pub drain_timeout: Duration,
    /// Ask the platform allocator to return freed pages to the OS when the
    /// daemon enters an idle state. `true` by default.
    pub reclaim_on_idle: bool,
    /// Register kernel memory-pressure notifications (macOS
    /// `EVFILT_MEMORYSTATUS`) and reclaim freed heap pages on warn or critical
    /// pressure. `true` by default; setting `false` skips pressure
    /// registration.
    pub reclaim_on_pressure: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_mins(10),
            drain_timeout: Duration::from_secs(5),
            reclaim_on_idle: true,
            reclaim_on_pressure: true,
        }
    }
}
