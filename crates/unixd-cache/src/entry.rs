use std::{
    borrow::Cow,
    fs::File,
    io::{BufRead as _, BufReader, Read as _},
    path::Path,
};

use bok::With;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use unixd_os::clock::duration_to_millis;

use crate::{Key, Maintenance, Policy, Source, blob::codec::Encoding, key::FORMAT};

/// Maximum metadata file size accepted for a blob entry sidecar.
pub(crate) const BLOB_ENTRY_MAX_BYTES: u64 = 16 * 1024;

/// Optional HTTP validator and media type stored alongside a cache entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, With)]
pub struct Validator {
    /// Upstream `ETag` sent back via `If-None-Match`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Upstream `Last-Modified` timestamp sent back via `If-Modified-Since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// Upstream `Content-Type` used for MIME checks and client framing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

impl Validator {
    /// Creates an empty validator with all fields unset.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            etag: None,
            last_modified: None,
            content_type: None,
        }
    }

    /// Returns `true` when every validator field is `None`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none() && self.content_type.is_none()
    }
}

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

/// A stored JSON value paired with its optional HTTP [`Validator`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validated<T> {
    /// The decoded response value.
    pub value: T,
    /// Validator metadata saved on the entry, if any.
    pub validator: Option<Validator>,
}

/// The result of a store or revalidation.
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
        /// The serialized or uncompressed size.
        bytes: u64,
    },
}

/// Content-addressed blob pointer saved in metadata entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BlobRef {
    pub(crate) sha256: String,
    #[serde(default)]
    pub(crate) encoding: Encoding,
    pub(crate) uncompressed_bytes: u64,
    pub(crate) stored_bytes: u64,
}

impl BlobRef {
    pub(crate) fn valid(&self) -> bool {
        let hex_ok = self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let len_ok = match self.encoding {
            Encoding::Identity => self.stored_bytes == self.uncompressed_bytes,
            Encoding::Lz4 => self.stored_bytes > 0,
        };
        hex_ok && len_ok
    }

    pub(crate) fn file_name(&self) -> String {
        format!("{}.{}", self.sha256, self.encoding.extension())
    }
}

/// Shared serialized metadata header for JSON and blob entries.
#[derive(Serialize)]
pub(crate) struct WrittenMeta<'a> {
    pub(crate) format: u8,
    pub(crate) schema: u32,
    pub(crate) namespace: &'a str,
    pub(crate) digest: &'a str,
    pub(crate) stored_at_ms: u64,
    pub(crate) fresh_until_ms: u64,
    pub(crate) stale_until_ms: u64,
    pub(crate) source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) validator: Option<Validator>,
}

impl<'a> WrittenMeta<'a> {
    pub(crate) fn new(
        schema: u32,
        key: &'a Key,
        now: u64,
        policy: Policy,
        validator: Option<Validator>,
    ) -> Self {
        let fresh_until_ms = now.saturating_add(duration_to_millis(policy.fresh));
        let namespace = key.namespace();
        let digest = key.digest();
        Self {
            format: FORMAT,
            schema,
            namespace,
            digest,
            stored_at_ms: now,
            fresh_until_ms,
            stale_until_ms: fresh_until_ms
                .saturating_add(duration_to_millis(policy.stale_if_error)),
            source: policy.source,
            validator: validator.filter(|val| !val.is_empty()),
        }
    }
}

/// JSON entry as written. The value is borrowed, so storing never clones it.
#[derive(Serialize)]
pub(crate) struct Written<'a, T: ?Sized> {
    #[serde(flatten)]
    pub(crate) meta: WrittenMeta<'a>,
    pub(crate) value: &'a T,
}

/// Blob sidecar entry as written into `entries/<digest>.json`.
#[derive(Serialize)]
pub(crate) struct WrittenBlob<'a> {
    #[serde(flatten)]
    pub(crate) meta: WrittenMeta<'a>,
    pub(crate) blob: &'a BlobRef,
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
    #[serde(default)]
    pub(crate) validator: Option<Validator>,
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

/// Metadata entry referencing a content-addressed blob under `blobs/`.
#[derive(Deserialize)]
pub(crate) struct RawBlobEntry<'a> {
    pub(crate) format: u8,
    pub(crate) schema: u32,
    #[serde(borrow)]
    pub(crate) namespace: Cow<'a, str>,
    pub(crate) digest: &'a str,
    pub(crate) stored_at_ms: u64,
    pub(crate) fresh_until_ms: u64,
    pub(crate) stale_until_ms: u64,
    pub(crate) source: Source,
    #[serde(default)]
    pub(crate) validator: Option<Validator>,
    pub(crate) blob: BlobRef,
}

impl RawBlobEntry<'_> {
    pub(crate) fn consistent(&self) -> bool {
        self.format == FORMAT
            && self.stored_at_ms <= self.fresh_until_ms
            && self.fresh_until_ms <= self.stale_until_ms
            && self.blob.valid()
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
    #[serde(default)]
    pub(crate) blob: Option<BlobRef>,
}

impl Header {
    pub(crate) fn consistent(&self) -> bool {
        self.format == FORMAT
            && self.stored_at_ms <= self.fresh_until_ms
            && self.fresh_until_ms <= self.stale_until_ms
            && self.blob.as_ref().is_none_or(BlobRef::valid)
    }
}

/// Reads up to the `value` key for JSON entries, or the complete small
/// metadata object for blob sidecar entries.
pub(crate) fn read_header(path: &Path, limit: u64) -> Option<Header> {
    const VALUE_KEY: &[u8] = br#","value":"#;
    let mut reader = BufReader::new(File::open(path).ok()?.take(limit));
    let mut prefix = Vec::new();
    loop {
        let chunk = reader.fill_buf().ok()?;
        if chunk.is_empty() {
            let max_blob = usize::try_from(BLOB_ENTRY_MAX_BYTES).unwrap_or(usize::MAX);
            if prefix.len() > max_blob {
                return None;
            }
            let header: Header = serde_json::from_slice(&prefix).ok()?;
            return header.blob.is_some().then_some(header);
        }
        let read = chunk.len();
        let start = prefix.len().saturating_sub(VALUE_KEY.len() - 1);
        prefix.extend_from_slice(chunk);
        reader.consume(read);
        if let Some(end) = prefix.get(start..).and_then(|tail| {
            tail.windows(VALUE_KEY.len())
                .position(|window| window == VALUE_KEY)
        }) {
            prefix.truncate(start + end);
            prefix.push(b'}');
            return serde_json::from_slice(&prefix).ok();
        }
    }
}
