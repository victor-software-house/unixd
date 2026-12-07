use std::fs;
use std::path::Path;

use tempfile::TempDir;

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
