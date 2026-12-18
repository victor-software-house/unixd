//! Regression tests for content-addressed blob GC locking, over-eviction,
//! and cross-kind lookups.

use std::fs::OpenOptions;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use unixd_cache::{BlobOptions, Cache, Compression, Limits, Lookup, Maintenance, Policy, Stored};

use crate::common::{fixture_bytes, key, open, store, store_blob, temp_root};

fn deterministic_payload(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        out.push(u8::try_from((state >> 56) & 0xff).unwrap());
    }
    out
}

#[test]
fn locked_cross_kind_probes_keep_existing_entries() {
    let root = temp_root();
    let (cache, _clock) = open(root.path(), 1, Limits::default());

    let k_blob = key("kind-blob");
    store_blob(
        &cache,
        &k_blob,
        &fixture_bytes("sample.png"),
        BlobOptions::new(),
    );
    assert_eq!(
        cache
            .lock(&k_blob)
            .unwrap()
            .lookup_validated::<String>()
            .unwrap(),
        Lookup::Miss
    );
    assert!(matches!(
        cache.lookup_blob(&k_blob).unwrap(),
        Lookup::Fresh(_)
    ));

    let k_small_json = key("kind-json-small");
    store(&cache, &k_small_json, "hello");
    assert_eq!(
        cache.lock(&k_small_json).unwrap().lookup_blob().unwrap(),
        Lookup::Miss
    );
    assert!(matches!(
        cache.lookup::<String>(&k_small_json).unwrap(),
        Lookup::Fresh(_)
    ));

    // Exceed BLOB_ENTRY_MAX_BYTES (16 KiB) to ensure `read_blob` still spares
    // JSON.
    let k_big_json = key("kind-json-big");
    let big_value = "x".repeat(24 * 1024);
    store(&cache, &k_big_json, &big_value);
    assert_eq!(
        cache.lock(&k_big_json).unwrap().lookup_blob().unwrap(),
        Lookup::Miss
    );
    let Lookup::Fresh(got) = cache.lookup::<String>(&k_big_json).unwrap() else {
        panic!("expected big json entry to remain fresh");
    };
    assert_eq!(got.value, big_value);
}

#[test]
fn expired_large_blobs_do_not_over_evict_live_entries() {
    let large = deterministic_payload(32 * 1024);
    let small = fixture_bytes("sample.png");
    let root = temp_root();
    let (seed_cache, clock) = open(root.path(), 1, Limits::default());

    let k_exp = key("expiring-large");
    seed_cache
        .lock(&k_exp)
        .unwrap()
        .store_bytes(
            &large,
            Policy::new(Duration::from_millis(10), Duration::ZERO),
            BlobOptions::new().with_compression(Compression::None),
        )
        .unwrap();

    let k_live = key("live-small");
    seed_cache
        .lock(&k_live)
        .unwrap()
        .store_bytes(
            &small,
            Policy::new(Duration::from_hours(10), Duration::from_hours(10)),
            BlobOptions::new().with_compression(Compression::None),
        )
        .unwrap();

    // Advance past `k_exp` expiry before enforcing tight `target_bytes`, so
    // `prune()` removes `k_exp` and frees its blob before `evict_lru` measures
    // remaining bytes.
    clock.advance(1_000);
    let tight_limits = Limits {
        hard_bytes: u64::try_from(large.len() + small.len() - 1024).unwrap(),
        target_bytes: u64::try_from(small.len() + 2048).unwrap(),
        hard_entries: 100,
        target_entries: 100,
        unused_after: Duration::from_hours(48),
        sweep_every: Duration::from_hours(48),
        ..Limits::default()
    };
    let tight_cache = Cache::with_clock(root.path(), 1, tight_limits, Arc::clone(&clock)).unwrap();
    let report = tight_cache.prune().unwrap();
    assert_eq!(report.expired_removed, 1);
    assert_eq!(report.capacity_removed, 0);
    assert_eq!(report.after_entries, 1);
    assert!(matches!(
        tight_cache.lookup_blob(&k_live).unwrap(),
        Lookup::Fresh(_)
    ));
}

#[test]
fn concurrent_prune_and_identical_blob_store_never_loses_backing_blob() {
    let payload = deterministic_payload(16 * 1024);
    let root = temp_root();
    let cache = Cache::open(root.path(), 1, Limits::default()).unwrap();
    let short = Policy::new(Duration::ZERO, Duration::ZERO);
    let long = Policy::new(Duration::from_hours(1), Duration::from_hours(1));

    for iteration in 0..8 {
        let expiring = key(&format!("exp-{iteration}"));
        cache
            .lock(&expiring)
            .unwrap()
            .store_bytes(
                &payload,
                short,
                BlobOptions::new().with_compression(Compression::None),
            )
            .unwrap();
        let writer_cache = cache.clone();
        let writer_payload = payload.clone();
        let writer_key = key(&format!("keep-{iteration}"));
        let handle = thread::spawn(move || {
            writer_cache
                .lock(&writer_key)
                .unwrap()
                .store_bytes(
                    &writer_payload,
                    long,
                    BlobOptions::new().with_compression(Compression::None),
                )
                .unwrap();
        });
        cache.prune().unwrap();
        handle.join().unwrap();

        let Lookup::Fresh(found) = cache
            .lookup_blob(&key(&format!("keep-{iteration}")))
            .unwrap()
        else {
            panic!("missing kept blob at iteration {iteration}");
        };
        assert_eq!(found.value.read_bytes().unwrap(), payload);
    }
}

#[test]
fn background_prune_evicts_entries_when_blobs_lock_is_shared() {
    let small = fixture_bytes("sample.png");
    let root = temp_root();
    let limits = Limits {
        hard_entries: 1,
        target_entries: 1,
        sweep_every: Duration::ZERO,
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);
    store_blob(
        &cache,
        &key("old-entry"),
        &small,
        BlobOptions::new().with_compression(Compression::None),
    );
    clock.advance(10);

    // Simulate an active shared `blobs.lock` owner while a maintenance sweep
    // triggers `Wait::Skip`.
    let shared_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.path().join("blobs.lock"))
        .unwrap();
    shared_lock.lock_shared().unwrap();
    clock.advance(10);
    let stored = store_blob(
        &cache,
        &key("new-entry"),
        b"different-payload",
        BlobOptions::new().with_compression(Compression::None),
    );
    drop(shared_lock);

    let Stored::Written {
        maintenance: Maintenance::Pruned(report),
    } = stored
    else {
        panic!("expected background prune to complete while blobs.lock was shared, got {stored:?}");
    };
    assert_eq!(report.capacity_removed, 1);
    assert_eq!(report.after_entries, 1);
    assert!(matches!(
        cache.lookup_blob(&key("new-entry")).unwrap(),
        Lookup::Fresh(_)
    ));
}
