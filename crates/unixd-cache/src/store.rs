use std::fs::{self, File, Metadata};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use std::{fmt, path};

use serde::Serialize;
use serde::de::DeserializeOwned;
use unixd_os::clock::{Clock, SystemClock, duration_to_millis, system_time_from_ms};
use unixd_os::lock::KeyLockGuard;
use unixd_os::private::{
    create_private_file_noclobber, ensure_private_dir, open_private_lock, read_private_file,
    remove_if_present, sync_dir, touch_nofollow, validate_private_dir,
};

use crate::entry::{RawEntry, Written};
use crate::key::FORMAT;
use crate::prune::{Wait, prune, sweep_due, usage};
use crate::{Cached, Error, Key, Limits, Lookup, Maintenance, Policy, Prune, Stored, Usage};

pub(crate) const ENTRIES: &str = "entries";
pub(crate) const LOCKS: &str = "locks";
pub(crate) const MAINTENANCE: &str = "maintenance.lock";
pub(crate) const PRUNE_LOCK: &str = "prune.lock";
pub(crate) const TEMPORARY_SUFFIX: &str = ".tmp";

const CACHEDIR_TAG: &str = "CACHEDIR.TAG";
const CACHEDIR_TAG_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by unixd-cache.
# For information about cache directory tags, see https://bford.info/cachedir/
";

pub(crate) struct Inner {
    pub(crate) root: PathBuf,
    pub(crate) schema: u32,
    pub(crate) limits: Limits,
    pub(crate) clock: Box<dyn Clock>,
}

/// A bounded on-disk cache under one private root.
///
/// Every process that opens the same root shares its entries and its locks.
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

    /// Takes the lock for `key`, blocking until no other process or thread
    /// holds it.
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

    /// Counts entry files and their bytes.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the entries directory cannot be listed.
    pub fn usage(&self) -> Result<Usage, Error> {
        usage(&self.inner)
    }

    /// Removes expired, invalid, and unused entries, and the temporary and
    /// lock files of processes that died. When the cache was over a hard cap,
    /// it then removes the least recently used entries until both targets
    /// hold.
    ///
    /// # Errors
    ///
    /// [`Error::Lock`] when the maintenance lock cannot be taken, and
    /// [`Error::Io`] when a file cannot be removed.
    pub fn prune(&self) -> Result<Prune, Error> {
        prune(&self.inner, Wait::Block)
    }

    /// Removes every entry and lock file. It waits for every key lock, so a
    /// thread holding a [`KeyLock`] must drop it first.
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
        let entries = self.inner.root.join(ENTRIES);
        ensure_private_dir(&entries)?;
        for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
            remove_if_present(&item.map_err(|error| Error::io(&error))?.path())
                .map_err(|error| Error::io(&error))?;
        }
        sync_dir(&entries).map_err(|error| Error::io(&error))?;
        let locks = self.inner.root.join(LOCKS);
        ensure_private_dir(&locks)?;
        for item in fs::read_dir(&locks).map_err(|error| Error::io(&error))? {
            remove_if_present(&item.map_err(|error| Error::io(&error))?.path())
                .map_err(|error| Error::io(&error))?;
        }
        sync_dir(&locks).map_err(|error| Error::io(&error))
    }
}

/// The lock on one key, and the right to store it.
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
        let now = self.inner.clock.now_ms();
        let fresh_until_ms = now.saturating_add(duration_to_millis(policy.fresh));
        let entry = Written {
            format: FORMAT,
            schema: self.inner.schema,
            namespace: self.key.namespace(),
            digest: self.key.digest(),
            stored_at_ms: now,
            fresh_until_ms,
            stale_until_ms: fresh_until_ms
                .saturating_add(duration_to_millis(policy.stale_if_error)),
            source: policy.source,
            value,
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "the serializer error can quote the value, which an error never carries, so `Error::Encode` has no field for it"
        )]
        let bytes = serde_json::to_vec(&entry).map_err(|_| Error::Encode)?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > self.inner.limits.max_entry_bytes {
            return Ok(Stored::TooLarge { bytes: size });
        }
        write_atomic(&self.inner, self.key.digest(), &bytes)?;
        let inner = Arc::clone(&self.inner);
        drop(self);
        let maintenance = match usage(&inner) {
            Ok(usage)
                if usage.entries > inner.limits.hard_entries
                    || usage.bytes > inner.limits.hard_bytes
                    || sweep_due(&inner) =>
            {
                match prune(&inner, Wait::Skip) {
                    Ok(prune) => Maintenance::Pruned(prune),
                    Err(error) => Maintenance::Deferred(error),
                }
            }
            Ok(_) => Maintenance::NotNeeded,
            Err(error) => Maintenance::Deferred(error),
        };
        Ok(Stored::Written { maintenance })
    }
}

#[derive(Clone, Copy)]
enum ReadMode {
    Unlocked,
    Locked,
}

fn read<T: DeserializeOwned>(inner: &Inner, key: &Key, mode: ReadMode) -> Result<Lookup<T>, Error> {
    ensure_private_dir(&inner.root.join(ENTRIES))?;
    let path = entry_path(inner, key.digest());
    let Some((bytes, metadata)) = read_private_file(&path, inner.limits.max_entry_bytes)? else {
        return Ok(discard(&path, mode));
    };
    let Ok(entry) = serde_json::from_slice::<RawEntry<'_>>(&bytes) else {
        return Ok(discard(&path, mode));
    };
    if entry.schema > inner.schema {
        return Ok(Lookup::Miss);
    }
    if !entry.consistent() || entry.digest != key.digest() || entry.namespace != key.namespace() {
        return Ok(discard(&path, mode));
    }
    let now = inner.clock.now_ms();
    if now > entry.stale_until_ms {
        return Ok(discard(&path, mode));
    }
    let Ok(value) = serde_json::from_str::<T>(entry.value.get()) else {
        return Ok(discard(&path, mode));
    };
    if now.saturating_sub(modified_ms(&metadata)) > duration_to_millis(inner.limits.touch_after) {
        let _ = touch_nofollow(&path, system_time_from_ms(now));
    }
    let cached = Cached {
        value,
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

fn discard<T>(path: &Path, mode: ReadMode) -> Lookup<T> {
    if matches!(mode, ReadMode::Locked) {
        let _ = remove_if_present(path);
    }
    Lookup::Miss
}

fn write_atomic(inner: &Inner, digest: &str, bytes: &[u8]) -> Result<(), Error> {
    let entries = inner.root.join(ENTRIES);
    ensure_private_dir(&entries)?;
    let mut file = tempfile::Builder::new()
        .prefix(&format!(".{digest}."))
        .suffix(TEMPORARY_SUFFIX)
        .tempfile_in(&entries)
        .map_err(|error| Error::io(&error))?;
    file.write_all(bytes).map_err(|error| Error::io(&error))?;
    file.as_file()
        .set_modified(system_time_from_ms(inner.clock.now_ms()))
        .map_err(|error| Error::io(&error))?;
    file.as_file()
        .sync_all()
        .map_err(|error| Error::io(&error))?;
    file.persist(entry_path(inner, digest))
        .map_err(|error| Error::io(&error.error))?;
    sync_dir(&entries).map_err(|error| Error::io(&error))
}

pub(crate) fn entry_path(inner: &Inner, digest: &str) -> PathBuf {
    inner.root.join(ENTRIES).join(format!("{digest}.json"))
}

pub(crate) fn lock_path(inner: &Inner, digest: &str) -> PathBuf {
    inner.root.join(LOCKS).join(format!("{digest}.lock"))
}

pub(crate) fn modified_ms(metadata: &Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, duration_to_millis)
}
