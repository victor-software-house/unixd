use std::fs::{self, Metadata};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::de::DeserializeOwned;
use unixd_os::clock::{duration_to_millis, system_time_from_ms};
use unixd_os::private::{
    ensure_private_dir, read_private_file, remove_if_present, sync_dir, sync_file_barrier,
    touch_nofollow,
};

use crate::entry::{BLOB_ENTRY_MAX_BYTES, RawBlobEntry, RawEntry};
use crate::store::{BLOBS, ENTRIES, Inner, LOCKS, TEMPORARY_SUFFIX};
use crate::{Cached, Error, Key, Lookup, Validated};

#[derive(Clone, Copy)]
pub(crate) enum ReadMode {
    Unlocked,
    Locked,
}

pub(crate) fn read<T: DeserializeOwned>(
    inner: &Inner,
    key: &Key,
    mode: ReadMode,
) -> Result<Lookup<T>, Error> {
    match read_validated::<T>(inner, key, mode)? {
        Lookup::Miss => Ok(Lookup::Miss),
        Lookup::Fresh(cached) => Ok(Lookup::Fresh(Cached {
            value: cached.value.value,
            stored_at_ms: cached.stored_at_ms,
            age_ms: cached.age_ms,
            source: cached.source,
        })),
        Lookup::Stale(cached) => Ok(Lookup::Stale(Cached {
            value: cached.value.value,
            stored_at_ms: cached.stored_at_ms,
            age_ms: cached.age_ms,
            source: cached.source,
        })),
    }
}

pub(crate) fn read_validated<T: DeserializeOwned>(
    inner: &Inner,
    key: &Key,
    mode: ReadMode,
) -> Result<Lookup<Validated<T>>, Error> {
    ensure_private_dir(&inner.root.join(ENTRIES))?;
    let path = entry_path(inner, key.digest());
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    let Some((bytes, metadata)) = read_private_file(&path, read_limit)? else {
        return Ok(discard(&path, mode));
    };
    let Ok(entry) = serde_json::from_slice::<RawEntry<'_>>(&bytes) else {
        // Blob sidecars and JSON entries share `entries/<digest>.json`; probing
        // one record type with the other reader must return Miss without
        // deleting it.
        if serde_json::from_slice::<RawBlobEntry<'_>>(&bytes).is_ok() {
            return Ok(Lookup::Miss);
        }
        return Ok(discard(&path, mode));
    };
    if metadata.len() > inner.limits.max_entry_bytes {
        return Ok(discard(&path, mode));
    }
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
        value: Validated {
            value,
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

pub(crate) fn discard<T>(path: &Path, mode: ReadMode) -> Lookup<T> {
    if matches!(mode, ReadMode::Locked) {
        let _ = remove_if_present(path);
    }
    Lookup::Miss
}

pub(crate) fn write_atomic(inner: &Inner, digest: &str, bytes: &[u8]) -> Result<(), Error> {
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
    sync_file_barrier(file.as_file()).map_err(|error| Error::io(&error))?;
    file.persist(entry_path(inner, digest))
        .map_err(|error| Error::io(&error.error))?;
    sync_dir(&entries).map_err(|error| Error::io(&error))
}

pub(crate) fn clear_dir(dir: &Path) -> Result<(), Error> {
    ensure_private_dir(dir)?;
    for item in fs::read_dir(dir).map_err(|error| Error::io(&error))? {
        remove_if_present(&item.map_err(|error| Error::io(&error))?.path())
            .map_err(|error| Error::io(&error))?;
    }
    sync_dir(dir).map_err(|error| Error::io(&error))
}

pub(crate) fn entry_path(inner: &Inner, digest: &str) -> PathBuf {
    inner.root.join(ENTRIES).join(format!("{digest}.json"))
}

pub(crate) fn blob_path(inner: &Inner, file_name: &str) -> PathBuf {
    inner.root.join(BLOBS).join(file_name)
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
