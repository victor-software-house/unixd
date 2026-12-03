use std::fs::{self, TryLockError};
use std::io::ErrorKind;
use std::path::Path;

use unixd_os::clock::{duration_to_millis, system_time_from_ms};
use unixd_os::lock::KeyLockGuard;
use unixd_os::private::{
    ensure_private_dir, open_private_lock, regular_or_remove, remove_if_present, sync_dir,
    validate_private_dir,
};

use crate::entry::read_header;
use crate::store::{
    ENTRIES, Inner, LOCKS, MAINTENANCE, PRUNE_LOCK, TEMPORARY_SUFFIX, entry_path, lock_path,
    modified_ms,
};
use crate::{Error, Prune, Usage};

#[derive(Clone, Copy)]
pub(crate) enum Wait {
    Block,
    Skip,
}

/// Holds the maintenance lock shared, so only [`crate::Cache::clear`] excludes
/// it, and `prune.lock`, so one prune runs at a time. Each file goes only
/// under its key's lock, taken without waiting; a held key is skipped.
pub(crate) fn prune(inner: &Inner, wait: Wait) -> Result<Prune, Error> {
    validate_private_dir(&inner.root)?;
    let maintenance = open_private_lock(&inner.root.join(MAINTENANCE))?;
    let pruning = open_private_lock(&inner.root.join(PRUNE_LOCK))?;
    match wait {
        Wait::Block => {
            #[expect(
                clippy::map_err_ignore,
                reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
            )]
            maintenance.lock_shared().map_err(|_| Error::Lock)?;
            #[expect(
                clippy::map_err_ignore,
                reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
            )]
            pruning.lock().map_err(|_| Error::Lock)?;
        }
        Wait::Skip => {
            maintenance.try_lock_shared().map_err(lock_error)?;
            pruning.try_lock().map_err(lock_error)?;
        }
    }
    let entries = inner.root.join(ENTRIES);
    ensure_private_dir(&entries)?;
    let mut outcome = Prune {
        locks_removed: remove_unheld_locks(inner)?,
        ..Prune::default()
    };
    let before = usage(inner)?;
    outcome.before_entries = before.entries;
    outcome.before_bytes = before.bytes;
    let mut left = before;
    let now = inner.clock.now_ms();
    let mut kept = Vec::new();
    for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
        let path = item.map_err(|error| Error::io(&error))?.path();
        if is_temporary(&path) {
            let held = temporary_digest(&path)
                .map(|digest| try_key(inner, digest))
                .transpose()?;
            if !matches!(held, Some(None)) {
                remove_if_present(&path).map_err(|error| Error::io(&error))?;
                outcome.temporary_removed += 1;
            }
            continue;
        }
        let Some(digest) = entry_digest(&path) else {
            continue;
        };
        let Some(_held) = try_key(inner, digest)? else {
            continue;
        };
        let Some(metadata) = regular_or_remove(&path).map_err(|error| Error::io(&error))? else {
            continue;
        };
        let used_ms = modified_ms(&metadata);
        let removed = if metadata.len() > inner.limits.max_entry_bytes
            || !live(&path, now, inner.limits.max_entry_bytes)
        {
            &mut outcome.expired_removed
        } else if now.saturating_sub(used_ms) > duration_to_millis(inner.limits.unused_after) {
            &mut outcome.unused_removed
        } else {
            kept.push((used_ms, digest.to_owned(), metadata.len()));
            continue;
        };
        remove_if_present(&path).map_err(|error| Error::io(&error))?;
        *removed += 1;
        left.remove(metadata.len());
    }
    if before.entries > inner.limits.hard_entries || before.bytes > inner.limits.hard_bytes {
        evict_lru(inner, kept, &mut left, &mut outcome)?;
    }
    sync_dir(&entries).map_err(|error| Error::io(&error))?;
    pruning
        .set_modified(system_time_from_ms(now))
        .map_err(|error| Error::io(&error))?;
    outcome.after_entries = left.entries;
    outcome.after_bytes = left.bytes;
    Ok(outcome)
}

fn evict_lru(
    inner: &Inner,
    mut kept: Vec<(u64, String, u64)>,
    left: &mut Usage,
    outcome: &mut Prune,
) -> Result<(), Error> {
    kept.sort();
    let target_entries = inner.limits.target_entries.min(inner.limits.hard_entries);
    let target_bytes = inner.limits.target_bytes.min(inner.limits.hard_bytes);
    for (used_ms, digest, size) in kept {
        if left.entries <= target_entries && left.bytes <= target_bytes {
            break;
        }
        let Some(_held) = try_key(inner, &digest)? else {
            continue;
        };
        let path = entry_path(inner, &digest);
        if regular_or_remove(&path)
            .map_err(|error| Error::io(&error))?
            .is_none_or(|metadata| modified_ms(&metadata) != used_ms)
        {
            continue;
        }
        remove_if_present(&path).map_err(|error| Error::io(&error))?;
        outcome.capacity_removed += 1;
        left.remove(size);
    }
    Ok(())
}

/// Counts entry files and their total size.
pub(crate) fn usage(inner: &Inner) -> Result<Usage, Error> {
    let entries = inner.root.join(ENTRIES);
    ensure_private_dir(&entries)?;
    let mut usage = Usage::default();
    for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
        let item = item.map_err(|error| Error::io(&error))?;
        let path = item.path();
        if entry_digest(&path).is_none() {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io(&error)),
        };
        if metadata.file_type().is_file() {
            usage.entries += 1;
            usage.bytes = usage.bytes.saturating_add(metadata.len());
        }
    }
    Ok(usage)
}

/// `prune.lock`'s modification time records the last prune, on the cache's
/// clock.
pub(crate) fn sweep_due(inner: &Inner) -> bool {
    fs::symlink_metadata(inner.root.join(PRUNE_LOCK)).is_ok_and(|metadata| {
        inner.clock.now_ms().saturating_sub(modified_ms(&metadata))
            > duration_to_millis(inner.limits.sweep_every)
    })
}

fn lock_error(error: TryLockError) -> Error {
    match error {
        TryLockError::WouldBlock => Error::Lock,
        TryLockError::Error(error) => Error::io(&error),
    }
}

fn try_key(inner: &Inner, digest: &str) -> Result<Option<KeyLockGuard>, Error> {
    Ok(KeyLockGuard::try_lock_exclusive(lock_path(inner, digest))?)
}

fn remove_unheld_locks(inner: &Inner) -> Result<u64, Error> {
    let locks = inner.root.join(LOCKS);
    ensure_private_dir(&locks)?;
    let mut removed = 0;
    for item in fs::read_dir(&locks).map_err(|error| Error::io(&error))? {
        let path = item.map_err(|error| Error::io(&error))?.path();
        if regular_or_remove(&path)
            .map_err(|error| Error::io(&error))?
            .is_some()
            && KeyLockGuard::try_lock_exclusive(&path)?.is_some()
        {
            removed += 1;
        }
    }
    sync_dir(&locks).map_err(|error| Error::io(&error))?;
    Ok(removed)
}

fn live(path: &Path, now: u64, limit: u64) -> bool {
    read_header(path, limit).is_some_and(|header| {
        header.consistent()
            && entry_digest(path) == Some(header.digest.as_str())
            && now <= header.stale_until_ms
    })
}

fn entry_digest(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".json")
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn temporary_digest(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let digest = name.strip_prefix('.')?.split('.').next()?;
    (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(digest)
}

fn is_temporary(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') && name.ends_with(TEMPORARY_SUFFIX))
}
