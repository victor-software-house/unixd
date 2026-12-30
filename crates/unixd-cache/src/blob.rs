pub(crate) mod codec;

use std::{
    fs::{self, File},
    io::{self, BufWriter, ErrorKind, Read, Write as _},
    path::{Path, PathBuf},
};

use bok::With;
#[cfg(feature = "lz4")]
use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use sha2::{Digest as _, Sha256};
use tempfile::{Builder, NamedTempFile};
use unixd_os::{
    clock::{duration_to_millis, system_time_from_ms},
    private::{
        ensure_private_dir, open_private_file, open_private_lock, read_private_file, sync_dir,
        sync_file_barrier, touch_nofollow, validate_private_dir,
    },
};

use self::codec::{Compression, Encoding, PROBE_BYTES, decide_encoding};
use crate::{
    Cached, Error, Key, Lookup, Policy, Validator,
    entry::{BLOB_ENTRY_MAX_BYTES, BlobRef, RawBlobEntry, RawEntry, WrittenBlob, WrittenMeta},
    key::hex,
    store::{
        BLOBS, BLOBS_LOCK, ENTRIES, Inner, ReadMode, TEMPORARY_SUFFIX, blob_path, discard,
        entry_path, modified_ms, write_atomic,
    },
};

/// Options controlling how a binary blob is stored via
/// [`KeyLock::store_bytes`](crate::KeyLock::store_bytes) or
/// [`KeyLock::store_reader`](crate::KeyLock::store_reader).
#[derive(Clone, Debug, Default, PartialEq, Eq, With)]
pub struct BlobOptions {
    /// Optional HTTP validator and `Content-Type` saved alongside the blob.
    pub validator: Option<Validator>,
    /// On-disk compression strategy (`Compression::Auto` by default).
    #[bok(with(const))]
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
}

/// Metadata and accessors for a cached content-addressed binary blob returned
/// inside [`Lookup<Blob>`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    path: PathBuf,
    meta: BlobRef,
    validator: Option<Validator>,
}

impl Blob {
    /// Lowercase hex SHA-256 digest of the uncompressed payload.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.meta.sha256
    }

    /// On-disk storage encoding used for this blob.
    #[must_use]
    pub const fn encoding(&self) -> Encoding {
        self.meta.encoding
    }

    /// Uncompressed payload size in bytes.
    #[must_use]
    pub const fn uncompressed_bytes(&self) -> u64 {
        self.meta.uncompressed_bytes
    }

    /// Actual file size on disk inside `blobs/`, in bytes.
    #[must_use]
    pub const fn stored_bytes(&self) -> u64 {
        self.meta.stored_bytes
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
        matches!(self.meta.encoding, Encoding::Identity).then_some(self.path.as_path())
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
        let Some((file, _meta)) = open_private_file(&self.path, self.meta.stored_bytes)? else {
            return Err(Error::NotFound);
        };
        match self.meta.encoding {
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
        let cap = usize::try_from(self.meta.uncompressed_bytes).unwrap_or(0);
        let mut out = Vec::with_capacity(cap);
        let limit = self.meta.uncompressed_bytes.saturating_add(1);
        reader
            .by_ref()
            .take(limit)
            .read_to_end(&mut out)
            .map_err(|error| Error::io(&error))?;
        if u64::try_from(out.len()).unwrap_or(u64::MAX) != self.meta.uncompressed_bytes {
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

struct ReadyBlob {
    temp: NamedTempFile,
    blob_ref: BlobRef,
    now: u64,
}

enum StagedBlob {
    TooLarge(u64),
    Ready(ReadyBlob),
}

enum Probe {
    Complete(Vec<u8>),
    Partial(Vec<u8>),
}

impl Probe {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Complete(bytes) | Self::Partial(bytes) => bytes,
        }
    }
}

pub(crate) fn store_blob_reader<R: Read>(
    inner: &Inner,
    key: &Key,
    reader: R,
    policy: Policy,
    options: BlobOptions,
) -> Result<Option<u64>, Error> {
    match stage_blob(inner, key, reader, &options)? {
        StagedBlob::TooLarge(bytes) => Ok(Some(bytes)),
        StagedBlob::Ready(staged) => {
            persist_staged_blob(inner, key, staged, policy, options.validator)?;
            Ok(None)
        }
    }
}

fn stage_blob<R: Read>(
    inner: &Inner,
    key: &Key,
    mut reader: R,
    options: &BlobOptions,
) -> Result<StagedBlob, Error> {
    if inner.limits.max_entry_bytes == 0 {
        return Ok(StagedBlob::TooLarge(0));
    }
    let expected = options
        .expected_sha256
        .as_deref()
        .map(normalize_hex)
        .transpose()?;
    let probe = read_probe(&mut reader, inner.limits.max_entry_bytes)?;
    let probe_len = u64::try_from(probe.bytes().len()).unwrap_or(u64::MAX);
    if probe_len > inner.limits.max_entry_bytes {
        Ok(StagedBlob::TooLarge(probe_len))
    } else {
        write_staged_blob(inner, key, reader, options, expected.as_deref(), &probe)
    }
}

fn write_staged_blob<R: Read>(
    inner: &Inner,
    key: &Key,
    mut reader: R,
    options: &BlobOptions,
    expected: Option<&str>,
    probe: &Probe,
) -> Result<StagedBlob, Error> {
    let probe_bytes = probe.bytes();
    let content_type = options
        .validator
        .as_ref()
        .and_then(|val| val.content_type.as_deref());
    let known_len = match probe {
        Probe::Complete(bytes) => Some(bytes.len()),
        Probe::Partial(_) => None,
    };
    let encoding = decide_encoding(options.compression, content_type, probe_bytes, known_len);

    let blobs = inner.root.join(BLOBS);
    ensure_private_dir(&blobs)?;
    let temp = Builder::new()
        .prefix(&format!(".{}.", key.digest()))
        .suffix(TEMPORARY_SUFFIX)
        .tempfile_in(&blobs)
        .map_err(|error| Error::io(&error))?;

    let mut writer = StagedWriter::new(temp, encoding)?;
    let mut hasher = Sha256::new();
    let mut uncompressed_bytes = u64::try_from(probe_bytes.len()).unwrap_or(u64::MAX);
    if !probe_bytes.is_empty() {
        hasher.update(probe_bytes);
        writer.write_all(probe_bytes)?;
    }

    if matches!(probe, Probe::Partial(_))
        && let Some(too_large) = stream_remaining(
            &mut reader,
            &mut hasher,
            &mut writer,
            &mut uncompressed_bytes,
            inner.limits.max_entry_bytes,
        )?
    {
        return Ok(StagedBlob::TooLarge(too_large));
    }

    let temp = writer.finish()?;
    let sha256 = hex(&hasher.finalize());
    finalize_staged_blob(inner, temp, sha256, encoding, uncompressed_bytes, expected)
}

fn finalize_staged_blob(
    inner: &Inner,
    temp: NamedTempFile,
    sha256: String,
    encoding: Encoding,
    uncompressed_bytes: u64,
    expected: Option<&str>,
) -> Result<StagedBlob, Error> {
    if expected.is_some_and(|want| want != sha256) {
        return Err(Error::DigestMismatch);
    }
    let stored_bytes = temp
        .as_file()
        .metadata()
        .map_err(|error| Error::io(&error))?
        .len();
    if stored_bytes > inner.limits.max_entry_bytes {
        Ok(StagedBlob::TooLarge(stored_bytes))
    } else {
        let now = inner.clock.now_ms();
        temp.as_file()
            .set_modified(system_time_from_ms(now))
            .map_err(|error| Error::io(&error))?;
        sync_file_barrier(temp.as_file()).map_err(|error| Error::io(&error))?;
        Ok(StagedBlob::Ready(ReadyBlob {
            temp,
            blob_ref: BlobRef {
                sha256,
                encoding,
                uncompressed_bytes,
                stored_bytes,
            },
            now,
        }))
    }
}

fn persist_staged_blob(
    inner: &Inner,
    key: &Key,
    staged: ReadyBlob,
    policy: Policy,
    validator: Option<Validator>,
) -> Result<(), Error> {
    let blobs = inner.root.join(BLOBS);
    let blobs_lock = open_private_lock(&inner.root.join(BLOBS_LOCK))?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
    )]
    blobs_lock.lock_shared().map_err(|_| Error::Lock)?;
    let final_path = blob_path(inner, &staged.blob_ref.file_name());
    staged
        .temp
        .persist(&final_path)
        .map_err(|error| Error::io(&error.error))?;
    sync_dir(&blobs).map_err(|error| Error::io(&error))?;

    let entry = WrittenBlob {
        meta: WrittenMeta::new(inner.schema, key, staged.now, policy, validator),
        blob: &staged.blob_ref,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the entry, which an error never carries"
    )]
    let entry_bytes = serde_json::to_vec(&entry).map_err(|_| Error::Encode)?;
    write_atomic(inner, key.digest(), &entry_bytes)?;
    drop(blobs_lock);
    Ok(())
}

enum BlobCheck<'a> {
    Valid(RawBlobEntry<'a>),
    Miss,
    Discard,
}

fn parse_and_validate_blob_entry<'a>(
    inner: &Inner,
    key: &Key,
    bytes: &'a [u8],
    file_len: u64,
    now: u64,
) -> BlobCheck<'a> {
    let entry = match serde_json::from_slice::<RawBlobEntry<'a>>(bytes) {
        Ok(entry) => entry,
        Err(_) if serde_json::from_slice::<RawEntry<'_>>(bytes).is_ok() => {
            // Leave valid JSON entries untouched when locked callers probe with
            // `lookup_blob`.
            return BlobCheck::Miss;
        }
        Err(_) => return BlobCheck::Discard,
    };
    match (file_len > BLOB_ENTRY_MAX_BYTES, entry.schema > inner.schema) {
        (false, true) => BlobCheck::Miss,
        (false, false)
            if entry.consistent()
                && entry.digest == key.digest()
                && entry.namespace == key.namespace()
                && entry.blob.uncompressed_bytes <= inner.limits.max_entry_bytes
                && now <= entry.stale_until_ms =>
        {
            BlobCheck::Valid(entry)
        }
        (true, _) | (false, false) => BlobCheck::Discard,
    }
}

pub(crate) fn read_blob(inner: &Inner, key: &Key, mode: ReadMode) -> Result<Lookup<Blob>, Error> {
    ensure_private_dir(&inner.root.join(ENTRIES))?;
    let path = entry_path(inner, key.digest());
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    let Some((bytes, metadata)) = read_private_file(&path, read_limit)? else {
        return Ok(discard(&path, mode));
    };
    let now = inner.clock.now_ms();
    let entry = match parse_and_validate_blob_entry(inner, key, &bytes, metadata.len(), now) {
        BlobCheck::Valid(entry) => entry,
        BlobCheck::Miss => return Ok(Lookup::Miss),
        BlobCheck::Discard => return Ok(discard(&path, mode)),
    };
    Ok(
        resolve_backing_blob(inner, &entry.blob.file_name(), entry.blob.stored_bytes)?.map_or_else(
            || discard(&path, mode),
            |data_path| {
                if now.saturating_sub(modified_ms(&metadata))
                    > duration_to_millis(inner.limits.touch_after)
                {
                    let _ = touch_nofollow(&path, system_time_from_ms(now));
                }
                let cached = Cached {
                    value: Blob {
                        path: data_path,
                        meta: entry.blob,
                        validator: entry.validator,
                    },
                    stored_at_ms: entry.stored_at_ms,
                    age_ms: now.saturating_sub(entry.stored_at_ms),
                    source: entry.source,
                };
                if entry.schema == inner.schema && now <= entry.fresh_until_ms {
                    Lookup::Fresh(cached)
                } else {
                    Lookup::Stale(cached)
                }
            },
        ),
    )
}

fn read_probe<R: Read>(reader: &mut R, max_entry_bytes: u64) -> Result<Probe, Error> {
    let target =
        PROBE_BYTES.min(usize::try_from(max_entry_bytes.saturating_add(1)).unwrap_or(usize::MAX));
    let mut probe = Vec::with_capacity(target.min(8192));
    let mut buf = [0_u8; 8192];
    while probe.len() < target {
        let need = buf.len().min(target - probe.len());
        let Some(dst) = buf.get_mut(..need) else {
            break;
        };
        match reader.read(dst) {
            Ok(0) => return Ok(Probe::Complete(probe)),
            Ok(n) => {
                if let Some(chunk) = buf.get(..n) {
                    probe.extend_from_slice(chunk);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::io(&error)),
        }
    }
    Ok(Probe::Partial(probe))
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
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
            writer.write_all(chunk)?;
        }
    }
}

fn normalize_hex(raw: &str) -> Result<String, Error> {
    if raw.len() != 64 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::DigestMismatch);
    }
    Ok(raw.to_ascii_lowercase())
}

fn resolve_backing_blob(
    inner: &Inner,
    file_name: &str,
    stored_bytes: u64,
) -> Result<Option<PathBuf>, Error> {
    let blobs_dir = inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs_dir).is_err() {
        return Ok(None);
    }
    validate_private_dir(&blobs_dir)?;
    let data_path = blob_path(inner, file_name);
    Ok(open_private_file(&data_path, inner.limits.max_entry_bytes)?
        .filter(|(_file, blob_meta)| blob_meta.len() == stored_bytes)
        .map(|_| data_path))
}

pub(crate) fn verify_backing_blob(
    inner: &Inner,
    file_name: &str,
    stored_bytes: u64,
) -> Result<bool, Error> {
    Ok(resolve_backing_blob(inner, file_name, stored_bytes)?.is_some())
}
