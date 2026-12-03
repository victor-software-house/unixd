//! Race-free private directory creation, atomic `0600` Unix socket binding,
//! and stale-socket probing.

use std::fs::{self, Permissions};
use std::io;
use std::mem::DropGuard;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use rustix::fs::Mode;
use rustix::process::umask;

use super::sys::{MAX_SOCKET_PATH, own_uid};

/// Serializes process-wide `umask` adjustments around `UnixListener::bind` so
/// concurrent binds and tests never leak a modified umask.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Ensures `dir` exists as a real `0700` directory owned by the current user,
/// refusing symlinks and directories owned by another user.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || meta.uid() != own_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime directory is not a user-owned directory",
                ));
            }
            fs::set_permissions(dir, Permissions::from_mode(0o700))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let meta = fs::symlink_metadata(dir)?;
            if !meta.file_type().is_dir() || meta.uid() != own_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime directory is not a user-owned directory",
                ));
            }
            fs::set_permissions(dir, Permissions::from_mode(0o700))
        }
        Err(error) => Err(error),
    }
}

/// Validates that `path` fits inside the platform `sun_path` limit.
pub(crate) fn check_socket_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path exceeds the {MAX_SOCKET_PATH}-byte platform limit"),
        ));
    }
    Ok(())
}

/// Outcome of probing an existing path before binding a managed socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SocketProbe {
    /// Nothing exists at the path.
    Absent,
    /// A socket file exists and `connect` was refused (stale after crash).
    Stale,
    /// A live process accepted a connection on the socket.
    Live,
}

/// Probes `path` without following symlinks. Call only while holding the
/// verified [`super::lock::InstanceLock`].
pub(crate) fn probe_socket(path: &Path) -> io::Result<SocketProbe> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SocketProbe::Absent),
        Err(error) => return Err(error),
    };
    if !meta.file_type().is_socket() || meta.uid() != own_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket path is not a user-owned Unix socket",
        ));
    }
    match UnixStream::connect(path) {
        Ok(stream) => {
            drop(stream);
            Ok(SocketProbe::Live)
        }
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(SocketProbe::Stale),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SocketProbe::Absent),
        Err(error) => Err(error),
    }
}

/// Binds a non-blocking `UnixListener` at `path` with mode `0600` atomically
/// at creation time by setting `umask(0o177)` under a process-wide mutex and
/// restoring the previous umask via [`DropGuard`].
pub(crate) fn bind_private_socket(path: &Path) -> io::Result<UnixListener> {
    check_socket_path(path)?;
    let _guard = UMASK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = umask(Mode::from_bits_truncate(0o177));
    let _restore = DropGuard::new(previous, |old| {
        let _ = umask(old);
    });
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}
