use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

pub(crate) fn create_symlinked_dir(base: &Path) -> PathBuf {
    let real = base.join("real");
    fs::create_dir(&real).unwrap();
    let link = base.join("link");
    symlink(&real, &link).unwrap();
    link
}
