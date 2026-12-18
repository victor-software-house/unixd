use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata, TryLockError};
use std::io::ErrorKind;
use std::path::Path;

use unixd_os::clock::{duration_to_millis, system_time_from_ms};
use unixd_os::lock::KeyLockGuard;
use unixd_os::private::{
    ensure_private_dir, open_private_lock, regular_or_remove, remove_if_present, sync_dir,
    validate_private_dir,
};

use crate::entry::{BLOB_ENTRY_MAX_BYTES, Header, read_header};
use crate::store::{
    BLOBS, BLOBS_LOCK, ENTRIES, Inner, LOCKS, MAINTENANCE, PRUNE_LOCK, TEMPORARY_SUFFIX, blob_path,
    entry_path, lock_path, modified_ms,
};
use crate::{Error, Prune, Usage};

const BLOB_GC_GRACE_MS: u64 = 60_000;

#[derive(Clone, Copy)]
pub(crate) enum Wait {
    Block,
    Skip,
}

#[derive(Clone, Copy)]
enum GcScope {
    EvictedOnly,
    SweepOrphans,
}

struct KeptEntry {
    used_ms: u64,
    digest: String,
    meta_bytes: u64,
    blob: Option<(String, u64)>,
}

struct ScanState {
    left: Usage,
    kept: Vec<KeptEntry>,
    live_counts: HashMap<String, usize>,
    locked_live_blobs: HashSet<String>,
    evicted_blobs: HashSet<String>,
}

/// Holds the maintenance lock shared, so only [`crate::Cache::clear`] excludes
/// it, and `prune.lock`, so one prune runs at a time. Each file goes only
/// under its key's lock, taken without waiting; a held key is skipped.
pub(crate) fn prune(inner: &Inner, wait: Wait) -> Result<Prune, Error> {
    validate_private_dir(&inner.root)?;
    let maintenance = open_private_lock(&inner.root.join(MAINTENANCE))?;
    let pruning = open_private_lock(&inner.root.join(PRUNE_LOCK))?;
    acquire_prune_locks(&maintenance, &pruning, wait)?;

    let entries = inner.root.join(ENTRIES);
    ensure_private_dir(&entries)?;
    let mut outcome = Prune {
        locks_removed: remove_unheld_locks(inner)?,
        ..Prune::default()
    };
    let before = usage(inner)?;
    outcome.before_entries = before.entries;
    outcome.before_bytes = before.bytes;
    let now = inner.clock.now_ms();

    let mut state = scan_entries(inner, &entries, before, now, &mut outcome)?;
    // Reclaim expired, unused, and past-grace orphan blobs before measuring
    // remaining bytes against `target_bytes` so stale blobs cannot force LRU
    // eviction of live keys.
    let reclaimed_bytes = gc_blobs(
        inner,
        wait,
        now,
        GcScope::SweepOrphans,
        &state.live_counts,
        &state.locked_live_blobs,
        &state.evicted_blobs,
        &mut outcome,
    )?;
    state.left.bytes = state.left.bytes.saturating_sub(reclaimed_bytes);
    state.evicted_blobs.clear();

    if before.entries > inner.limits.hard_entries || before.bytes > inner.limits.hard_bytes {
        evict_lru(
            inner,
            state.kept,
            &mut state.left,
            &mut outcome,
            &mut state.live_counts,
            &mut state.evicted_blobs,
        )?;
    }
    sync_dir(&entries).map_err(|error| Error::io(&error))?;

    if !state.evicted_blobs.is_empty() {
        let _reclaimed = gc_blobs(
            inner,
            wait,
            now,
            GcScope::EvictedOnly,
            &state.live_counts,
            &state.locked_live_blobs,
            &state.evicted_blobs,
            &mut outcome,
        )?;
    }

    pruning
        .set_modified(system_time_from_ms(now))
        .map_err(|error| Error::io(&error))?;
    let after = usage(inner)?;
    outcome.after_entries = after.entries;
    outcome.after_bytes = after.bytes;
    Ok(outcome)
}

fn scan_entries(
    inner: &Inner,
    entries: &Path,
    before: Usage,
    now: u64,
    outcome: &mut Prune,
) -> Result<ScanState, Error> {
    let mut state = ScanState {
        left: before,
        kept: Vec::new(),
        live_counts: HashMap::new(),
        locked_live_blobs: HashSet::new(),
        evicted_blobs: HashSet::new(),
    };
    for item in fs::read_dir(entries).map_err(|error| Error::io(&error))? {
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
            if let Some(blob) = live_header(&path, digest, now, inner.limits.max_entry_bytes)
                .and_then(|header| header.blob)
            {
                state.locked_live_blobs.insert(blob.file_name());
            }
            continue;
        };
        let Some(metadata) = regular_or_remove(&path).map_err(|error| Error::io(&error))? else {
            continue;
        };
        let used_ms = modified_ms(&metadata);
        let header = live_header(&path, digest, now, inner.limits.max_entry_bytes)
            .filter(|hdr| entry_fits_limits(inner, &metadata, hdr));
        let Some(hdr) = header else {
            if let Some(dead) = read_entry_blob(&path, inner.limits.max_entry_bytes) {
                state.evicted_blobs.insert(dead);
            }
            remove_if_present(&path).map_err(|error| Error::io(&error))?;
            outcome.expired_removed += 1;
            state.left.remove(metadata.len());
            continue;
        };
        if now.saturating_sub(used_ms) > duration_to_millis(inner.limits.unused_after) {
            if let Some(dead) = hdr.blob {
                state.evicted_blobs.insert(dead.file_name());
            }
            remove_if_present(&path).map_err(|error| Error::io(&error))?;
            outcome.unused_removed += 1;
            state.left.remove(metadata.len());
            continue;
        }
        let blob = hdr.blob.map(|b| {
            let name = b.file_name();
            *state.live_counts.entry(name.clone()).or_insert(0) += 1;
            (name, b.stored_bytes)
        });
        state.kept.push(KeptEntry {
            used_ms,
            digest: digest.to_owned(),
            meta_bytes: metadata.len(),
            blob,
        });
    }
    Ok(state)
}

fn acquire_prune_locks(
    maintenance: &fs::File,
    pruning: &fs::File,
    wait: Wait,
) -> Result<(), Error> {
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
    Ok(())
}

fn evict_lru(
    inner: &Inner,
    mut kept: Vec<KeptEntry>,
    left: &mut Usage,
    outcome: &mut Prune,
    live_counts: &mut HashMap<String, usize>,
    evicted_blobs: &mut HashSet<String>,
) -> Result<(), Error> {
    kept.sort_by_key(|entry| entry.used_ms);
    let target_entries = inner.limits.target_entries.min(inner.limits.hard_entries);
    let target_bytes = inner.limits.target_bytes.min(inner.limits.hard_bytes);
    for entry in kept {
        if left.entries <= target_entries && left.bytes <= target_bytes {
            break;
        }
        let Some(_held) = try_key(inner, &entry.digest)? else {
            continue;
        };
        let path = entry_path(inner, &entry.digest);
        if regular_or_remove(&path)
            .map_err(|error| Error::io(&error))?
            .is_none_or(|metadata| modified_ms(&metadata) != entry.used_ms)
        {
            continue;
        }
        remove_if_present(&path).map_err(|error| Error::io(&error))?;
        outcome.capacity_removed += 1;
        left.remove(entry.meta_bytes);
        if let Some((name, stored_bytes)) = entry.blob
            && let Some(count) = live_counts.get_mut(&name)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                live_counts.remove(&name);
                evicted_blobs.insert(name);
                left.bytes = left.bytes.saturating_sub(stored_bytes);
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries immutable scan state alongside prune output"
)]
fn gc_blobs(
    inner: &Inner,
    wait: Wait,
    now: u64,
    scope: GcScope,
    live_counts: &HashMap<String, usize>,
    locked_live_blobs: &HashSet<String>,
    evicted_blobs: &HashSet<String>,
    outcome: &mut Prune,
) -> Result<u64, Error> {
    let blobs = inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs).is_err() {
        return Ok(0);
    }
    validate_private_dir(&blobs)?;

    // Serialize blob deletion against the short persist+sidecar critical
    // section so a concurrent writer storing identical content cannot lose its
    // newly persisted blob between `persist` and sidecar write.
    let blobs_lock = open_private_lock(&inner.root.join(BLOBS_LOCK))?;
    match wait {
        Wait::Block => {
            #[expect(
                clippy::map_err_ignore,
                reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
            )]
            blobs_lock.lock().map_err(|_| Error::Lock)?;
        }
        Wait::Skip => {
            blobs_lock.try_lock().map_err(lock_error)?;
        }
    }

    let mut surviving: HashSet<String> = live_counts.keys().cloned().collect();
    surviving.extend(locked_live_blobs.iter().cloned());
    collect_unlocked_entry_blobs(inner, &mut surviving)?;

    let sweep_past_grace = matches!(scope, GcScope::SweepOrphans);
    let mut reclaimed_bytes = 0_u64;
    for item in fs::read_dir(&blobs).map_err(|error| Error::io(&error))? {
        let path = item.map_err(|error| Error::io(&error))?.path();
        if is_temporary(&path) {
            if sweep_past_grace {
                let held = temporary_digest(&path)
                    .map(|digest| try_key(inner, digest))
                    .transpose()?;
                if !matches!(held, Some(None)) {
                    remove_if_present(&path).map_err(|error| Error::io(&error))?;
                    outcome.temporary_removed += 1;
                }
            }
            continue;
        }
        let Some(name) = blob_file_name(&path) else {
            continue;
        };
        if surviving.contains(name) {
            continue;
        }
        let Some(meta) = regular_or_remove(&path).map_err(|error| Error::io(&error))? else {
            continue;
        };
        let fresh_write = modified_ms(&meta) > now;
        let evicted = evicted_blobs.contains(name) && !fresh_write;
        let past_grace =
            sweep_past_grace && now.saturating_sub(modified_ms(&meta)) >= BLOB_GC_GRACE_MS;
        if evicted || past_grace {
            reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
            remove_if_present(&path).map_err(|error| Error::io(&error))?;
        }
    }
    sync_dir(&blobs).map_err(|error| Error::io(&error))?;
    drop(blobs_lock);
    Ok(reclaimed_bytes)
}

fn collect_unlocked_entry_blobs(inner: &Inner, out: &mut HashSet<String>) -> Result<(), Error> {
    let entries = inner.root.join(ENTRIES);
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
        let path = item.map_err(|error| Error::io(&error))?.path();
        if entry_digest(&path).is_none() {
            continue;
        }
        if let Some(name) = read_entry_blob(&path, read_limit) {
            out.insert(name);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum EntryFileKind {
    Metadata,
    Blob,
}

/// Counts entry files and total entry + blob bytes on disk.
pub(crate) fn usage(inner: &Inner) -> Result<Usage, Error> {
    let entries = inner.root.join(ENTRIES);
    ensure_private_dir(&entries)?;
    let mut total = Usage::default();
    for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
        let path = item.map_err(|error| Error::io(&error))?.path();
        if entry_digest(&path).is_none() {
            continue;
        }
        add_file_usage(&path, &mut total, EntryFileKind::Metadata)?;
    }
    let blobs = inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs).is_ok() {
        validate_private_dir(&blobs)?;
        for item in fs::read_dir(&blobs).map_err(|error| Error::io(&error))? {
            let path = item.map_err(|error| Error::io(&error))?.path();
            if blob_file_name(&path).is_none() {
                continue;
            }
            add_file_usage(&path, &mut total, EntryFileKind::Blob)?;
        }
    }
    Ok(total)
}

fn add_file_usage(path: &Path, total: &mut Usage, kind: EntryFileKind) -> Result<(), Error> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(&error)),
    };
    if metadata.file_type().is_file() {
        if matches!(kind, EntryFileKind::Metadata) {
            total.entries += 1;
        }
        total.bytes = total.bytes.saturating_add(metadata.len());
    }
    Ok(())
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

fn live_header(path: &Path, digest: &str, now: u64, limit: u64) -> Option<Header> {
    let read_limit = limit.max(BLOB_ENTRY_MAX_BYTES);
    read_header(path, read_limit).filter(|header| {
        header.consistent() && header.digest == digest && now <= header.stale_until_ms
    })
}

fn entry_fits_limits(inner: &Inner, metadata: &Metadata, header: &Header) -> bool {
    match &header.blob {
        None => metadata.len() <= inner.limits.max_entry_bytes,
        Some(blob) => {
            if blob.uncompressed_bytes > inner.limits.max_entry_bytes {
                return false;
            }
            let target = blob_path(inner, &blob.file_name());
            fs::symlink_metadata(target)
                .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == blob.stored_bytes)
        }
    }
}

fn read_entry_blob(path: &Path, limit: u64) -> Option<String> {
    read_header(path, limit.max(BLOB_ENTRY_MAX_BYTES))
        .and_then(|header| header.blob.map(|blob| blob.file_name()))
}

fn entry_digest(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".json")
        .filter(|digest| is_hex_digest(digest))
}

fn blob_file_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let digest = name
        .strip_suffix(".bin")
        .or_else(|| name.strip_suffix(".lz4"))?;
    is_hex_digest(digest).then_some(name)
}

fn is_hex_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn temporary_digest(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let digest = name.strip_prefix('.')?.split('.').next()?;
    is_hex_digest(digest).then_some(digest)
}

fn is_temporary(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') && name.ends_with(TEMPORARY_SUFFIX))
}
