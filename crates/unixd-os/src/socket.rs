//! Atomic `0600` Unix socket binding with host listen backlog, activated-socket
//! verification, stale-socket probing, and timed connect.

use std::mem::DropGuard;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use std::{fs, io};

use rustix::fs::Mode;
use rustix::net::sockopt::{self, Timeout};
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};
use rustix::process::umask;

use crate::identity::own_uid;
use crate::private::PathError;
use crate::runtime::MAX_SOCKET_PATH;

/// Serializes process-wide `umask` adjustments around `bind` so concurrent
/// binds and tests never observe or leak a narrowed umask.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Validates that `path` fits inside the platform `sun_path` limit
/// ([`MAX_SOCKET_PATH`]).
///
/// # Errors
///
/// Returns `io::ErrorKind::InvalidInput` if `path` exceeds [`MAX_SOCKET_PATH`].
pub fn check_socket_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path exceeds the {MAX_SOCKET_PATH}-byte platform limit"),
        ));
    }
    Ok(())
}

/// Returns the listen backlog derived from the host limit, clamped to
/// `[128, 4096]` instead of Rust std's fixed `128`.
#[must_use]
pub fn host_listen_backlog() -> i32 {
    const MIN_BACKLOG: i32 = 128;
    const MAX_BACKLOG: i32 = 4096;

    read_host_somaxconn()
        .unwrap_or(MIN_BACKLOG)
        .clamp(MIN_BACKLOG, MAX_BACKLOG)
}

#[cfg(target_os = "linux")]
fn read_host_somaxconn() -> Option<i32> {
    fs::read_to_string("/proc/sys/net/core/somaxconn")
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes kern.ipc.somaxconn only via sysctlbyname(3)"
)]
fn read_host_somaxconn() -> Option<i32> {
    use std::ffi::{c_char, c_int, c_void};
    use std::mem::size_of;
    use std::ptr;

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }

    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY: `c"kern.ipc.somaxconn"` is NUL-terminated static storage,
    // `value` has `len` writable bytes, and `newp` is null for a read-only
    // sysctl query.
    let rc = unsafe {
        sysctlbyname(
            c"kern.ipc.somaxconn".as_ptr(),
            (&raw mut value).cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value)
}

/// Outcome of probing an existing path before binding a managed socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketProbe {
    /// Nothing exists at the path.
    Absent,
    /// A user-owned socket file exists and `connect` was refused (stale after
    /// crash).
    Stale,
    /// A live process accepted a connection on the socket.
    Live,
}

/// Probes `path` without following symlinks. Call only while holding the
/// verified [`crate::lock::InstanceLock`].
///
/// # Errors
///
/// [`PathError::UnsafePath`] if `path` is not a user-owned Unix socket;
/// [`PathError::Io`] on unexpected OS failure.
pub fn probe_socket(path: &Path) -> Result<SocketProbe, PathError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SocketProbe::Absent),
        Err(error) => return Err(PathError::Io(error)),
    };
    if !meta.file_type().is_socket() || meta.uid() != own_uid() {
        return Err(PathError::UnsafePath);
    }
    match UnixStream::connect(path) {
        Ok(stream) => {
            drop(stream);
            Ok(SocketProbe::Live)
        }
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(SocketProbe::Stale),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SocketProbe::Absent),
        Err(error) => Err(PathError::Io(error)),
    }
}

/// Binds a non-blocking `UnixListener` at `path` with mode `0600` atomically
/// at creation time under a process-wide umask lock, configured with
/// [`host_listen_backlog`].
///
/// # Errors
///
/// [`PathError::Io`] if `path` exceeds [`MAX_SOCKET_PATH`] or socket creation,
/// bind, or listen fails.
pub fn bind_private_socket(path: &Path) -> Result<UnixListener, PathError> {
    check_socket_path(path)?;
    let addr = SocketAddrUnix::new(path).map_err(io::Error::from)?;
    let socket = stream_socket()?;
    let _guard = UMASK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = umask(Mode::from_bits_truncate(0o177));
    let _restore = DropGuard::new(previous, |old| {
        let _ = umask(old);
    });
    net::bind(&socket, &addr).map_err(io::Error::from)?;
    drop(_restore);
    drop(_guard);
    net::listen(&socket, host_listen_backlog()).map_err(io::Error::from)?;
    let listener = UnixListener::from(socket);
    listener.set_nonblocking(true)?;
    #[cfg(feature = "tracing")]
    tracing::debug!(backlog = host_listen_backlog(), "unixd.socket.bound");
    Ok(listener)
}

/// Verifies that an activated `UnixListener` (adopted from `launchd` or
/// `systemd --user` on stdin) has a real path bound at mode `0600` or stricter
/// inside a `0700`-or-stricter user-owned directory.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if the socket lacks a path, is not a socket, is
/// owned by another user (excluding root on macOS `launchd`), or is accessible
/// to group or others; [`PathError::Io`] on OS query errors.
pub fn verify_activated_socket(listener: &UnixListener) -> Result<(), PathError> {
    let address = listener.local_addr()?;
    let Some(socket_path) = address.as_pathname() else {
        return Err(PathError::UnsafePath);
    };
    let meta = fs::symlink_metadata(socket_path)?;
    let uid = own_uid();
    let owner_ok = meta.uid() == uid || (cfg!(target_os = "macos") && meta.uid() == 0);
    if !meta.file_type().is_socket() || !owner_ok || (meta.permissions().mode() & 0o177 != 0) {
        return Err(PathError::UnsafePath);
    }
    let Some(parent) = socket_path.parent() else {
        return Err(PathError::UnsafePath);
    };
    let dir_meta = fs::symlink_metadata(parent)?;
    if !dir_meta.file_type().is_dir()
        || dir_meta.uid() != uid
        || (dir_meta.permissions().mode() & 0o077 != 0)
    {
        return Err(PathError::UnsafePath);
    }
    Ok(())
}

/// Connects to a Unix stream socket with an optional send timeout applied
/// before calling `connect`.
///
/// # Errors
///
/// Returns an OS I/O error on socket creation, timeout, or connect failure.
pub fn connect_with_timeout(path: &Path, timeout: Option<Duration>) -> io::Result<UnixStream> {
    let socket = stream_socket()?;
    if let Some(timeout) = timeout {
        sockopt::set_socket_timeout(&socket, Timeout::Send, Some(timeout))?;
    }
    net::connect(&socket, &SocketAddrUnix::new(path)?)?;
    Ok(UnixStream::from(socket))
}

#[cfg(target_os = "linux")]
fn stream_socket() -> io::Result<OwnedFd> {
    use rustix::net::SocketFlags;

    Ok(net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?)
}

#[cfg(target_os = "macos")]
fn stream_socket() -> io::Result<OwnedFd> {
    use rustix::io::FdFlags;

    let socket = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    Ok(socket)
}
