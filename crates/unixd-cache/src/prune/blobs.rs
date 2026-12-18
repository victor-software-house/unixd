use std::collections::{HashMap, HashSet};
use std::fs::{self, TryLockError};

use unixd_os::private::{
    open_private_lock, regular_or_remove, remove_if_present, sync_dir, validate_private_dir,
};

use super::{
    Wait, blob_file_name, entry_digest, is_temporary, read_entry_blob, temporary_digest, try_key,
};
use crate::entry::BLOB_ENTRY_MAX_BYTES;
use crate::store::{BLOBS, BLOBS_LOCK, ENTRIES, Inner, blob_path, modified_ms};
use crate::{Error, Prune};

const BLOB_GC_GRACE_MS: u64 = 60_000;

#[derive(Clone, Copy)]
pub(super) enum GcScope {
    EvictedOnly,
    SweepOrphans,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries immutable scan state alongside prune output"
)]
pub(super) fn gc_blobs(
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

    // Lock order: key lock -> blobs.lock; `gc_blobs` holds no key locks while
    // blocking.
    let blobs_lock = open_private_lock(&inner.root.join(BLOBS_LOCK))?;
    match wait {
        Wait::Block => {
            #[expect(
                clippy::map_err_ignore,
                reason = "the OS error carries no detail a caller may match, and `Error::Lock` has no field to hold it"
            )]
            blobs_lock.lock().map_err(|_| Error::Lock)?;
        }
        Wait::Skip => match blobs_lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(0),
            Err(TryLockError::Error(error)) => return Err(Error::io(&error)),
        },
    }

    let mut surviving: HashSet<String> = live_counts.keys().cloned().collect();
    surviving.extend(locked_live_blobs.iter().cloned());
    let min_mtime = matches!(scope, GcScope::EvictedOnly).then_some(now);
    collect_entry_blobs(inner, min_mtime, &mut surviving)?;

    let mut reclaimed_bytes = 0_u64;
    match scope {
        GcScope::SweepOrphans => {
            for item in fs::read_dir(&blobs).map_err(|error| Error::io(&error))? {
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
                let Some(name) = blob_file_name(&path) else {
                    continue;
                };
                if surviving.contains(name) {
                    continue;
                }
                let Some(meta) = regular_or_remove(&path).map_err(|error| Error::io(&error))?
                else {
                    continue;
                };
                let fresh_write = modified_ms(&meta) > now;
                let evicted = evicted_blobs.contains(name) && !fresh_write;
                let past_grace = now.saturating_sub(modified_ms(&meta)) >= BLOB_GC_GRACE_MS;
                if evicted || past_grace {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
                    remove_if_present(&path).map_err(|error| Error::io(&error))?;
                }
            }
        }
        GcScope::EvictedOnly => {
            for name in evicted_blobs {
                if surviving.contains(name.as_str()) {
                    continue;
                }
                let path = blob_path(inner, name);
                let Some(meta) = regular_or_remove(&path).map_err(|error| Error::io(&error))?
                else {
                    continue;
                };
                if modified_ms(&meta) <= now {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
                    remove_if_present(&path).map_err(|error| Error::io(&error))?;
                }
            }
        }
    }
    sync_dir(&blobs).map_err(|error| Error::io(&error))?;
    drop(blobs_lock);
    Ok(reclaimed_bytes)
}

fn collect_entry_blobs(
    inner: &Inner,
    min_mtime_ms: Option<u64>,
    out: &mut HashSet<String>,
) -> Result<(), Error> {
    let entries = inner.root.join(ENTRIES);
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    for item in fs::read_dir(&entries).map_err(|error| Error::io(&error))? {
        let entry = item.map_err(|error| Error::io(&error))?;
        let path = entry.path();
        if entry_digest(&path).is_none() {
            continue;
        }
        if let Some(floor_ms) = min_mtime_ms
            && entry
                .metadata()
                .is_ok_and(|meta| modified_ms(&meta) < floor_ms)
        {
            continue;
        }
        if let Some(name) = read_entry_blob(&path, read_limit) {
            out.insert(name);
        }
    }
    Ok(())
}
