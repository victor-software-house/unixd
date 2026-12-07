//! Key locks, eviction, and pruning behaviour on a real filesystem.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use std::{fs, thread};

use unixd_cache::{Error, Key, Limits, Lookup, Maintenance, Stored};

use crate::common::{DAY_MS, HOUR_MS, key, minute_then_hour, open, store, store_for_a_year};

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
