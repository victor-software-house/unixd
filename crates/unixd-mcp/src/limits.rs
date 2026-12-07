//! Configurable HTTP/1.1, router, and bridge size and phase-deadline limits.

use std::time::Duration;

/// Default maximum HTTP header block size (16 KiB).
pub const DEFAULT_MAX_HEADER_BYTES: usize = 16 * 1024;
/// Default maximum HTTP header lines per request or response (64).
pub const DEFAULT_MAX_HEADER_COUNT: usize = 64;
/// Default maximum HTTP message body size (16 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Default phase deadline for reading the HTTP request or response head (5 s).
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
/// Default phase deadline for reading the HTTP message body (30 s).
pub const DEFAULT_BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Default write deadline applied per write phase (10 s).
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default idle shutdown timeout when no sessions or connections are active
/// (10 minutes).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(10);
/// Default graceful drain deadline on shutdown or bridge EOF (10 s).
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Default concurrent connection cap on a server or router (64).
pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Size and phase-deadline limits shared by [`crate::McpUdsServer`],
/// [`crate::McpRouter`], and [`crate::BridgeConfig`].
///
/// Every limit has a measured default, a public builder override, and an
/// explicit disable path (`0` for byte/count caps, [`Duration::ZERO`] for
/// timeouts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpLimits {
    /// Maximum bytes allowed in the HTTP start line and header block (`0`
    /// disables the cap).
    pub max_header_bytes: usize,
    /// Maximum header lines allowed per HTTP message (`0` disables the cap).
    pub max_header_count: usize,
    /// Maximum bytes allowed in one HTTP request or response body (`0`
    /// disables the cap).
    pub max_body_bytes: usize,
    /// Deadline for reading HTTP headers ([`Duration::ZERO`] disables).
    pub header_timeout: Duration,
    /// Deadline for reading an HTTP body ([`Duration::ZERO`] disables).
    pub body_timeout: Duration,
    /// Deadline refreshed per write call ([`Duration::ZERO`] disables).
    pub write_timeout: Duration,
    /// Idle exit timeout when zero requests are active ([`Duration::ZERO`]
    /// disables idle exit).
    pub idle_timeout: Duration,
    /// Graceful drain deadline on shutdown or bridge EOF ([`Duration::ZERO`]
    /// disables waiting).
    pub drain_timeout: Duration,
    /// Maximum concurrent connections accepted at once (`0` disables the cap).
    pub max_concurrent_connections: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpLimits {
    /// Measured defaults: 16 KiB header cap, 64 headers, 16 MiB body cap, 5 s
    /// header timeout, 30 s body timeout, 10 s write timeout, 10 m idle
    /// timeout, 10 s drain timeout, 64 concurrent connections.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            max_header_count: DEFAULT_MAX_HEADER_COUNT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            body_timeout: DEFAULT_BODY_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
        }
    }

    /// Overrides [`Self::max_header_bytes`] (`0` disables the cap).
    #[must_use]
    pub const fn with_max_header_bytes(mut self, bytes: usize) -> Self {
        self.max_header_bytes = bytes;
        self
    }

    /// Overrides [`Self::max_header_count`] (`0` disables the cap).
    #[must_use]
    pub const fn with_max_header_count(mut self, count: usize) -> Self {
        self.max_header_count = count;
        self
    }

    /// Overrides [`Self::max_body_bytes`] (`0` disables the cap).
    #[must_use]
    pub const fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    /// Overrides [`Self::header_timeout`] ([`Duration::ZERO`] disables).
    #[must_use]
    pub const fn with_header_timeout(mut self, timeout: Duration) -> Self {
        self.header_timeout = timeout;
        self
    }

    /// Overrides [`Self::body_timeout`] ([`Duration::ZERO`] disables).
    #[must_use]
    pub const fn with_body_timeout(mut self, timeout: Duration) -> Self {
        self.body_timeout = timeout;
        self
    }

    /// Overrides [`Self::write_timeout`] ([`Duration::ZERO`] disables).
    #[must_use]
    pub const fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Overrides [`Self::idle_timeout`] ([`Duration::ZERO`] disables idle
    /// exit).
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Overrides [`Self::drain_timeout`] ([`Duration::ZERO`] disables waiting
    /// on drain).
    #[must_use]
    pub const fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Overrides [`Self::max_concurrent_connections`] (`0` disables the cap).
    #[must_use]
    pub const fn with_max_concurrent_connections(mut self, max: usize) -> Self {
        self.max_concurrent_connections = max;
        self
    }
}
