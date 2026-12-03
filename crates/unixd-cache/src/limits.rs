use std::time::Duration;

use serde::{Deserialize, Deserializer, de};

use crate::Error;

/// Size and age bounds. A write that takes the cache over a hard cap prunes
/// it down to the targets, least recently used first. A target above its hard
/// cap acts as the hard cap.
///
/// It deserializes from a consumer's config: every field is optional and
/// defaults as below, durations read like `30d`, `24h`, `10m`, or `0s`, and an
/// unknown field is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// An entry larger than this is returned to the caller but not stored.
    /// After a lower value, a larger entry reads as a miss, and prune removes
    /// it as expired.
    pub max_entry_bytes: u64,
    /// Entry count that triggers a prune.
    pub hard_entries: u64,
    /// Total bytes that trigger a prune.
    pub hard_bytes: u64,
    /// Entry count a prune reduces to.
    pub target_entries: u64,
    /// Total bytes a prune reduces to.
    pub target_bytes: u64,
    /// A prune removes an entry not read or written for this long, even
    /// unexpired.
    #[serde(deserialize_with = "deserialize_duration")]
    pub unused_after: Duration,
    /// A write prunes when the last prune is older than this, even under the
    /// caps.
    #[serde(deserialize_with = "deserialize_duration")]
    pub sweep_every: Duration,
    /// A hit records its use at most this often, so most reads write nothing.
    #[serde(deserialize_with = "deserialize_duration")]
    pub touch_after: Duration,
}

impl Default for Limits {
    /// 8 MiB per entry, and 10,000 entries or 256 MiB before pruning to 8,000
    /// entries and 200 MiB. Entries unused for 30 days go at the next daily
    /// sweep; a hit records its use at most hourly.
    fn default() -> Self {
        Self {
            max_entry_bytes: 8 * 1024 * 1024,
            hard_entries: 10_000,
            hard_bytes: 256 * 1024 * 1024,
            target_entries: 8_000,
            target_bytes: 200 * 1024 * 1024,
            unused_after: Duration::from_hours(30 * 24),
            sweep_every: Duration::from_hours(24),
            touch_after: Duration::from_hours(1),
        }
    }
}

/// Pruning that followed a write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Maintenance {
    /// The cache was within its hard caps and no sweep was due.
    NotNeeded,
    /// The write crossed a hard cap or a sweep was due, and the cache was
    /// pruned.
    Pruned(Prune),
    /// The cache needs pruning but it failed. The write itself succeeded, and
    /// the next write over a cap retries.
    ///
    /// [`Error::Lock`] means another prune, or a [`crate::Cache::clear`], was
    /// running.
    Deferred(Error),
}

/// What a prune removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prune {
    /// Entries before the prune.
    pub before_entries: u64,
    /// Bytes before the prune.
    pub before_bytes: u64,
    /// Entries after the prune.
    pub after_entries: u64,
    /// Bytes after the prune.
    pub after_bytes: u64,
    /// Entries removed because they were expired or invalid.
    pub expired_removed: u64,
    /// Unexpired entries removed because they were unused for
    /// [`Limits::unused_after`].
    pub unused_removed: u64,
    /// Entries removed, least recently used first, to reach the targets.
    pub capacity_removed: u64,
    /// Temporary files left by writers that died mid-write.
    pub temporary_removed: u64,
    /// Lock files that no process held, such as those of a process that died.
    pub locks_removed: u64,
}

/// Entry count and total bytes on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Entry files.
    pub entries: u64,
    /// Their total size.
    pub bytes: u64,
}

impl Usage {
    pub(crate) fn remove(&mut self, bytes: u64) {
        self.entries = self.entries.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}

/// Deserializes a non-negative human-friendly duration string such as `30d`,
/// `24h`, `10m`, `5s`, `500ms`, `1h30m`, or `0s`.
fn deserialize_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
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
