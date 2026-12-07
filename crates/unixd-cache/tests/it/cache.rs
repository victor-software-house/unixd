//! Behaviour of the cache on a real filesystem.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use std::{env, fs, io, thread};

use unixd_cache::{
    Cache, Clock, Error, Failure, Key, Limits, Lookup, Maintenance, Policy, Source, Stored,
};

struct ManualClock(AtomicU64);

impl ManualClock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

const START_MS: u64 = 1_000_000;
const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

fn open(root: &Path, schema: u32, limits: Limits) -> (Cache, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock(AtomicU64::new(START_MS)));
    let cache = Cache::with_clock(root, schema, limits, Arc::clone(&clock)).unwrap();
    (cache, clock)
}

fn key(query: &str) -> Key {
    Key::builder("search").part("query", query).unwrap().build()
}

fn minute_then_hour() -> Policy {
    Policy::new(Duration::from_mins(1), Duration::from_hours(1))
}

fn store(cache: &Cache, key: &Key, value: &str) -> Stored {
    cache
        .lock(key)
        .unwrap()
        .store(value, minute_then_hour())
        .unwrap()
}

fn store_for_a_year(cache: &Cache, key: &Key, value: &str) -> Stored {
    cache
        .lock(key)
        .unwrap()
        .store(
            value,
            Policy::new(Duration::from_hours(365 * 24), Duration::ZERO),
        )
        .unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn only_transient_failures_serve_stale() {
    for failure in [
        Failure::Timeout,
        Failure::Network,
        Failure::Status(429),
        Failure::Status(500),
        Failure::Status(503),
        Failure::Status(599),
    ] {
        assert!(failure.serves_stale(), "{failure:?}");
    }
    for failure in [
        Failure::Status(401),
        Failure::Status(403),
        Failure::Status(404),
        Failure::Status(400),
        Failure::Status(200),
        Failure::InvalidJson,
        Failure::SchemaMismatch,
    ] {
        assert!(!failure.serves_stale(), "{failure:?}");
    }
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    crate::common::write_bytes(&cache.entry_path(&key), b"{not json");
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

    let other = self::key("other");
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
        let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    store(&cache, &key, "result");
    let leftover = root
        .path()
        .join("entries")
        .join(format!(".{}.abc123.tmp", key.digest()));
    crate::common::write_bytes(&leftover, br#"{"partial"#);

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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    store(&cache, &key("a"), "a");
    store(&cache, &key("b"), "b");
    assert_eq!(cache.usage().unwrap().entries, 2);
    cache.clear().unwrap();
    assert_eq!(cache.usage().unwrap().entries, 0);
}

#[test]
fn files_and_directories_are_private() {
    let root = crate::common::temp_root();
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
    let root = crate::common::temp_root();
    let real = root.path().join("real");
    crate::common::create_dir(&real);
    let link = root.path().join("link");
    symlink(&real, &link).unwrap();
    assert_eq!(
        Cache::open(&link, 1, Limits::default()).unwrap_err(),
        Error::UnsafeRoot
    );
}

#[test]
fn symlinked_entries_directory_is_refused() {
    let root = crate::common::temp_root();
    let cache_root = root.path().join("cache");
    let elsewhere = root.path().join("elsewhere");
    crate::common::create_dir_all(&cache_root);
    crate::common::create_dir(&elsewhere);
    symlink(&elsewhere, cache_root.join("entries")).unwrap();
    assert_eq!(
        Cache::open(&cache_root, 1, Limits::default()).unwrap_err(),
        Error::UnsafeRoot
    );
}

#[test]
fn a_key_lock_excludes_a_second_holder() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let key = key("rust");
    let held = cache.lock(&key).unwrap();

    let (sender, receiver) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let lock = cache.lock(&key).unwrap();
        let seen = lock.lookup::<String>().unwrap();
        sender.send(()).unwrap();
        seen
    });

    assert_eq!(
        receiver.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    held.store("from the first holder", minute_then_hour())
        .unwrap();
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    let Lookup::Fresh(cached) = waiter.join().unwrap() else {
        panic!("expected the first holder's entry");
    };
    assert_eq!(cached.value, "from the first holder");
}

#[test]
fn different_keys_do_not_block_each_other() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let _first = cache.lock(&key("a")).unwrap();
    let second = cache.lock(&key("b")).unwrap();
    second.store("b", minute_then_hour()).unwrap();
}

#[test]
fn relative_root_is_made_absolute() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    assert!(cache.root().is_absolute());
}

#[test]
fn store_over_the_cap_prunes_while_another_key_is_locked() {
    let root = crate::common::temp_root();
    let limits = Limits {
        hard_entries: 1,
        target_entries: 1,
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);
    store(&cache, &key("a"), "a");
    let held = cache.lock(&key("b")).unwrap();
    clock.advance(1);
    let stored = store(&cache, &key("c"), "c");
    assert!(matches!(
        stored,
        Stored::Written {
            maintenance: Maintenance::Pruned(_)
        }
    ));
    assert_eq!(cache.lookup::<String>(&key("a")).unwrap(), Lookup::Miss);
    drop(held);
}

#[test]
fn prune_skips_a_held_key() {
    let root = crate::common::temp_root();
    let limits = Limits {
        hard_entries: 1,
        target_entries: 1,
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);
    store(&cache, &key("old"), "old");
    let held = cache.lock(&key("old")).unwrap();
    clock.advance(1);
    store(&cache, &key("new"), "new");
    assert!(matches!(held.lookup::<String>().unwrap(), Lookup::Fresh(_)));
    assert_eq!(cache.lookup::<String>(&key("new")).unwrap(), Lookup::Miss);
    assert_eq!(cache.prune().unwrap().capacity_removed, 0);
    drop(held);
}

#[test]
fn a_running_prune_defers_the_next() {
    let root = crate::common::temp_root();
    let limits = Limits {
        hard_entries: 1,
        target_entries: 1,
        ..Limits::default()
    };
    let (cache, _) = open(root.path(), 1, limits);
    store(&cache, &key("a"), "a");
    let running = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.path().join("prune.lock"))
        .unwrap();
    running.lock().unwrap();
    assert_eq!(
        store(&cache, &key("b"), "b"),
        Stored::Written {
            maintenance: Maintenance::Deferred(Error::Lock)
        }
    );
    drop(running);
    assert!(matches!(
        store(&cache, &key("c"), "c"),
        Stored::Written {
            maintenance: Maintenance::Pruned(_)
        }
    ));
}

#[test]
fn lock_files_exist_only_while_held() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let locks = root.path().join("locks");
    for index in 0..1_000 {
        drop(cache.lock(&key(&index.to_string())).unwrap());
    }
    store(&cache, &key("stored"), "value");
    assert_eq!(fs::read_dir(&locks).unwrap().count(), 0);

    let held = cache.lock(&key("held")).unwrap();
    assert_eq!(fs::read_dir(&locks).unwrap().count(), 1);
    drop(held);
    assert_eq!(fs::read_dir(&locks).unwrap().count(), 0);
}

#[test]
fn a_key_lock_stays_exclusive_while_holders_delete_its_file() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let inside = Arc::new(AtomicU64::new(0));
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let cache = cache.clone();
            let inside = Arc::clone(&inside);
            thread::spawn(move || {
                for _ in 0..200 {
                    let lock = cache.lock(&key("shared")).unwrap();
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    thread::yield_now();
                    inside.fetch_sub(1, Ordering::SeqCst);
                    drop(lock);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn prune_and_clear_remove_lock_files_of_dead_processes() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let locks = root.path().join("locks");
    let leftover = locks.join(format!("{}.lock", key("dead").digest()));
    crate::common::write_bytes(&leftover, b"");
    let held = cache.lock(&key("held")).unwrap();
    assert_eq!(cache.prune().unwrap().locks_removed, 1);
    assert!(!leftover.exists());
    assert_eq!(fs::read_dir(&locks).unwrap().count(), 1);
    drop(held);

    crate::common::write_bytes(&leftover, b"");
    cache.clear().unwrap();
    assert!(!leftover.exists());
}

#[test]
fn least_recently_used_is_evicted_first() {
    let root = crate::common::temp_root();
    let limits = Limits {
        hard_entries: 2,
        target_entries: 2,
        ..Limits::default()
    };
    let (cache, clock) = open(root.path(), 1, limits);
    store_for_a_year(&cache, &key("read"), "read");
    clock.advance(1);
    store_for_a_year(&cache, &key("unread"), "unread");
    clock.advance(2 * HOUR_MS);
    assert!(matches!(
        cache.lookup::<String>(&key("read")).unwrap(),
        Lookup::Fresh(_)
    ));
    clock.advance(1);
    store_for_a_year(&cache, &key("new"), "new");
    assert_eq!(
        cache.lookup::<String>(&key("unread")).unwrap(),
        Lookup::Miss
    );
    assert!(matches!(
        cache.lookup::<String>(&key("read")).unwrap(),
        Lookup::Fresh(_)
    ));
}

#[test]
fn a_daily_sweep_removes_unused_entries() {
    let root = crate::common::temp_root();
    let (cache, clock) = open(root.path(), 1, Limits::default());
    store_for_a_year(&cache, &key("unused"), "unused");
    clock.advance(31 * DAY_MS);
    let Stored::Written {
        maintenance: Maintenance::Pruned(prune),
    } = store_for_a_year(&cache, &key("fresh"), "fresh")
    else {
        panic!("expected the sweep to run");
    };
    assert_eq!(prune.unused_removed, 1);
    assert_eq!(
        cache.lookup::<String>(&key("unused")).unwrap(),
        Lookup::Miss
    );
    assert_eq!(
        store_for_a_year(&cache, &key("next"), "next"),
        Stored::Written {
            maintenance: Maintenance::NotNeeded
        }
    );
}

#[test]
fn prune_reads_only_the_header() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let tricky = Key::builder(r#"a,"value":b"#)
        .part("query", "q")
        .unwrap()
        .build();
    store(&cache, &tricky, "kept");
    let corrupt = key("corrupt");
    store(&cache, &corrupt, "value");
    let path = cache.entry_path(&corrupt);
    let bytes = fs::read(&path).unwrap();
    crate::common::write_bytes(&path, &bytes[..bytes.len() - 3]);

    assert_eq!(cache.prune().unwrap().expired_removed, 0);
    assert!(matches!(
        cache.lookup::<String>(&tricky).unwrap(),
        Lookup::Fresh(_)
    ));
    assert_eq!(
        cache.lock(&corrupt).unwrap().lookup::<String>().unwrap(),
        Lookup::Miss
    );
    assert!(!path.exists());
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
fn default_root_ignores_an_empty_or_relative_base() {
    const NAME: &str = "cache::default_root_ignores_an_empty_or_relative_base";
    if let Some(expect) = env::var_os("UNIXD_CACHE_EXPECT") {
        let expect = (!expect.is_empty()).then(|| PathBuf::from(expect));
        assert_eq!(unixd_cache::default_root("unixd-test"), expect);
        return;
    }
    let mut cases = vec![("", None, ""), ("relative/home", None, "")];
    if !cfg!(target_os = "macos") {
        cases.push(("relative/home", Some("/xdg"), "/xdg/unixd-test"));
        cases.push(("/home/u", Some("relative/xdg"), "/home/u/.cache/unixd-test"));
    }
    for (home, xdg, expect) in cases {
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
}

#[test]
fn prune_removes_entries_over_a_lowered_size_ceiling() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    store(&cache, &key("large"), &"x".repeat(5000));
    drop(cache);

    let limits = Limits {
        max_entry_bytes: 1000,
        ..Limits::default()
    };
    let (cache, _) = open(root.path(), 1, limits);
    assert_eq!(cache.lookup::<String>(&key("large")).unwrap(), Lookup::Miss);
    assert_eq!(cache.prune().unwrap().expired_removed, 1);
}

#[test]
fn namespace_with_json_escapes_round_trips() {
    let root = crate::common::temp_root();
    let (cache, _) = open(root.path(), 1, Limits::default());
    let ns = include_str!("fixtures/escaped_namespace.txt").trim_end_matches('\n');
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
