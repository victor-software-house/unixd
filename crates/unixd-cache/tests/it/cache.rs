//! Behaviour of the cache on a real filesystem.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{env, fs, io, thread};

use rstest::rstest;
use unixd_cache::{
    Cache, Error, Failure, Key, Limits, Lookup, Maintenance, Policy, Source, Stored,
};

use crate::common::{
    self, START_MS, create_dir, create_dir_all, key, open, store, temp_root, write_bytes,
};

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[rstest]
#[case::timeout(Failure::Timeout, true)]
#[case::network(Failure::Network, true)]
#[case::rate_limit(Failure::Status(429), true)]
#[case::internal_error(Failure::Status(500), true)]
#[case::unavailable(Failure::Status(503), true)]
#[case::gateway_end(Failure::Status(599), true)]
#[case::unauthorized(Failure::Status(401), false)]
#[case::forbidden(Failure::Status(403), false)]
#[case::not_found(Failure::Status(404), false)]
#[case::bad_request(Failure::Status(400), false)]
#[case::ok(Failure::Status(200), false)]
#[case::invalid_json(Failure::InvalidJson, false)]
#[case::schema_mismatch(Failure::SchemaMismatch, false)]
fn only_transient_failures_serve_stale(#[case] failure: Failure, #[case] expected: bool) {
    assert_eq!(failure.serves_stale(), expected, "{failure:?}");
}

#[test]
fn duplicate_part_is_refused() {
    let duplicate = Key::builder("search")
        .part("query", "a")
        .unwrap()
        .part("query", "b");
    assert!(matches!(duplicate, Err(Error::DuplicateKeyPart(_))));
}

#[test]
fn part_order_does_not_change_the_key() {
    let first = Key::builder("search")
        .part("query", "rust")
        .unwrap()
        .part("limit", "10")
        .unwrap()
        .build();
    let second = Key::builder("search")
        .part("limit", "10")
        .unwrap()
        .part("query", "rust")
        .unwrap()
        .build();
    assert_eq!(first, second);
    assert_eq!(first.digest().len(), 64);
}

#[test]
fn part_boundaries_and_namespaces_change_the_key() {
    let joined = Key::builder("n").part("a", "bc").unwrap().build();
    let split = Key::builder("n").part("ab", "c").unwrap().build();
    assert_ne!(joined, split);
    assert_ne!(
        key("rust"),
        Key::builder("fetch").part("query", "rust").unwrap().build()
    );
}

#[test]
fn fresh_then_stale_then_miss() {
    let root = temp_root();
    let (cache, clock) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);

    store(&cache, &key, "result");
    let Lookup::Fresh(cached) = cache.lookup::<String>(&key).unwrap() else {
        panic!("expected fresh");
    };
    assert_eq!(cached.value, "result");
    assert_eq!(cached.stored_at_ms, START_MS);
    assert_eq!(cached.source, Source::CallerDefault);

    clock.advance(60_000);
    assert!(matches!(
        cache.lookup::<String>(&key).unwrap(),
        Lookup::Fresh(_)
    ));
    clock.advance(1);
    let Lookup::Stale(cached) = cache.lookup::<String>(&key).unwrap() else {
        panic!("expected stale");
    };
    assert_eq!(cached.age_ms, 60_001);

    clock.advance(3_600_000);
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);
    assert!(cache.entry_path(&key).exists());
    assert_eq!(cache.prune().unwrap().expired_removed, 1);
    assert!(!cache.entry_path(&key).exists());
}

#[test]
fn cache_control_source_is_kept() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    cache
        .lock(&key)
        .unwrap()
        .store(
            "result",
            Policy::from_cache_control(Duration::from_secs(5), Duration::ZERO),
        )
        .unwrap();
    let Lookup::Fresh(cached) = cache.lookup::<String>(&key).unwrap() else {
        panic!("expected fresh");
    };
    assert_eq!(cached.source, Source::CacheControl);
}

#[test]
fn older_schema_is_stale_and_newer_schema_is_ignored() {
    let root = temp_root();
    let key = key("rust");
    let (old, _) = open(root.path(), 1, Limits::default());
    store(&old, &key, "v1");

    let (new, _) = open(root.path(), 2, Limits::default());
    assert!(matches!(
        new.lookup::<String>(&key).unwrap(),
        Lookup::Stale(_)
    ));
    store(&new, &key, "v2");
    assert!(matches!(
        new.lookup::<String>(&key).unwrap(),
        Lookup::Fresh(_)
    ));

    assert_eq!(old.lookup::<String>(&key).unwrap(), Lookup::Miss);
    assert!(old.entry_path(&key).exists());
    assert_eq!(
        old.lock(&key).unwrap().lookup::<String>().unwrap(),
        Lookup::Miss
    );
    assert!(old.entry_path(&key).exists());
    old.prune().unwrap();
    assert!(old.entry_path(&key).exists());
}

#[test]
fn unlocked_lookup_keeps_and_locked_lookup_removes_invalid_entries() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    write_bytes(&cache.entry_path(&key), b"{not json");
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);
    assert!(cache.entry_path(&key).exists());
    assert_eq!(
        cache.lock(&key).unwrap().lookup::<String>().unwrap(),
        Lookup::Miss
    );
    assert!(!cache.entry_path(&key).exists());

    store(&cache, &key, "text");
    assert_eq!(
        cache.lock(&key).unwrap().lookup::<u64>().unwrap(),
        Lookup::Miss
    );
    assert!(!cache.entry_path(&key).exists());

    let other = common::key("other");
    store(&cache, &other, "other");
    fs::rename(cache.entry_path(&other), cache.entry_path(&key)).unwrap();
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);

    let path = cache.entry_path(&key);
    fs::remove_file(&path).unwrap();
    symlink(cache.entry_path(&other), &path).unwrap();
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);
    fs::symlink_metadata(&path).unwrap();
    assert_eq!(
        cache.lock(&key).unwrap().lookup::<String>().unwrap(),
        Lookup::Miss
    );
    assert_eq!(
        fs::symlink_metadata(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    let short = root.path().join("s");
    let socket = UnixListener::bind(&short).unwrap();
    fs::rename(&short, &path).unwrap();
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);
    fs::symlink_metadata(&path).unwrap();
    assert_eq!(
        cache.lock(&key).unwrap().lookup::<String>().unwrap(),
        Lookup::Miss
    );
    assert_eq!(
        fs::symlink_metadata(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    drop(socket);
}

#[test]
fn concurrent_opens_of_a_new_root_all_succeed() {
    for _ in 0..50 {
        let root = temp_root();
        let path = root.path().join("cache");
        let opens: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                thread::spawn(move || Cache::open(&path, 1, Limits::default()).map(drop))
            })
            .collect();
        for open in opens {
            assert_eq!(open.join().unwrap(), Ok(()));
        }
    }
}

#[test]
fn a_target_above_its_hard_cap_prunes_to_the_cap() {
    let root = temp_root();
    let limits = Limits {
        hard_entries: 1,
        ..Limits::default()
    };
    let (cache, _) = open(root.path(), 1, limits);
    store(&cache, &key("first"), "one");
    store(&cache, &key("second"), "two");
    assert_eq!(cache.usage().unwrap().entries, 1);
}

#[test]
fn prune_removes_leftover_temporary_files() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    store(&cache, &key, "result");
    let leftover = root
        .path()
        .join("entries")
        .join(format!(".{}.abc123.tmp", key.digest()));
    write_bytes(&leftover, br#"{"partial"#);

    assert!(matches!(
        cache.lookup::<String>(&key).unwrap(),
        Lookup::Fresh(_)
    ));
    let prune = cache.prune().unwrap();
    assert_eq!(prune.temporary_removed, 1);
    assert!(!leftover.exists());
    assert!(matches!(
        cache.lookup::<String>(&key).unwrap(),
        Lookup::Fresh(_)
    ));
}

#[test]
fn prune_removes_expired_before_oldest() {
    let root = temp_root();
    let limits = Limits {
        hard_entries: 10,
        target_entries: 8,
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);
    let expiring = key("expiring");
    cache
        .lock(&expiring)
        .unwrap()
        .store("x", Policy::new(Duration::from_millis(1), Duration::ZERO))
        .unwrap();
    clock.advance(10);

    let keys: Vec<Key> = (0..10).map(|index| key(&format!("q{index}"))).collect();
    let mut last = None;
    for key in &keys {
        clock.advance(1);
        last = Some(store(&cache, key, "value"));
    }

    let Some(Stored::Written {
        maintenance: Maintenance::Pruned(prune),
    }) = last
    else {
        panic!("expected a prune, got {last:?}");
    };
    assert_eq!(prune.before_entries, 11);
    assert_eq!(prune.expired_removed, 1);
    assert_eq!(prune.capacity_removed, 2);
    assert_eq!(prune.after_entries, 8);
    assert_eq!(cache.usage().unwrap().entries, 8);
    for removed in &keys[..2] {
        assert_eq!(cache.lookup::<String>(removed).unwrap(), Lookup::Miss);
    }
    for kept in &keys[2..] {
        assert!(matches!(
            cache.lookup::<String>(kept).unwrap(),
            Lookup::Fresh(_)
        ));
    }
}

#[test]
fn write_under_the_cap_needs_no_prune() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    assert_eq!(
        store(&cache, &key("rust"), "value"),
        Stored::Written {
            maintenance: Maintenance::NotNeeded
        }
    );
}

#[test]
fn oversized_entry_is_not_stored() {
    let root = temp_root();
    let limits = Limits {
        max_entry_bytes: 256,
        ..Limits::default()
    };
    let (cache, _) = open(root.path(), 1, limits);
    let key = key("rust");
    let stored = store(&cache, &key, &"x".repeat(1024));
    assert!(matches!(stored, Stored::TooLarge { bytes } if bytes > 1024));
    assert_eq!(cache.lookup::<String>(&key).unwrap(), Lookup::Miss);
}

#[test]
fn clear_removes_every_entry() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    store(&cache, &key("a"), "a");
    store(&cache, &key("b"), "b");
    assert_eq!(cache.usage().unwrap().entries, 2);
    cache.clear().unwrap();
    assert_eq!(cache.usage().unwrap().entries, 0);
}

#[test]
fn files_and_directories_are_private() {
    let root = temp_root();
    let cache_root = root.path().join("nested").join("cache");
    let (cache, _) = open(&cache_root, 1, Limits::default());
    let key = key("rust");
    store(&cache, &key, "result");

    assert_eq!(mode(&cache_root), 0o700);
    assert_eq!(mode(&cache_root.join("entries")), 0o700);
    assert_eq!(mode(&cache_root.join("locks")), 0o700);
    assert_eq!(mode(&cache.entry_path(&key)), 0o600);
    assert_eq!(mode(&cache_root.join("maintenance.lock")), 0o600);
    assert_eq!(mode(&cache_root.join("CACHEDIR.TAG")), 0o600);
    assert!(
        fs::read_to_string(cache_root.join("CACHEDIR.TAG"))
            .unwrap()
            .starts_with("Signature: 8a477f597d28d172789f06886806bc55")
    );
}

#[test]
fn symlinked_root_is_refused() {
    let root = temp_root();
    let real = root.path().join("real");
    create_dir(&real);
    let link = root.path().join("link");
    symlink(&real, &link).unwrap();
    assert_eq!(
        Cache::open(&link, 1, Limits::default()).unwrap_err(),
        Error::UnsafeRoot
    );
}

#[test]
fn symlinked_entries_directory_is_refused() {
    let root = temp_root();
    let cache_root = root.path().join("cache");
    let elsewhere = root.path().join("elsewhere");
    create_dir_all(&cache_root);
    create_dir(&elsewhere);
    symlink(&elsewhere, cache_root.join("entries")).unwrap();
    assert_eq!(
        Cache::open(&cache_root, 1, Limits::default()).unwrap_err(),
        Error::UnsafeRoot
    );
}

#[test]
fn limits_read_from_a_config_with_defaults_for_the_rest() {
    let limits: Limits =
        serde_json::from_str(r#"{"hard_entries": 50, "unused_after": "7d", "touch_after": "10m"}"#)
            .unwrap();
    assert_eq!(limits.hard_entries, 50);
    assert_eq!(limits.unused_after, Duration::from_hours(7 * 24));
    assert_eq!(limits.touch_after, Duration::from_mins(10));
    assert_eq!(limits.hard_bytes, Limits::default().hard_bytes);
    assert!(
        serde_json::from_str::<Limits>(r#"{"hard_entires": 50}"#)
            .unwrap_err()
            .is_data()
    );
    assert!(
        serde_json::from_str::<Limits>(r#"{"touch_after": "-5s"}"#)
            .unwrap_err()
            .is_data()
    );
}

#[test]
fn default_root_is_a_per_user_cache_directory() {
    let root = unixd_cache::default_root("unixd-test").unwrap();
    assert!(root.is_absolute());
    assert!(root.ends_with("unixd-test"));
    if cfg!(target_os = "macos") {
        assert!(root.ends_with("Library/Caches/unixd-test"));
    }
}

#[test]
fn default_root_subprocess_probe() {
    if let Some(expect) = env::var_os("UNIXD_CACHE_EXPECT") {
        let expect = (!expect.is_empty()).then(|| PathBuf::from(expect));
        assert_eq!(unixd_cache::default_root("unixd-test"), expect);
    }
}

#[rstest]
#[case::empty_home("", None, "")]
#[case::relative_home("relative/home", None, "")]
#[cfg_attr(
    not(target_os = "macos"),
    case::xdg_absolute("relative/home", Some("/xdg"), "/xdg/unixd-test")
)]
#[cfg_attr(
    not(target_os = "macos"),
    case::xdg_relative("/home/u", Some("relative/xdg"), "/home/u/.cache/unixd-test")
)]
fn default_root_ignores_an_empty_or_relative_base(
    #[case] home: &str,
    #[case] xdg: Option<&str>,
    #[case] expect: &str,
) {
    const NAME: &str = "cache::default_root_subprocess_probe";
    let mut child = Command::new(env::current_exe().unwrap());
    child
        .args(["--exact", NAME])
        .env("UNIXD_CACHE_EXPECT", expect)
        .env("HOME", home)
        .env_remove("XDG_CACHE_HOME");
    if let Some(xdg) = xdg {
        child.env("XDG_CACHE_HOME", xdg);
    }
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let case = format!("HOME={home:?} XDG_CACHE_HOME={xdg:?}");
    assert!(output.status.success(), "{case}: {stdout}");
    assert!(stdout.contains("1 passed"), "{case}: {stdout}");
}

#[test]
fn namespace_with_json_escapes_round_trips() {
    let root = temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let ns: String = serde_json::from_str(include_str!("fixtures/escaped_namespace.json")).unwrap();
    let escaped = Key::builder(ns).part("k", "v").unwrap().build();
    store(&cache, &escaped, "ok");

    let Lookup::Fresh(found) = cache.lookup::<String>(&escaped).unwrap() else {
        panic!("expected fresh hit for escaped namespace");
    };
    assert_eq!(found.value, "ok");

    let locked = cache.lock(&escaped).unwrap();
    let Lookup::Fresh(locked_found) = locked.lookup::<String>().unwrap() else {
        panic!("expected locked fresh hit for escaped namespace");
    };
    assert_eq!(locked_found.value, "ok");
}
