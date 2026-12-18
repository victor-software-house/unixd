//! Content-addressed binary blobs, adaptive compression, zero-rewrite
//! revalidation, and unified blob garbage collection.

use std::io::{Cursor, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rstest::rstest;
use unixd_cache::{
    BlobOptions, Clock as _, Compression, Encoding, Error, Key, Limits, Lookup, Maintenance,
    Policy, Source, Stored, Validator,
};

use crate::common::{
    create_dir, fixture_bytes, inode_and_mtime, key, list_files, open, remove_file, store,
    store_blob, temp_root, write_bytes_at,
};

fn pseudo_random_bytes(len: usize) -> Vec<u8> {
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

#[rstest]
#[case::json_auto_compresses(
    "sample.json",
    Compression::Auto,
    Some("application/json; charset=utf-8"),
    cfg!(feature = "lz4")
)]
#[case::json_none_stays_identity("sample.json", Compression::None, Some("application/json"), false)]
#[case::png_auto_skips_compression("sample.png", Compression::Auto, Some("image/png"), false)]
#[case::png_sniffed_without_mime_skips("sample.png", Compression::Auto, None, false)]
#[case::zip_auto_skips_compression("sample.zip", Compression::Auto, Some("application/zip"), false)]
#[case::png_force_compresses(
    "sample.png",
    Compression::Force,
    Some("image/png"),
    cfg!(feature = "lz4")
)]
fn adaptive_codec_matrix(
    #[case] fixture: &str,
    #[case] compression: Compression,
    #[case] content_type: Option<&str>,
    #[case] expect_lz4: bool,
) {
    let payload = fixture_bytes(fixture);
    let root = temp_root();
    let (cache, _clock) = open(root.path(), 1, Limits::default());
    let k = Key::builder("asset")
        .part("fixture", fixture)
        .unwrap()
        .part("mode", format!("{compression:?}-{content_type:?}"))
        .unwrap()
        .build();

    let mut validator = Validator::new().with_etag(r#""v1""#);
    if let Some(mime) = content_type {
        validator = validator.with_content_type(mime);
    }
    let opts = BlobOptions::new()
        .with_compression(compression)
        .with_validator(validator);
    assert!(matches!(
        store_blob(&cache, &k, &payload, opts),
        Stored::Written { maintenance: _ }
    ));

    let Lookup::Fresh(cached) = cache.lookup_blob(&k).unwrap() else {
        panic!("expected fresh blob");
    };
    let blob = cached.value;
    let expected_encoding = if expect_lz4 { Encoding::Lz4 } else { Encoding::Identity };
    assert_eq!(blob.encoding(), expected_encoding);
    assert_eq!(
        blob.uncompressed_bytes(),
        u64::try_from(payload.len()).unwrap()
    );
    if matches!(compression, Compression::Auto) && expect_lz4 {
        assert!(blob.stored_bytes() < blob.uncompressed_bytes() * 85 / 100);
    }
    if expect_lz4 {
        assert!(blob.raw_path().is_none());
    } else {
        assert_eq!(blob.stored_bytes(), blob.uncompressed_bytes());
        assert!(blob.raw_path().is_some_and(Path::exists));
    }
    assert_eq!(blob.read_bytes().unwrap(), payload);

    let mut streamed = Vec::new();
    blob.open().unwrap().read_to_end(&mut streamed).unwrap();
    assert_eq!(streamed, payload);
}

#[test]
fn tiny_and_incompressible_payloads_stay_identity() {
    let root = temp_root();
    let (cache, _clock) = open(root.path(), 1, Limits::default());

    let tiny = br#"{"tiny":true}"#;
    let k_tiny = key("tiny");
    store_blob(&cache, &k_tiny, tiny, BlobOptions::new());
    let Lookup::Fresh(tiny_blob) = cache.lookup_blob(&k_tiny).unwrap() else {
        panic!("expected tiny blob");
    };
    assert_eq!(tiny_blob.value.encoding(), Encoding::Identity);
    assert!(tiny_blob.value.raw_path().is_some());

    let random = pseudo_random_bytes(32 * 1024);
    let k_rand = key("random");
    store_blob(
        &cache,
        &k_rand,
        &random,
        BlobOptions::new()
            .with_validator(Validator::new().with_content_type("application/octet-stream")),
    );
    let Lookup::Fresh(rand_blob) = cache.lookup_blob(&k_rand).unwrap() else {
        panic!("expected random blob");
    };
    assert_eq!(rand_blob.value.encoding(), Encoding::Identity);
    assert_eq!(rand_blob.value.read_bytes().unwrap(), random);
}

#[test]
fn streaming_multi_chunk_blob_verifies_digest_and_deduplicates() {
    let base = fixture_bytes("sample.json");
    let mut big = Vec::with_capacity(90 * 1024);
    while big.len() < 80 * 1024 {
        big.extend_from_slice(&base);
    }

    let root = temp_root();
    let (cache, _clock) = open(root.path(), 1, Limits::default());
    let policy = Policy::new(Duration::from_mins(5), Duration::from_hours(1));

    let k1 = key("big-1");
    cache
        .lock(&k1)
        .unwrap()
        .store_reader(Cursor::new(big.clone()), policy, BlobOptions::new())
        .unwrap();
    let Lookup::Fresh(first) = cache.lookup_blob(&k1).unwrap() else {
        panic!("expected first blob");
    };
    let want_sha = first.value.sha256().to_owned();

    let k2 = key("big-2");
    cache
        .lock(&k2)
        .unwrap()
        .store_reader(
            Cursor::new(big.clone()),
            policy,
            BlobOptions::new().with_expected_sha256(want_sha.to_ascii_uppercase()),
        )
        .unwrap();
    let Lookup::Fresh(second) = cache.lookup_blob(&k2).unwrap() else {
        panic!("expected second blob");
    };
    assert_eq!(first.value.sha256(), second.value.sha256());

    let blob_files = list_files(&root.path().join("blobs"));
    assert_eq!(blob_files.len(), 1, "identical blobs must deduplicate");
    assert_eq!(cache.usage().unwrap().entries, 2);

    // Mismatched expected SHA-256 fails without committing a blob or leaving
    // `.tmp`.
    let k_bad = key("bad-digest");
    let err = cache
        .lock(&k_bad)
        .unwrap()
        .store_reader(
            Cursor::new(b"tampered bytes".to_vec()),
            policy,
            BlobOptions::new().with_expected_sha256("0".repeat(64)),
        )
        .unwrap_err();
    assert_eq!(err, Error::DigestMismatch);
    assert_eq!(cache.lookup_blob(&k_bad).unwrap(), Lookup::Miss);
    assert_eq!(list_files(&root.path().join("blobs")).len(), 1);
}

#[test]
fn oversized_blob_stream_returns_too_large_and_leaves_no_temp_file() {
    let root = temp_root();
    let limits = Limits {
        max_entry_bytes: 1024,
        ..Limits::default()
    };
    let (cache, _clock) = open(root.path(), 1, limits);
    let policy = Policy::new(Duration::from_mins(1), Duration::from_mins(5));

    let k = key("too-big");
    let res = cache
        .lock(&k)
        .unwrap()
        .store_reader(Cursor::new(vec![b'a'; 2048]), policy, BlobOptions::new())
        .unwrap();
    assert!(matches!(res, Stored::TooLarge { bytes } if bytes > 1024));
    assert_eq!(cache.lookup_blob(&k).unwrap(), Lookup::Miss);
    assert_eq!(
        list_files(&root.path().join("blobs")),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn revalidate_extends_blob_and_json_horizons_without_rewriting_blob() {
    let payload = fixture_bytes("sample.png");
    let root = temp_root();
    let (cache, clock) = open(root.path(), 1, Limits::default());

    let bk = key("reval-blob");
    store_blob(
        &cache,
        &bk,
        &payload,
        BlobOptions::new()
            .with_compression(Compression::None)
            .with_validator(
                Validator::new()
                    .with_etag(r#""e1""#)
                    .with_content_type("image/png"),
            ),
    );
    let Lookup::Fresh(initial) = cache.lookup_blob(&bk).unwrap() else {
        panic!("expected fresh blob");
    };
    let raw_path = initial.value.raw_path().unwrap().to_path_buf();
    let before_stat = inode_and_mtime(&raw_path);

    let jk = key("reval-json");
    cache
        .lock(&jk)
        .unwrap()
        .store_with_validator(
            &String::from("payload-v1"),
            Policy::new(Duration::from_mins(1), Duration::from_hours(1)),
            Validator::new().with_etag(r#""j1""#),
        )
        .unwrap();

    clock.advance(60_001);
    assert!(matches!(cache.lookup_blob(&bk).unwrap(), Lookup::Stale(_)));
    assert!(matches!(
        cache.lookup_validated::<String>(&jk).unwrap(),
        Lookup::Stale(_)
    ));

    let next_policy = Policy::from_cache_control(Duration::from_mins(10), Duration::from_hours(2));
    cache
        .lock(&bk)
        .unwrap()
        .revalidate(
            next_policy,
            Some(
                Validator::new()
                    .with_etag(r#""e2""#)
                    .with_content_type("image/png"),
            ),
        )
        .unwrap();
    cache
        .lock(&jk)
        .unwrap()
        .revalidate(next_policy, None)
        .unwrap();

    let Lookup::Fresh(after_blob) = cache.lookup_blob(&bk).unwrap() else {
        panic!("expected revalidated fresh blob");
    };
    assert_eq!(
        after_blob.value.validator().and_then(|v| v.etag.as_deref()),
        Some(r#""e2""#)
    );
    assert_eq!(after_blob.source, Source::CacheControl);
    assert_eq!(inode_and_mtime(&raw_path), before_stat);

    let Lookup::Fresh(after_json) = cache.lookup_validated::<String>(&jk).unwrap() else {
        panic!("expected revalidated fresh json");
    };
    assert_eq!(after_json.value.value, "payload-v1");
    assert_eq!(
        after_json
            .value
            .validator
            .as_ref()
            .and_then(|v| v.etag.as_deref()),
        Some(r#""j1""#)
    );

    // Deleting the backing blob makes revalidate return Error::NotFound.
    remove_file(&raw_path);
    assert_eq!(
        cache.lock(&bk).unwrap().revalidate(next_policy, None),
        Err(Error::NotFound)
    );
    assert_eq!(
        cache
            .lock(&key("missing"))
            .unwrap()
            .revalidate(next_policy, None),
        Err(Error::NotFound)
    );
}

#[test]
fn shared_blob_refcount_grace_window_and_lru_gc() {
    let png = fixture_bytes("sample.png");
    let big_random = pseudo_random_bytes(png.len() * 2);
    let root = temp_root();
    let limits = Limits {
        hard_bytes: u64::try_from(big_random.len() + png.len() / 2).unwrap(),
        target_bytes: u64::try_from(big_random.len() + 1024).unwrap(),
        hard_entries: 100,
        target_entries: 100,
        unused_after: Duration::from_hours(48),
        sweep_every: Duration::from_hours(48),
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);

    // Store two distinct keys referencing the same blob `png`.
    let k1 = key("shared-1");
    let k2 = key("shared-2");
    cache
        .lock(&k1)
        .unwrap()
        .store_bytes(
            &png,
            Policy::new(Duration::from_mins(1), Duration::from_mins(1)),
            BlobOptions::new().with_compression(Compression::None),
        )
        .unwrap();
    clock.advance(5_000);
    cache
        .lock(&k2)
        .unwrap()
        .store_bytes(
            &png,
            Policy::new(Duration::from_hours(10), Duration::from_hours(10)),
            BlobOptions::new().with_compression(Compression::None),
        )
        .unwrap();

    // Advance past k1 expiry while k2 remains fresh; prune removes k1 only,
    // keeping the blob.
    clock.advance(120_000);
    let prune1 = cache.prune().unwrap();
    assert_eq!(prune1.expired_removed, 1);
    assert_eq!(prune1.after_entries, 1);
    assert_eq!(list_files(&root.path().join("blobs")).len(), 1);
    assert!(matches!(cache.lookup_blob(&k2).unwrap(), Lookup::Fresh(_)));

    // Store a larger random blob `k3` to cross hard_bytes; k2 (older) is
    // evicted while k3 stays.
    clock.advance(5_000);
    let k3 = key("evictor");
    let stored = store_blob(&cache, &k3, &big_random, BlobOptions::new());
    assert!(matches!(
        stored,
        Stored::Written {
            maintenance: Maintenance::Pruned(_)
        }
    ));
    // k2 (older) was evicted by LRU, freeing both k2 and `png`, while k3
    // remains.
    assert_eq!(cache.lookup_blob(&k2).unwrap(), Lookup::Miss);
    assert!(matches!(cache.lookup_blob(&k3).unwrap(), Lookup::Fresh(_)));
    assert_eq!(list_files(&root.path().join("blobs")).len(), 1);

    // An orphan blob younger than 60s survives, then disappears once past 60s
    // grace.
    let orphan = root
        .path()
        .join("blobs")
        .join(format!("{}.bin", "a".repeat(64)));
    write_bytes_at(&orphan, b"orphan", clock.now_ms());
    write_bytes_at(
        &root
            .path()
            .join("blobs")
            .join(format!(".{}.99.tmp", "b".repeat(64))),
        b"partial",
        clock.now_ms(),
    );
    let prune2 = cache.prune().unwrap();
    assert_eq!(prune2.temporary_removed, 1);
    assert!(orphan.exists(), "young orphan inside 60s grace must remain");

    clock.advance(60_001);
    cache.prune().unwrap();
    assert!(
        !orphan.exists(),
        "stale orphan past 60s grace must be swept"
    );

    cache.clear().unwrap();
    assert_eq!(cache.usage().unwrap().entries, 0);
    assert_eq!(cache.usage().unwrap().bytes, 0);
}

#[test]
fn clear_and_json_usage_ignore_foreign_dirs_gracefully() {
    let root = temp_root();
    let (cache, _clock) = open(root.path(), 1, Limits::default());
    store(&cache, &key("plain"), "ok");
    create_dir(&root.path().join("entries").join("ignored"));
    assert_eq!(cache.usage().unwrap().entries, 1);
    cache.clear().unwrap();
    assert_eq!(cache.usage().unwrap().entries, 0);
}
