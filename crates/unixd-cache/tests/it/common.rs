use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use unixd_cache::{Cache, Clock, Key, Limits, Policy, Stored};

pub(crate) struct ManualClock(AtomicU64);

impl ManualClock {
    pub(crate) fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub(crate) const START_MS: u64 = 1_000_000;
pub(crate) const HOUR_MS: u64 = 60 * 60 * 1000;
pub(crate) const DAY_MS: u64 = 24 * HOUR_MS;

pub(crate) fn temp_root() -> TempDir {
    tempfile::tempdir().unwrap()
}

pub(crate) fn write_bytes(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
}

pub(crate) fn create_dir(path: &Path) {
    fs::create_dir(path).unwrap();
}

pub(crate) fn create_dir_all(path: &Path) {
    fs::create_dir_all(path).unwrap();
}

pub(crate) fn open(root: &Path, schema: u32, limits: Limits) -> (Cache, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock(AtomicU64::new(START_MS)));
    let cache = Cache::with_clock(root, schema, limits, Arc::clone(&clock)).unwrap();
    (cache, clock)
}

pub(crate) fn key(query: &str) -> Key {
    Key::builder("search").part("query", query).unwrap().build()
}

pub(crate) fn minute_then_hour() -> Policy {
    Policy::new(Duration::from_mins(1), Duration::from_hours(1))
}

pub(crate) fn store(cache: &Cache, key: &Key, value: &str) -> Stored {
    cache
        .lock(key)
        .unwrap()
        .store(value, minute_then_hour())
        .unwrap()
}

pub(crate) fn store_for_a_year(cache: &Cache, key: &Key, value: &str) -> Stored {
    cache
        .lock(key)
        .unwrap()
        .store(
            value,
            Policy::new(Duration::from_hours(365 * 24), Duration::ZERO),
        )
        .unwrap()
}
