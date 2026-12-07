use std::fs;
use std::os::unix::fs::symlink;

use tempfile::{TempDir, tempdir};

#[expect(
    clippy::expect_used,
    reason = "integration test fixture helper panics on setup failure"
)]
pub(crate) fn stage_credentials_dir() -> TempDir {
    let dir = tempdir().expect("create credentials tempdir");
    fs::write(dir.path().join("api-key"), b"secret-token-value\r\n").expect("write api-key");
    fs::write(dir.path().join("raw-key"), b"no-newline").expect("write raw-key");
    fs::write(dir.path().join("bad-utf8"), [0xff, 0xfe, 0xfd]).expect("write bad-utf8");
    fs::write(dir.path().join("large"), vec![b'x'; 64]).expect("write large");
    fs::create_dir(dir.path().join("subdir")).expect("create subdir");
    symlink(dir.path().join("api-key"), dir.path().join("link-key")).expect("create link-key");
    dir
}
