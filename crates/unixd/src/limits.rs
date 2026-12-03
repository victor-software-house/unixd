use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Deserializer, de};

/// Bounds on connections, framing, and queues.
///
/// Deserializes from a consumer's config: every field is optional and defaults
/// as below, durations accept friendly units (`10s`, `1m`, `500ms`, `0s`), and
/// an unknown field is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Largest NDJSON frame in either direction, newline included. 16 MiB.
    pub max_frame_bytes: usize,
    /// Maximum per-connection read or write buffer capacity retained after
    /// draining to empty. 32 KiB.
    pub retained_buffer_bytes: usize,
    /// Maximum outbound frames queued per connected client before the server
    /// drops that client as too slow. 64 frames.
    pub client_queue: usize,
    /// Deadline for a newly accepted client to complete its handshake. 5 s;
    /// `0s` disables.
    #[serde(deserialize_with = "deserialize_duration")]
    pub handshake_timeout: Duration,
    /// Deadline for reading one blocking frame in RPC mode. 10 s.
    #[serde(deserialize_with = "deserialize_duration")]
    pub read_timeout: Duration,
    /// Deadline for writing one blocking frame in RPC mode. 10 s.
    #[serde(deserialize_with = "deserialize_duration")]
    pub write_timeout: Duration,
    /// Maximum concurrent worker threads for [`crate::RpcServer`]. 4 workers.
    pub rpc_workers: usize,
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
        }
    }
}

/// When a daemon drains, exits idle, and reclaims heap pages.
///
/// Embeds in a consumer's config next to [`Limits`], with durations like `10m`,
/// `5s`, or `0s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lifecycle {
    /// Exit after this long with zero connected clients. 10 minutes; `0s`
    /// disables idle exit.
    #[serde(deserialize_with = "deserialize_duration")]
    pub idle_timeout: Duration,
    /// Hard deadline for draining open connections and flushing queued replies
    /// once shutdown begins. 5 seconds.
    #[serde(deserialize_with = "deserialize_duration")]
    pub drain_timeout: Duration,
    /// Ask the platform allocator to return freed pages to the OS whenever the
    /// daemon enters an idle state. `true` by default.
    pub reclaim_on_idle: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_mins(10),
            drain_timeout: Duration::from_secs(5),
            reclaim_on_idle: true,
        }
    }
}

/// Requests a graceful drain from outside or inside a handler.
///
/// Any [`crate::Mux`] or [`crate::RpcServer`] attached to this handle is woken
/// immediately through its non-blocking wake pipe with zero polling.
#[derive(Clone, Debug, Default)]
pub struct Shutdown {
    inner: Arc<ShutdownInner>,
}

#[derive(Debug, Default)]
struct ShutdownInner {
    requested: AtomicBool,
    wakers: Mutex<Vec<UnixStream>>,
}

impl Shutdown {
    /// Creates an untriggered shutdown handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals every attached daemon to begin draining immediately.
    pub fn request(&self) {
        self.inner.requested.store(true, Ordering::Release);
        let mut wakers = self
            .inner
            .wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for stream in wakers.iter_mut() {
            let _ = stream.write(&[1_u8]);
        }
    }

    /// Returns whether shutdown has been requested.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.inner.requested.load(Ordering::Acquire)
    }

    /// Registers a non-blocking wake writer that receives one byte as soon as
    /// [`Shutdown::request`] fires (or immediately if already requested).
    pub(crate) fn register_waker(&self, mut waker: UnixStream) {
        if self.is_requested() {
            let _ = waker.write(&[1_u8]);
            return;
        }
        let mut wakers = self
            .inner
            .wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.is_requested() {
            let _ = waker.write(&[1_u8]);
        } else {
            wakers.push(waker);
        }
    }
}

/// Deserializes a non-negative human-friendly duration string such as `10m`,
/// `5s`, `2h`, `30d`, `500ms`, `1h30m`, or `0s`.
pub(crate) fn deserialize_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    parse_duration(&text).map_err(de::Error::custom)
}

fn parse_duration(input: &str) -> Result<Duration, String> {
    let mut rest = input.trim();
    if rest.is_empty() {
        return Err("duration must not be empty".to_owned());
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|ch: char| !ch.is_ascii_digit())
            .ok_or_else(|| "duration value is missing a unit".to_owned())?;
        if digits_end == 0 {
            return Err("expected a non-negative integer in duration".to_owned());
        }
        let amount: u64 = rest[..digits_end]
            .parse()
            .map_err(|error| format!("invalid duration number: {error}"))?;
        rest = &rest[digits_end..];
        let unit_end = rest
            .find(|ch: char| !ch.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        rest = rest[unit_end..].trim_start();
        let part = match unit {
            "ns" => Duration::from_nanos(amount),
            "us" => Duration::from_micros(amount),
            "ms" => Duration::from_millis(amount),
            "s" => Duration::from_secs(amount),
            "m" => Duration::from_secs(
                amount
                    .checked_mul(60)
                    .ok_or_else(|| "duration overflow".to_owned())?,
            ),
            "h" => Duration::from_secs(
                amount
                    .checked_mul(3_600)
                    .ok_or_else(|| "duration overflow".to_owned())?,
            ),
            "d" => Duration::from_secs(
                amount
                    .checked_mul(86_400)
                    .ok_or_else(|| "duration overflow".to_owned())?,
            ),
            _ => {
                return Err("unknown duration unit; expected d, h, m, s, ms, us, or ns".to_owned());
            }
        };
        total = total
            .checked_add(part)
            .ok_or_else(|| "duration overflow".to_owned())?;
    }
    Ok(total)
}
