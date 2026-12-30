use std::{
    fs::{self, Metadata},
    io::Write as _,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::de::DeserializeOwned;
use tempfile::Builder;
use unixd_os::{
    clock::{duration_to_millis, system_time_from_ms},
    private::{
        ensure_private_dir, read_private_file, remove_if_present, sync_dir, sync_file_barrier,
        touch_nofollow,
    },
};

use crate::{
    Cached, Error, Key, Lookup, Validated, Validator,
    entry::{BLOB_ENTRY_MAX_BYTES, RawBlobEntry, RawEntry},
    store::{BLOBS, ENTRIES, Inner, LOCKS, TEMPORARY_SUFFIX},
};

#[derive(Clone, Copy)]
pub(crate) enum ReadMode {
    Unlocked,
    Locked,
}

enum EntryCheck {
    Valid,
    Miss,
    Discard,
}

enum EntryOutcome<T> {
    Hit(Lookup<T>),
    Miss,
    Discard,
}

pub(crate) fn read<T: DeserializeOwned>(
    inner: &Inner,
    key: &Key,
    mode: ReadMode,
) -> Result<Lookup<T>, Error> {
    read_entry(inner, key, mode, |value, _| value)
}

pub(crate) fn read_validated<T: DeserializeOwned>(
    inner: &Inner,
    key: &Key,
    mode: ReadMode,
) -> Result<Lookup<Validated<T>>, Error> {
    read_entry(inner, key, mode, |value, validator| Validated {
        value,
        validator,
    })
}

fn read_entry<T: DeserializeOwned, U>(
    inner: &Inner,
    key: &Key,
    mode: ReadMode,
    wrap: impl FnOnce(T, Option<Validator>) -> U,
) -> Result<Lookup<U>, Error> {
    ensure_private_dir(&inner.root.join(ENTRIES))?;
    let path = entry_path(inner, key.digest());
    let read_limit = inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    let Some((bytes, metadata)) = read_private_file(&path, read_limit)? else {
        return Ok(discard(&path, mode));
    };
    match decode_entry(inner, key, &bytes, &metadata, &path, wrap) {
        EntryOutcome::Hit(lookup) => Ok(lookup),
        EntryOutcome::Miss => Ok(Lookup::Miss),
        EntryOutcome::Discard => Ok(discard(&path, mode)),
    }
}

fn decode_entry<T: DeserializeOwned, U>(
    inner: &Inner,
    key: &Key,
    bytes: &[u8],
    metadata: &Metadata,
    path: &Path,
    wrap: impl FnOnce(T, Option<Validator>) -> U,
) -> EntryOutcome<U> {
    let entry = match serde_json::from_slice::<RawEntry<'_>>(bytes) {
        Ok(entry) => entry,
        Err(_) if serde_json::from_slice::<RawBlobEntry<'_>>(bytes).is_ok() => {
            // Blob sidecars and JSON entries share `entries/<digest>.json`;
            // probing one record type with the other reader must return Miss
            // without deleting it.
            return EntryOutcome::Miss;
        }
        Err(_) => return EntryOutcome::Discard,
    };
    let now = inner.clock.now_ms();
    match validate_raw_entry(&entry, inner, key, metadata.len(), now) {
        EntryCheck::Miss => EntryOutcome::Miss,
        EntryCheck::Discard => EntryOutcome::Discard,
        EntryCheck::Valid => {
            serde_json::from_str::<T>(entry.value.get()).map_or(EntryOutcome::Discard, |value| {
                if now.saturating_sub(modified_ms(metadata))
                    > duration_to_millis(inner.limits.touch_after)
                {
                    let _ = touch_nofollow(path, system_time_from_ms(now));
                }
                let cached = Cached {
                    value: wrap(value, entry.validator),
                    stored_at_ms: entry.stored_at_ms,
                    age_ms: now.saturating_sub(entry.stored_at_ms),
                    source: entry.source,
                };
                EntryOutcome::Hit(
                    if entry.schema == inner.schema && now <= entry.fresh_until_ms {
                        Lookup::Fresh(cached)
                    } else {
                        Lookup::Stale(cached)
                    },
                )
            })
        }
    }
}

fn validate_raw_entry(
    entry: &RawEntry<'_>,
    inner: &Inner,
    key: &Key,
    file_len: u64,
    now: u64,
) -> EntryCheck {
    match (
        file_len > inner.limits.max_entry_bytes,
        entry.schema > inner.schema,
    ) {
        (false, true) => EntryCheck::Miss,
        (false, false)
            if entry.consistent()
                && entry.digest == key.digest()
                && entry.namespace == key.namespace()
                && now <= entry.stale_until_ms =>
        {
            EntryCheck::Valid
        }
        (true, _) | (false, false) => EntryCheck::Discard,
    }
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
    let mut file = Builder::new()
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
