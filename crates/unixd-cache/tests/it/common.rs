use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tempfile::TempDir;
use unixd_cache::{BlobOptions, Cache, Clock, Key, Limits, Policy, Stored};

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

pub(crate) fn write_bytes_at(path: &Path, bytes: &[u8], mtime_ms: u64) {
    let mut file = File::create(path).unwrap();
    file.write_all(bytes).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_millis(mtime_ms))
        .unwrap();
}

pub(crate) fn remove_file(path: &Path) {
    fs::remove_file(path).unwrap();
}

pub(crate) fn list_files(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

pub(crate) fn inode_and_mtime(path: &Path) -> (u64, u64, SystemTime) {
    let meta = fs::symlink_metadata(path).unwrap();
    (meta.dev(), meta.ino(), meta.modified().unwrap())
}

pub(crate) fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    fs::read(path).unwrap()
}

pub(crate) fn store_blob(cache: &Cache, key: &Key, bytes: &[u8], opts: BlobOptions) -> Stored {
    cache
        .lock(key)
        .unwrap()
        .store_bytes(bytes, minute_then_hour(), opts)
        .unwrap()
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
