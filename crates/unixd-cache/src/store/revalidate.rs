use std::fs;
use std::path::Path;
use std::sync::Arc;

use unixd_os::clock::duration_to_millis;
use unixd_os::private::{
    ensure_private_dir, read_private_file, remove_if_present, validate_private_dir,
};

use crate::blob::verify_backing_blob;
use crate::entry::{BLOB_ENTRY_MAX_BYTES, RawBlobEntry, RawEntry, Written, WrittenBlob};
use crate::key::FORMAT;
use crate::store::{BLOBS, ENTRIES, KeyLock, entry_path, run_maintenance, write_atomic};
use crate::{Error, Policy, Stored, Validator};

struct HorizonUpdate {
    now: u64,
    fresh_until_ms: u64,
    stale_until_ms: u64,
    policy: Policy,
    validator: Option<Validator>,
}

pub(crate) fn revalidate_entry(
    lock: KeyLock,
    policy: Policy,
    validator: Option<Validator>,
) -> Result<Stored, Error> {
    ensure_private_dir(&lock.inner.root.join(ENTRIES))?;
    let path = entry_path(&lock.inner, lock.key.digest());
    let read_limit = lock.inner.limits.max_entry_bytes.max(BLOB_ENTRY_MAX_BYTES);
    let Some((bytes, _meta)) = read_private_file(&path, read_limit)? else {
        return Err(Error::NotFound);
    };

    let now = lock.inner.clock.now_ms();
    let fresh_until_ms = now.saturating_add(duration_to_millis(policy.fresh));
    let stale_until_ms = fresh_until_ms.saturating_add(duration_to_millis(policy.stale_if_error));
    let horizon = HorizonUpdate {
        now,
        fresh_until_ms,
        stale_until_ms,
        policy,
        validator,
    };

    let serialized = if let Ok(entry) = serde_json::from_slice::<RawEntry<'_>>(&bytes) {
        match revalidate_json(&lock, &entry, horizon)? {
            Ok(bytes) => bytes,
            Err(too_large_bytes) => {
                return Ok(Stored::TooLarge {
                    bytes: too_large_bytes,
                });
            }
        }
    } else if let Ok(entry) = serde_json::from_slice::<RawBlobEntry<'_>>(&bytes) {
        revalidate_blob(&lock, &path, &entry, horizon)?
    } else {
        return Err(Error::NotFound);
    };

    write_atomic(&lock.inner, lock.key.digest(), &serialized)?;
    let inner = Arc::clone(&lock.inner);
    drop(lock);
    Ok(Stored::Written {
        maintenance: run_maintenance(&inner),
    })
}

fn revalidate_json(
    lock: &KeyLock,
    entry: &RawEntry<'_>,
    horizon: HorizonUpdate,
) -> Result<Result<Vec<u8>, u64>, Error> {
    if entry.schema != lock.inner.schema
        || !entry.consistent()
        || entry.digest != lock.key.digest()
        || entry.namespace != lock.key.namespace()
    {
        return Err(Error::NotFound);
    }
    let rewritten = Written {
        format: FORMAT,
        schema: lock.inner.schema,
        namespace: lock.key.namespace(),
        digest: lock.key.digest(),
        stored_at_ms: horizon.now,
        fresh_until_ms: horizon.fresh_until_ms,
        stale_until_ms: horizon.stale_until_ms,
        source: horizon.policy.source,
        validator: merge_validator(entry.validator.clone(), horizon.validator),
        value: entry.value,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the entry, which an error never carries"
    )]
    let out = serde_json::to_vec(&rewritten).map_err(|_| Error::Encode)?;
    let out_len = u64::try_from(out.len()).unwrap_or(u64::MAX);
    if out_len > lock.inner.limits.max_entry_bytes {
        return Ok(Err(out_len));
    }
    Ok(Ok(out))
}

fn revalidate_blob(
    lock: &KeyLock,
    entry_path_ref: &Path,
    entry: &RawBlobEntry<'_>,
    horizon: HorizonUpdate,
) -> Result<Vec<u8>, Error> {
    if entry.schema != lock.inner.schema
        || !entry.consistent()
        || entry.digest != lock.key.digest()
        || entry.namespace != lock.key.namespace()
    {
        return Err(Error::NotFound);
    }
    let blobs_dir = lock.inner.root.join(BLOBS);
    if fs::symlink_metadata(&blobs_dir).is_err() {
        let _ = remove_if_present(entry_path_ref);
        return Err(Error::NotFound);
    }
    validate_private_dir(&blobs_dir)?;
    if !verify_backing_blob(
        &lock.inner,
        &entry.blob.file_name(),
        entry.blob.stored_bytes,
    )? {
        let _ = remove_if_present(entry_path_ref);
        return Err(Error::NotFound);
    }
    let rewritten = WrittenBlob {
        format: FORMAT,
        schema: lock.inner.schema,
        namespace: lock.key.namespace(),
        digest: lock.key.digest(),
        stored_at_ms: horizon.now,
        fresh_until_ms: horizon.fresh_until_ms,
        stale_until_ms: horizon.stale_until_ms,
        source: horizon.policy.source,
        validator: merge_validator(entry.validator.clone(), horizon.validator),
        blob: &entry.blob,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the entry, which an error never carries"
    )]
    serde_json::to_vec(&rewritten).map_err(|_| Error::Encode)
}

fn merge_validator(existing: Option<Validator>, updated: Option<Validator>) -> Option<Validator> {
    match updated {
        Some(next) if next.is_empty() => None,
        Some(next) => Some(next),
        None => existing.filter(|val| !val.is_empty()),
    }
}
