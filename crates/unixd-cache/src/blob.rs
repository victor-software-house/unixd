pub(crate) mod codec;

use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};

#[cfg(feature = "lz4")]
use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use unixd_os::clock::{duration_to_millis, system_time_from_ms};
use unixd_os::private::{
    ensure_private_dir, open_private_file, open_private_lock, read_private_file, sync_dir,
    sync_file_barrier, touch_nofollow, validate_private_dir,
};

use self::codec::{Compression, Encoding, PROBE_BYTES, decide_encoding};
use crate::entry::{BLOB_ENTRY_MAX_BYTES, BlobRef, RawBlobEntry, RawEntry, WrittenBlob};
use crate::key::{FORMAT, hex};
use crate::store::{
    BLOBS, BLOBS_LOCK, ENTRIES, Inner, ReadMode, TEMPORARY_SUFFIX, blob_path, discard, entry_path,
    modified_ms, write_atomic,
};
use crate::{Cached, Error, Key, Lookup, Policy, Validator};

/// Options controlling how a binary blob is stored via
/// [`KeyLock::store_bytes`](crate::KeyLock::store_bytes) or
/// [`KeyLock::store_reader`](crate::KeyLock::store_reader).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlobOptions {
    /// Optional HTTP validator and `Content-Type` saved alongside the blob.
    pub validator: Option<Validator>,
    /// On-disk compression strategy (`Compression::Auto` by default).
    pub compression: Compression,
    /// Optional lowercase or uppercase hex SHA-256 digest required to match the
    /// uncompressed payload.
    pub expected_sha256: Option<String>,
}

impl BlobOptions {
    /// Default options: no validator, [`Compression::Auto`], and no digest pin.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            validator: None,
            compression: Compression::Auto,
            expected_sha256: None,
        }
    }

    /// Attaches HTTP validator metadata (`ETag`, `Last-Modified`,
    /// `Content-Type`).
    #[must_use]
    pub fn with_validator(mut self, validator: Validator) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Sets the on-disk [`Compression`] policy for this write.
    #[must_use]
    pub const fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self
    }

    /// Pins the expected hex SHA-256 digest of the uncompressed stream.
    #[must_use]
    pub fn with_expected_sha256(mut self, sha256: impl Into<String>) -> Self {
        self.expected_sha256 = Some(sha256.into());
        self
    }
}

/// Metadata and accessors for a cached content-addressed binary blob returned
/// inside [`Lookup<Blob>`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    path: PathBuf,
    sha256: String,
    encoding: Encoding,
    uncompressed_bytes: u64,
    stored_bytes: u64,
    validator: Option<Validator>,
}

impl Blob {
    /// Lowercase hex SHA-256 digest of the uncompressed payload.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// On-disk storage encoding used for this blob.
    #[must_use]
    pub const fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Uncompressed payload size in bytes.
    #[must_use]
    pub const fn uncompressed_bytes(&self) -> u64 {
        self.uncompressed_bytes
    }

    /// Actual file size on disk inside `blobs/`, in bytes.
    #[must_use]
    pub const fn stored_bytes(&self) -> u64 {
        self.stored_bytes
    }

    /// Optional HTTP validator metadata stored with the key, if any.
    #[must_use]
    pub const fn validator(&self) -> Option<&Validator> {
        self.validator.as_ref()
    }

    /// Direct immutable blob path when stored uncompressed
    /// ([`Encoding::Identity`]), enabling zero-copy file streaming. Returns
    /// `None` when the blob is compressed on disk.
    #[must_use]
    pub fn raw_path(&self) -> Option<&Path> {
        matches!(self.encoding, Encoding::Identity).then_some(self.path.as_path())
    }

    /// Opens the blob for sequential reading, transparently decoding compressed
    /// entries when the matching feature is enabled.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedEncoding`] if the blob uses a codec feature disabled
    /// in this build, [`Error::NotFound`] if the blob was removed or replaced,
    /// [`Error::UnsafeRoot`] if ownership checks fail, and [`Error::Io`] on OS
    /// failure.
    pub fn open(&self) -> Result<BlobReader, Error> {
        let Some((file, _meta)) = open_private_file(&self.path, self.stored_bytes)? else {
            return Err(Error::NotFound);
        };
        match self.encoding {
            Encoding::Identity => Ok(BlobReader {
                inner: ReaderKind::Identity(file),
            }),
            Encoding::Lz4 => open_lz4(file),
        }
    }

    /// Reads the full uncompressed blob into an exact-capacity buffer.
    ///
    /// # Errors
    ///
    /// As [`Blob::open`], plus any read or decompression failure returned as
    /// [`Error::Io`].
    pub fn read_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut reader = self.open()?;
        let cap = usize::try_from(self.uncompressed_bytes).unwrap_or(0);
        let mut out = Vec::with_capacity(cap);
        let limit = self.uncompressed_bytes.saturating_add(1);
        reader
            .by_ref()
            .take(limit)
            .read_to_end(&mut out)
            .map_err(|error| Error::io(&error))?;
        if u64::try_from(out.len()).unwrap_or(u64::MAX) != self.uncompressed_bytes {
            return Err(Error::Io(ErrorKind::InvalidData));
        }
        Ok(out)
    }
}

/// Sequential reader over a cached [`Blob`], decoding transparently when
/// compressed.
#[derive(Debug)]
pub struct BlobReader {
    inner: ReaderKind,
}

#[derive(Debug)]
enum ReaderKind {
    Identity(File),
    #[cfg(feature = "lz4")]
    Lz4(Box<FrameDecoder<File>>),
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.inner {
            ReaderKind::Identity(file) => file.read(buf),
            #[cfg(feature = "lz4")]
            ReaderKind::Lz4(decoder) => decoder.read(buf),
        }
    }
}

#[cfg(feature = "lz4")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the non-lz4 branch that rejects compressed blobs with UnsupportedEncoding"
)]
fn open_lz4(file: File) -> Result<BlobReader, Error> {
    Ok(BlobReader {
        inner: ReaderKind::Lz4(Box::new(FrameDecoder::new(file))),
    })
}

#[cfg(not(feature = "lz4"))]
fn open_lz4(_file: File) -> Result<BlobReader, Error> {
    Err(Error::UnsupportedEncoding)
}

enum StagedWriter {
    Identity(BufWriter<NamedTempFile>),
    #[cfg(feature = "lz4")]
    Lz4(Box<FrameEncoder<NamedTempFile>>),
}

impl StagedWriter {
    fn new(temp: NamedTempFile, encoding: Encoding) -> Result<Self, Error> {
        match encoding {
            Encoding::Identity => Ok(Self::Identity(BufWriter::new(temp))),
            Encoding::Lz4 => new_lz4_writer(temp),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::Identity(writer) => writer.write_all(bytes).map_err(|error| Error::io(&error)),
            #[cfg(feature = "lz4")]
            Self::Lz4(encoder) => encoder.write_all(bytes).map_err(|error| Error::io(&error)),
        }
    }

    fn finish(self) -> Result<NamedTempFile, Error> {
        match self {
            Self::Identity(writer) => writer
                .into_inner()
                .map_err(|error| Error::io(error.error())),
            #[cfg(feature = "lz4")]
            #[expect(
                clippy::map_err_ignore,
                reason = "lz4 frame encoder error wraps either io or compression failure and Error::Encode carries no inner error"
            )]
            Self::Lz4(encoder) => encoder.finish().map_err(|_| Error::Encode),
        }
    }
}

#[cfg(feature = "lz4")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallback branch without lz4 enabled"
)]
fn new_lz4_writer(temp: NamedTempFile) -> Result<StagedWriter, Error> {
    Ok(StagedWriter::Lz4(Box::new(FrameEncoder::new(temp))))
}

#[cfg(not(feature = "lz4"))]
fn new_lz4_writer(_temp: NamedTempFile) -> Result<StagedWriter, Error> {
    Err(Error::UnsupportedEncoding)
}

pub(crate) fn store_blob_reader<R: Read>(
    inner: &Inner,
    key: &Key,
    mut reader: R,
    policy: Policy,
    options: BlobOptions,
) -> Result<Option<u64>, Error> {
    if inner.limits.max_entry_bytes == 0 {
        return Ok(Some(0));
    }
    let expected = options
        .expected_sha256
        .as_deref()
        .map(normalize_hex)
        .transpose()?;
    let (probe, reached_eof) = read_probe(&mut reader, inner.limits.max_entry_bytes)?;
    let probe_len = u64::try_from(probe.len()).unwrap_or(u64::MAX);
    if probe_len > inner.limits.max_entry_bytes {
        return Ok(Some(probe_len));
    }

    let content_type = options
        .validator
        .as_ref()
        .and_then(|val| val.content_type.as_deref());
    let known_len = reached_eof.then_some(probe.len());
    let encoding = decide_encoding(options.compression, content_type, &probe, known_len);

    let blobs = inner.root.join(BLOBS);
    ensure_private_dir(&blobs)?;
    let temp = tempfile::Builder::new()
        .prefix(&format!(".{}.", key.digest()))
        .suffix(TEMPORARY_SUFFIX)
        .tempfile_in(&blobs)
        .map_err(|error| Error::io(&error))?;

    let mut writer = StagedWriter::new(temp, encoding)?;
    let mut hasher = Sha256::new();
    let mut uncompressed_bytes = probe_len;
    if !probe.is_empty() {
        hasher.update(&probe);
        writer.write_all(&probe)?;
    }

    if !reached_eof
        && let Some(too_large) = stream_remaining(
            &mut reader,
            &mut hasher,
            &mut writer,
            &mut uncompressed_bytes,
            inner.limits.max_entry_bytes,
        )?
    {
        return Ok(Some(too_large));
    }

    let temp = writer.finish()?;
    let sha256 = hex(&hasher.finalize());
    if expected.as_deref().is_some_and(|want| want != sha256) {
        return Err(Error::DigestMismatch);
    }

    let stored_bytes = temp
        .as_file()
        .metadata()
        .map_err(|error| Error::io(&error))?
        .len();
    if stored_bytes > inner.limits.max_entry_bytes {
        return Ok(Some(stored_bytes));
    }
    let now = inner.clock.now_ms();
    temp.as_file()
        .set_modified(system_time_from_ms(now))
        .map_err(|error| Error::io(&error))?;
    sync_file_barrier(temp.as_file()).map_err(|error| Error::io(&error))?;

    let blob_ref = BlobRef {
        sha256,
        encoding,
        uncompressed_bytes,
        stored_bytes,
    };
    let blobs_lock = open_private_lock(&inner.root.join(BLOBS_LOCK))?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
    )]
    blobs_lock.lock_shared().map_err(|_| Error::Lock)?;
    let final_path = blob_path(inner, &blob_ref.file_name());
    temp.persist(&final_path)
        .map_err(|error| Error::io(&error.error))?;
    sync_dir(&blobs).map_err(|error| Error::io(&error))?;

    let fresh_until_ms = now.saturating_add(duration_to_millis(policy.fresh));
    let entry = WrittenBlob {
        format: FORMAT,
        schema: inner.schema,
        namespace: key.namespace(),
        digest: key.digest(),
        stored_at_ms: now,
        fresh_until_ms,
        stale_until_ms: fresh_until_ms.saturating_add(duration_to_millis(policy.stale_if_error)),
        source: policy.source,
        validator: options.validator.filter(|val| !val.is_empty()),
        blob: &blob_ref,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the entry, which an error never carries"
    )]
    let entry_bytes = serde_json::to_vec(&entry).map_err(|_| Error::Encode)?;
    write_atomic(inner, key.digest(), &entry_bytes)?;
    drop(blobs_lock);
    Ok(None)
}

pub(crate) fn read_blob(inner: &Inner, key: &Key, mode: ReadMode) -> Result<Lookup<Blob>, Error> {
    ensure_private_dir(&inner.root.join(ENTRIES))?;
    let path = entry_path(inner, key.digest());
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    let Some((bytes, metadata)) = read_private_file(&path, read_limit)? else {
        return Ok(discard(&path, mode));
    };
    let Ok(entry) = serde_json::from_slice::<RawBlobEntry<'_>>(&bytes) else {
        // Leave valid JSON entries untouched when locked callers probe with
        // `lookup_blob`.
        if serde_json::from_slice::<RawEntry<'_>>(&bytes).is_ok() {
            return Ok(Lookup::Miss);
        }
        return Ok(discard(&path, mode));
    };
    if metadata.len() > BLOB_ENTRY_MAX_BYTES {
        return Ok(discard(&path, mode));
    }
    if entry.schema > inner.schema {
        return Ok(Lookup::Miss);
    }
    if !entry.consistent() || entry.digest != key.digest() || entry.namespace != key.namespace() {
        return Ok(discard(&path, mode));
    }
    if entry.blob.uncompressed_bytes > inner.limits.max_entry_bytes {
        return Ok(discard(&path, mode));
    }
    let now = inner.clock.now_ms();
    if now > entry.stale_until_ms {
        return Ok(discard(&path, mode));
    }

    let blobs_dir = inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs_dir).is_err() {
        return Ok(discard(&path, mode));
    }
    validate_private_dir(&blobs_dir)?;
    let data_path = blob_path(inner, &entry.blob.file_name());
    let Some((_file, blob_meta)) = open_private_file(&data_path, inner.limits.max_entry_bytes)?
    else {
        return Ok(discard(&path, mode));
    };
    if blob_meta.len() != entry.blob.stored_bytes {
        return Ok(discard(&path, mode));
    }

    if now.saturating_sub(modified_ms(&metadata)) > duration_to_millis(inner.limits.touch_after) {
        let _ = touch_nofollow(&path, system_time_from_ms(now));
    }

    let cached = Cached {
        value: Blob {
            path: data_path,
            sha256: entry.blob.sha256,
            encoding: entry.blob.encoding,
            uncompressed_bytes: entry.blob.uncompressed_bytes,
            stored_bytes: entry.blob.stored_bytes,
            validator: entry.validator,
        },
        stored_at_ms: entry.stored_at_ms,
        age_ms: now.saturating_sub(entry.stored_at_ms),
        source: entry.source,
    };
    Ok(
        if entry.schema == inner.schema && now <= entry.fresh_until_ms {
            Lookup::Fresh(cached)
        } else {
            Lookup::Stale(cached)
        },
    )
}

fn read_probe<R: Read>(reader: &mut R, max_entry_bytes: u64) -> Result<(Vec<u8>, bool), Error> {
    let target =
        PROBE_BYTES.min(usize::try_from(max_entry_bytes.saturating_add(1)).unwrap_or(usize::MAX));
    let mut probe = Vec::with_capacity(target.min(8192));
    let mut buf = [0_u8; 8192];
    while probe.len() < target {
        let need = buf.len().min(target - probe.len());
        match reader.read(&mut buf[..need]) {
            Ok(0) => return Ok((probe, true)),
            Ok(n) => probe.extend_from_slice(&buf[..n]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::io(&error)),
        }
    }
    Ok((probe, false))
}

fn stream_remaining<R: Read>(
    reader: &mut R,
    hasher: &mut Sha256,
    writer: &mut StagedWriter,
    uncompressed_bytes: &mut u64,
    max_entry_bytes: u64,
) -> Result<Option<u64>, Error> {
    let mut buf = vec![0_u8; PROBE_BYTES].into_boxed_slice();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::io(&error)),
        };
        *uncompressed_bytes =
            uncompressed_bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if *uncompressed_bytes > max_entry_bytes {
            return Ok(Some(*uncompressed_bytes));
        }
        let chunk = &buf[..n];
        hasher.update(chunk);
        writer.write_all(chunk)?;
    }
}

fn normalize_hex(raw: &str) -> Result<String, Error> {
    if raw.len() != 64 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::DigestMismatch);
    }
    Ok(raw.to_ascii_lowercase())
}

pub(crate) fn verify_backing_blob(
    inner: &Inner,
    file_name: &str,
    stored_bytes: u64,
) -> Result<bool, Error> {
    let blobs_dir = inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs_dir).is_err() {
        return Ok(false);
    }
    validate_private_dir(&blobs_dir)?;
    let data_path = blob_path(inner, file_name);
    let Some((_file, blob_meta)) = open_private_file(&data_path, inner.limits.max_entry_bytes)?
    else {
        return Ok(false);
    };
    Ok(blob_meta.len() == stored_bytes)
}
