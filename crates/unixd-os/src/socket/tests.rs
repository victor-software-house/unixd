use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;

use rstest::rstest;
use tempfile::Builder;

use super::{bind_private_socket, open_private_parent, probe_socket, verify_bound_socket};
use crate::private::{PathError, ensure_private_dir};

#[test]
fn verify_bound_socket_accepts_private_socket_in_verified_parent() {
    let root = Builder::new().prefix("uxv-").tempdir_in("/tmp").unwrap();
    let dir = root.path().join("a");
    ensure_private_dir(&dir).unwrap();
    let sock = dir.join("d.sock");
    let (dir_fd, name) = open_private_parent(&sock).unwrap();

    let _listener = bind_private_socket(&sock).unwrap();
    verify_bound_socket(&dir_fd, name, &sock).unwrap();
}

#[test]
fn bind_private_socket_rejects_preexisting_entry_in_verified_parent() {
    let root = Builder::new().prefix("uxv-").tempdir_in("/tmp").unwrap();
    let dir = root.path().join("a");
    ensure_private_dir(&dir).unwrap();
    let sock = dir.join("d.sock");
    let _existing = bind_private_socket(&sock).unwrap();

    let err = bind_private_socket(&sock).unwrap_err();
    assert!(
        matches!(err, PathError::Io(ref io_err) if io_err.kind() == ErrorKind::AddrInUse),
        "pre-existing entry must fail with AddrInUse, got {err:?}"
    );
}

#[test]
fn verify_bound_socket_rejects_missing_and_mismatched_inode_without_unlinking() {
    let root = Builder::new().prefix("uxv-").tempdir_in("/tmp").unwrap();
    let dir_a = root.path().join("a");
    let dir_b = root.path().join("b");
    ensure_private_dir(&dir_a).unwrap();
    ensure_private_dir(&dir_b).unwrap();

    let sock_a = dir_a.join("d.sock");
    let sock_b = dir_b.join("d.sock");
    let (dir_fd_a, name_a) = open_private_parent(&sock_a).unwrap();

    let _listener_b = bind_private_socket(&sock_b).unwrap();
    assert!(
        matches!(
            verify_bound_socket(&dir_fd_a, name_a, &sock_b),
            Err(PathError::UnsafePath)
        ),
        "socket bound outside verified dir_fd must fail with UnsafePath"
    );

    let _listener_a = bind_private_socket(&sock_a).unwrap();
    assert!(
        matches!(
            verify_bound_socket(&dir_fd_a, name_a, &sock_b),
            Err(PathError::UnsafePath)
        ),
        "different inodes across verified dir_fd and bound path must fail with UnsafePath"
    );
    assert!(
        sock_a.exists(),
        "inode mismatch must not unlink an unrelated entry inside dir_fd"
    );
}

#[rstest]
#[case::group_readable(0o640)]
#[case::world_readable(0o644)]
#[case::owner_executable(0o700)]
fn verify_bound_socket_rejects_and_unlinks_widened_mode(#[case] mode: u32) {
    let root = Builder::new().prefix("uxv-").tempdir_in("/tmp").unwrap();
    let dir = root.path().join("a");
    ensure_private_dir(&dir).unwrap();
    let sock = dir.join("d.sock");
    let (dir_fd, name) = open_private_parent(&sock).unwrap();

    let _listener = bind_private_socket(&sock).unwrap();
    fs::set_permissions(&sock, Permissions::from_mode(mode)).unwrap();
    assert!(
        matches!(
            verify_bound_socket(&dir_fd, name, &sock),
            Err(PathError::UnsafePath)
        ),
        "mode {mode:#o} must fail with UnsafePath"
    );
    assert!(
        !sock.exists(),
        "verified socket with widened mode {mode:#o} must be unlinked on failure"
    );
}

#[test]
fn probe_socket_rejects_non_socket_and_propagates_io_errors() {
    let root = Builder::new().prefix("uxp-").tempdir_in("/tmp").unwrap();
    let regular = root.path().join("regular");
    fs::write(&regular, b"not-a-socket").unwrap();

    assert!(matches!(probe_socket(&regular), Err(PathError::UnsafePath)));
    assert!(matches!(
        probe_socket(&regular.join("child.sock")),
        Err(PathError::Io(_))
    ));
}
