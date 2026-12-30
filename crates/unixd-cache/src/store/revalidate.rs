use std::{path::Path, sync::Arc};

use unixd_os::private::{ensure_private_dir, read_private_file, remove_if_present};

use crate::{
    Error, Policy, Stored, Validator,
    blob::verify_backing_blob,
    entry::{BLOB_ENTRY_MAX_BYTES, RawBlobEntry, RawEntry, Written, WrittenBlob, WrittenMeta},
    store::{ENTRIES, KeyLock, entry_path, run_maintenance, write_atomic},
};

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
    let serialized = if let Ok(entry) = serde_json::from_slice::<RawEntry<'_>>(&bytes) {
        match revalidate_json(&lock, &entry, now, policy, validator)? {
            Ok(bytes) => bytes,
            Err(too_large_bytes) => {
                return Ok(Stored::TooLarge {
                    bytes: too_large_bytes,
                });
            }
        }
    } else if let Ok(entry) = serde_json::from_slice::<RawBlobEntry<'_>>(&bytes) {
        revalidate_blob(&lock, &path, &entry, now, policy, validator)?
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
    now: u64,
    policy: Policy,
    validator: Option<Validator>,
) -> Result<Result<Vec<u8>, u64>, Error> {
    if entry.schema != lock.inner.schema
        || !entry.consistent()
        || entry.digest != lock.key.digest()
        || entry.namespace != lock.key.namespace()
    {
        return Err(Error::NotFound);
    }
    let rewritten = Written {
        meta: WrittenMeta::new(
            lock.inner.schema,
            &lock.key,
            now,
            policy,
            merge_validator(entry.validator.clone(), validator),
        ),
        value: entry.value,
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "the serializer error can quote the entry, which an error never carries"
    )]
    let out = serde_json::to_vec(&rewritten).map_err(|_| Error::Encode)?;
    let out_len = u64::try_from(out.len()).unwrap_or(u64::MAX);
    Ok(if out_len > lock.inner.limits.max_entry_bytes { Err(out_len) } else { Ok(out) })
}

fn revalidate_blob(
    lock: &KeyLock,
    entry_path_ref: &Path,
    entry: &RawBlobEntry<'_>,
    now: u64,
    policy: Policy,
    validator: Option<Validator>,
) -> Result<Vec<u8>, Error> {
    if entry.schema != lock.inner.schema
        || !entry.consistent()
        || entry.digest != lock.key.digest()
        || entry.namespace != lock.key.namespace()
    {
        return Err(Error::NotFound);
    }
    if verify_backing_blob(
        &lock.inner,
        &entry.blob.file_name(),
        entry.blob.stored_bytes,
    )? {
        let rewritten = WrittenBlob {
            meta: WrittenMeta::new(
                lock.inner.schema,
                &lock.key,
                now,
                policy,
                merge_validator(entry.validator.clone(), validator),
            ),
            blob: &entry.blob,
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "the serializer error can quote the entry, which an error never carries"
        )]
        serde_json::to_vec(&rewritten).map_err(|_| Error::Encode)
    } else {
        let _ = remove_if_present(entry_path_ref);
        Err(Error::NotFound)
    }
}

fn merge_validator(existing: Option<Validator>, updated: Option<Validator>) -> Option<Validator> {
    match updated {
        Some(next) if next.is_empty() => None,
        Some(next) => Some(next),
        None => existing.filter(|val| !val.is_empty()),
    }
}
