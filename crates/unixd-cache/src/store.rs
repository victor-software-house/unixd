mod io;
mod revalidate;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, path};

use serde::Serialize;
use serde::de::DeserializeOwned;
use unixd_os::clock::{Clock, SystemClock, duration_to_millis, system_time_from_ms};
use unixd_os::lock::KeyLockGuard;
use unixd_os::private::{
    create_private_file_noclobber, ensure_private_dir, open_private_lock, touch_nofollow,
    validate_private_dir,
};

pub(crate) use self::io::{
    ReadMode, blob_path, discard, entry_path, lock_path, modified_ms, write_atomic,
};
use self::io::{clear_dir, read, read_validated};
use crate::assets::CACHEDIR_TAG_TEXT;
use crate::blob::{read_blob, store_blob_reader};
use crate::entry::Written;
use crate::key::FORMAT;
use crate::prune::{Wait, prune, sweep_due, usage};
use crate::{
    Blob, BlobOptions, Error, Key, Limits, Lookup, Maintenance, Policy, Prune, Stored, Usage,
    Validated, Validator,
};

pub(crate) const BLOBS: &str = "blobs";
pub(crate) const BLOBS_LOCK: &str = "blobs.lock";
pub(crate) const ENTRIES: &str = "entries";
pub(crate) const LOCKS: &str = "locks";
pub(crate) const MAINTENANCE: &str = "maintenance.lock";
pub(crate) const PRUNE_LOCK: &str = "prune.lock";
pub(crate) const TEMPORARY_SUFFIX: &str = ".tmp";

const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

pub(crate) struct Inner {
    pub(crate) root: PathBuf,
    pub(crate) schema: u32,
    pub(crate) limits: Limits,
    pub(crate) clock: Box<dyn Clock>,
}

/// A bounded on-disk cache under one private root.
///
/// Every process that opens the same root shares its entries, blobs, and locks.
#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

impl fmt::Debug for Cache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cache")
            .field("schema", &self.inner.schema)
            .field("limits", &self.inner.limits)
            .finish_non_exhaustive()
    }
}

impl Cache {
    /// Opens the cache at `root`, creating it `0700` when missing.
    ///
    /// `schema` is the version of the caller's stored value type. Raise it
    /// when that type changes: entries from a lower schema are then served
    /// only as [`Lookup::Stale`], and entries from a higher one are ignored.
    ///
    /// `root` is made absolute once, here, so a later change of working
    /// directory cannot move the cache. A `CACHEDIR.TAG` there tells backup
    /// tools to skip it. [`crate::default_root`] gives the usual place.
    ///
    /// # Errors
    ///
    /// [`Error::UnsafeRoot`] when the root or a directory under it is a
    /// symlink or owned by another user, and [`Error::Io`] when it cannot be
    /// created.
    pub fn open(root: impl AsRef<Path>, schema: u32, limits: Limits) -> Result<Self, Error> {
        Self::with_clock(root, schema, limits, SystemClock)
    }

    /// [`Cache::open`] with a caller-supplied [`Clock`].
    ///
    /// # Errors
    ///
    /// As [`Cache::open`].
    pub fn with_clock<C: Clock + 'static>(
        root: impl AsRef<Path>,
        schema: u32,
        limits: Limits,
        clock: C,
    ) -> Result<Self, Error> {
        let root = path::absolute(root).map_err(|error| Error::io(&error))?;
        ensure_private_dir(&root)?;
        ensure_private_dir(&root.join(ENTRIES))?;
        ensure_private_dir(&root.join(LOCKS))?;
        drop(open_private_lock(&root.join(MAINTENANCE))?);
        drop(open_private_lock(&root.join(BLOBS_LOCK))?);
        create_private_file_noclobber(&root, CACHEDIR_TAG, CACHEDIR_TAG_TEXT.as_bytes())?;
        let pruning = root.join(PRUNE_LOCK);
        if fs::symlink_metadata(&pruning).is_err() {
            drop(open_private_lock(&pruning)?);
            touch_nofollow(&pruning, system_time_from_ms(clock.now_ms()))
                .map_err(|error| Error::io(&error))?;
        }
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                schema,
                limits,
                clock: Box::new(clock),
            }),
        })
    }

    /// The absolute root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// Where the entry for `key` lives, for diagnostics.
    #[must_use]
    pub fn entry_path(&self, key: &Key) -> PathBuf {
        entry_path(&self.inner, key.digest())
    }

    /// Reads `key` without taking its lock.
    ///
    /// A corrupt, mismatched, or expired entry reads as [`Lookup::Miss`] and
    /// stays on disk, since a lock holder may be replacing it; only
    /// [`KeyLock::lookup`] and [`Cache::prune`] remove it. A value that no
    /// longer deserializes into `T` counts as corrupt.
    ///
    /// # Errors
    ///
    /// [`Error::UnsafeRoot`] or [`Error::Io`] when the entry cannot be read
    /// safely.
    pub fn lookup<T: DeserializeOwned>(&self, key: &Key) -> Result<Lookup<T>, Error> {
        read(&self.inner, key, ReadMode::Unlocked)
    }

    /// Reads `key` together with its optional HTTP [`Validator`] without taking
    /// its lock.
    ///
    /// # Errors
    ///
    /// As [`Cache::lookup`].
    pub fn lookup_validated<T: DeserializeOwned>(
        &self,
        key: &Key,
    ) -> Result<Lookup<Validated<T>>, Error> {
        read_validated(&self.inner, key, ReadMode::Unlocked)
    }

    /// Reads a content-addressed [`Blob`] entry without taking its lock.
    ///
    /// # Errors
    ///
    /// [`Error::UnsafeRoot`] or [`Error::Io`] when the entry or blob store
    /// fails ownership or I/O checks.
    pub fn lookup_blob(&self, key: &Key) -> Result<Lookup<Blob>, Error> {
        read_blob(&self.inner, key, ReadMode::Unlocked)
    }

    /// Takes the lock for `key`, blocking until no other process or thread
    /// owns it.
    ///
    /// Hold it across "look up, fetch upstream, store" so concurrent callers
    /// for the same key fetch once.
    ///
    /// # Errors
    ///
    /// [`Error::Lock`] when a lock cannot be taken, [`Error::UnsafeRoot`] when
    /// a lock file is not private, and [`Error::Io`] when one cannot be opened.
    pub fn lock(&self, key: &Key) -> Result<KeyLock, Error> {
        validate_private_dir(&self.inner.root)?;
        ensure_private_dir(&self.inner.root.join(LOCKS))?;
        let maintenance = open_private_lock(&self.inner.root.join(MAINTENANCE))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
        )]
        maintenance.lock_shared().map_err(|_| Error::Lock)?;
        let held = KeyLockGuard::lock_exclusive(lock_path(&self.inner, key.digest()))?;
        Ok(KeyLock {
            inner: Arc::clone(&self.inner),
            key: key.clone(),
            _key: held,
            _maintenance: maintenance,
        })
    }

    /// Counts entry files and total entry + blob bytes on disk.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] or [`Error::UnsafeRoot`] when directories cannot be read.
    pub fn usage(&self) -> Result<Usage, Error> {
        usage(&self.inner)
    }

    /// Removes expired, invalid, and unused entries, unreferenced blobs, and
    /// the temporary and lock files of processes that died. When the cache was
    /// over a hard cap, it then removes the least recently used entries until
    /// both targets hold.
    ///
    /// # Errors
    ///
    /// [`Error::Lock`] when the maintenance lock cannot be taken, and
    /// [`Error::Io`] when a file cannot be removed.
    pub fn prune(&self) -> Result<Prune, Error> {
        prune(&self.inner, Wait::Block)
    }

    /// Removes every entry, blob, and lock file. It waits for every key lock,
    /// so a thread with a live [`KeyLock`] must drop it first.
    ///
    /// # Errors
    ///
    /// [`Error::Lock`] when the maintenance lock cannot be taken, and
    /// [`Error::Io`] when a file cannot be removed.
    pub fn clear(&self) -> Result<(), Error> {
        validate_private_dir(&self.inner.root)?;
        let maintenance = open_private_lock(&self.inner.root.join(MAINTENANCE))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
        )]
        maintenance.lock().map_err(|_| Error::Lock)?;
        clear_dir(&self.inner.root.join(ENTRIES))?;
        let blobs = self.inner.root.join(BLOBS);
        if fs::symlink_metadata(&blobs).is_ok() {
            clear_dir(&blobs)?;
        }
        clear_dir(&self.inner.root.join(LOCKS))
    }
}

/// The lock on one key, and the right to store or revalidate it.
///
/// Dropping it releases the lock.
pub struct KeyLock {
    inner: Arc<Inner>,
    key: Key,
    _key: KeyLockGuard,
    _maintenance: File,
}

impl fmt::Debug for KeyLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyLock")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl KeyLock {
    /// Reads the locked key. Another caller may have stored it while this one
    /// waited for the lock.
    ///
    /// A corrupt, mismatched, or expired entry is removed and reads as
    /// [`Lookup::Miss`].
    ///
    /// # Errors
    ///
    /// As [`Cache::lookup`].
    pub fn lookup<T: DeserializeOwned>(&self) -> Result<Lookup<T>, Error> {
        read(&self.inner, &self.key, ReadMode::Locked)
    }

    /// Reads the locked key with its optional [`Validator`], removing corrupt
    /// or expired entries.
    ///
    /// # Errors
    ///
    /// As [`Cache::lookup_validated`].
    pub fn lookup_validated<T: DeserializeOwned>(&self) -> Result<Lookup<Validated<T>>, Error> {
        read_validated(&self.inner, &self.key, ReadMode::Locked)
    }

    /// Reads the locked [`Blob`] entry, removing corrupt, dangling, or expired
    /// metadata.
    ///
    /// # Errors
    ///
    /// As [`Cache::lookup_blob`].
    pub fn lookup_blob(&self) -> Result<Lookup<Blob>, Error> {
        read_blob(&self.inner, &self.key, ReadMode::Locked)
    }

    /// Stores `value` atomically under `policy`, then releases the lock.
    ///
    /// Store only a successful, normalized response: there is no negative
    /// caching. A reader sees the previous entry or this one, never a partial
    /// file. A write over a hard cap prunes before returning.
    ///
    /// # Errors
    ///
    /// [`Error::Encode`] when `value` cannot be serialized, and [`Error::Io`]
    /// when the entry cannot be written.
    pub fn store<T: Serialize + ?Sized>(self, value: &T, policy: Policy) -> Result<Stored, Error> {
        store_json(self, value, policy, None)
    }

    /// Stores `value` together with HTTP [`Validator`] metadata, then releases
    /// the lock.
    ///
    /// # Errors
    ///
    /// As [`KeyLock::store`].
    pub fn store_with_validator<T: Serialize + ?Sized>(
        self,
        value: &T,
        policy: Policy,
        validator: Validator,
    ) -> Result<Stored, Error> {
        let kept = (!validator.is_empty()).then_some(validator);
        store_json(self, value, policy, kept)
    }

    /// Stores raw bytes as a content-addressed blob under `policy` and
    /// `options`, then releases the lock.
    ///
    /// # Errors
    ///
    /// [`Error::DigestMismatch`] if `expected_sha256` fails, [`Error::Encode`]
    /// on serialization or compression failure, and [`Error::Io`] /
    /// [`Error::UnsafeRoot`] on storage failures.
    pub fn store_bytes(
        self,
        bytes: &[u8],
        policy: Policy,
        options: BlobOptions,
    ) -> Result<Stored, Error> {
        self.store_reader(bytes, policy, options)
    }

    /// Streams `reader` into a content-addressed blob under `policy` and
    /// `options` in bounded memory, then releases the lock.
    ///
    /// # Errors
    ///
    /// As [`KeyLock::store_bytes`].
    pub fn store_reader<R: Read>(
        self,
        reader: R,
        policy: Policy,
        options: BlobOptions,
    ) -> Result<Stored, Error> {
        if let Some(too_large_bytes) =
            store_blob_reader(&self.inner, &self.key, reader, policy, options)?
        {
            return Ok(Stored::TooLarge {
                bytes: too_large_bytes,
            });
        }
        let inner = Arc::clone(&self.inner);
        drop(self);
        Ok(Stored::Written {
            maintenance: run_maintenance(&inner),
        })
    }

    /// Extends freshness horizons (and optionally updates the [`Validator`])
    /// after an upstream `304 Not Modified` without rewriting the blob payload
    /// or re-serializing JSON payloads, then releases the lock.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no valid entry under the current schema or no
    /// backing blob exists, [`Error::Encode`] on JSON failure, and
    /// [`Error::Io`] / [`Error::UnsafeRoot`] on filesystem failure.
    pub fn revalidate(self, policy: Policy, validator: Option<Validator>) -> Result<Stored, Error> {
        revalidate::revalidate_entry(self, policy, validator)
    }
}

fn store_json<T: Serialize + ?Sized>(
    lock: KeyLock,
    value: &T,
    policy: Policy,
    validator: Option<Validator>,
) -> Result<Stored, Error> {
    let now = lock.inner.clock.now_ms();
    let fresh_until_ms = now.saturating_add(duration_to_millis(policy.fresh));
    let entry = Written {
        format: FORMAT,
        schema: lock.inner.schema,
        namespace: lock.key.namespace(),
        digest: lock.key.digest(),
        stored_at_ms: now,
        fresh_until_ms,
        stale_until_ms: fresh_until_ms.saturating_add(duration_to_millis(policy.stale_if_error)),
        source: policy.source,
        validator,
        value,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the value, which an error never carries, so `Error::Encode` has no field for it"
    )]
    let bytes = serde_json::to_vec(&entry).map_err(|_| Error::Encode)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > lock.inner.limits.max_entry_bytes {
        return Ok(Stored::TooLarge { bytes: size });
    }
    write_atomic(&lock.inner, lock.key.digest(), &bytes)?;
    let inner = Arc::clone(&lock.inner);
    drop(lock);
    Ok(Stored::Written {
        maintenance: run_maintenance(&inner),
    })
}

pub(crate) fn run_maintenance(inner: &Inner) -> Maintenance {
    match usage(inner) {
        Ok(current)
            if current.entries > inner.limits.hard_entries
                || current.bytes > inner.limits.hard_bytes
                || sweep_due(inner) =>
        {
            match prune(inner, Wait::Skip) {
                Ok(outcome) => Maintenance::Pruned(outcome),
                Err(error) => Maintenance::Deferred(error),
            }
        }
        Ok(_) => Maintenance::NotNeeded,
        Err(error) => Maintenance::Deferred(error),
    }
}
