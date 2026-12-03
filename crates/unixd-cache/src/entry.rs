use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::key::FORMAT;
use crate::{Maintenance, Source};

/// The result of reading a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup<T> {
    /// Nothing usable is stored.
    Miss,
    /// Stored and inside its fresh horizon: serve it without asking upstream.
    Fresh(Cached<T>),
    /// Past its fresh horizon but inside its stale horizon: ask upstream, and
    /// serve this only if the upstream [`Failure`](crate::Failure)
    /// [serves stale](crate::Failure::serves_stale).
    Stale(Cached<T>),
}

/// A stored value and when it was stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached<T> {
    /// The stored value.
    pub value: T,
    /// When it was stored, in milliseconds since the Unix epoch.
    pub stored_at_ms: u64,
    /// Milliseconds since it was stored.
    pub age_ms: u64,
    /// Where its horizons came from.
    pub source: Source,
}

/// The result of a store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stored {
    /// The entry was written.
    Written {
        /// Whether the write crossed a hard cap, and how the prune went.
        maintenance: Maintenance,
    },
    /// The entry exceeded
    /// [`Limits::max_entry_bytes`](crate::Limits::max_entry_bytes) and was not
    /// written.
    TooLarge {
        /// The serialized size.
        bytes: u64,
    },
}

/// The entry as written. The value is borrowed, so storing never clones it.
#[derive(Serialize)]
pub(crate) struct Written<'a, T: ?Sized> {
    pub(crate) format: u8,
    pub(crate) schema: u32,
    pub(crate) namespace: &'a str,
    pub(crate) digest: &'a str,
    pub(crate) stored_at_ms: u64,
    pub(crate) fresh_until_ms: u64,
    pub(crate) stale_until_ms: u64,
    pub(crate) source: Source,
    pub(crate) value: &'a T,
}

/// Single-pass entry view borrowing metadata and raw JSON payload so lookup
/// validates schema, digest, namespace, and expiry before decoding `T`.
#[derive(Deserialize)]
pub(crate) struct RawEntry<'a> {
    pub(crate) format: u8,
    pub(crate) schema: u32,
    #[serde(borrow)]
    pub(crate) namespace: Cow<'a, str>,
    pub(crate) digest: &'a str,
    pub(crate) stored_at_ms: u64,
    pub(crate) fresh_until_ms: u64,
    pub(crate) stale_until_ms: u64,
    pub(crate) source: Source,
    #[serde(borrow)]
    pub(crate) value: &'a RawValue,
}

impl RawEntry<'_> {
    pub(crate) fn consistent(&self) -> bool {
        self.format == FORMAT
            && self.stored_at_ms <= self.fresh_until_ms
            && self.fresh_until_ms <= self.stale_until_ms
    }
}

/// Metadata-only header used by [`read_header`] during prune without reading
/// large payloads into memory.
#[derive(Deserialize)]
pub(crate) struct Header {
    pub(crate) format: u8,
    pub(crate) digest: String,
    pub(crate) stored_at_ms: u64,
    pub(crate) fresh_until_ms: u64,
    pub(crate) stale_until_ms: u64,
}

impl Header {
    pub(crate) fn consistent(&self) -> bool {
        self.format == FORMAT
            && self.stored_at_ms <= self.fresh_until_ms
            && self.fresh_until_ms <= self.stale_until_ms
    }
}

/// Reads up to the `value` key and no further. [`Written`] serializes `value`
/// last, and a quote inside a string is escaped, so the first `,"value":` is
/// the key. A corrupt value is left for
/// [`KeyLock::lookup`](crate::KeyLock::lookup) to find. It reads at most
/// `limit` bytes, the most a stored entry can hold.
pub(crate) fn read_header(path: &Path, limit: u64) -> Option<Header> {
    const VALUE_KEY: &[u8] = br#","value":"#;
    let mut reader = BufReader::new(File::open(path).ok()?.take(limit));
    let mut prefix = Vec::new();
    loop {
        let chunk = reader.fill_buf().ok()?;
        if chunk.is_empty() {
            return None;
        }
        let read = chunk.len();
        let start = prefix.len().saturating_sub(VALUE_KEY.len() - 1);
        prefix.extend_from_slice(chunk);
        reader.consume(read);
        if let Some(end) = prefix[start..]
            .windows(VALUE_KEY.len())
            .position(|window| window == VALUE_KEY)
        {
            prefix.truncate(start + end);
            prefix.push(b'}');
            return serde_json::from_slice(&prefix).ok();
        }
    }
}
