//! Private `0600` Unix socket binding inside verified `0700` directories
//! without process-wide `umask` mutation, plus host listen backlog,
//! activated-socket verification, stale-socket probing, and timed connect.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Error as IoError, ErrorKind},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    time::Duration,
};

#[cfg(target_os = "macos")]
use rustix::fs::chmodat;
#[cfg(target_os = "linux")]
use rustix::fs::fchmod;
use rustix::{
    fs::{AtFlags, FileType, Mode, OFlags, fstat, lstat, open, statat, unlinkat},
    io::Errno,
    net::{
        self, AddressFamily, SocketAddrUnix, SocketType,
        sockopt::{self, Timeout},
    },
};

use crate::{identity::own_uid, private::PathError, runtime::MAX_SOCKET_PATH};

/// Validates that `path` fits inside the platform `sun_path` limit
/// ([`MAX_SOCKET_PATH`]).
///
/// # Errors
///
/// Returns `io::ErrorKind::InvalidInput` if `path` exceeds [`MAX_SOCKET_PATH`].
pub fn check_socket_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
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
    use std::{
        ffi::{c_char, c_int, c_void},
        ptr,
    };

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

/// Probes `path` without following symlinks. Call only while keeping the
/// verified [`crate::lock::InstanceLock`] active.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if `path` is not a user-owned Unix socket;
/// [`PathError::Io`] on unexpected OS failure.
pub fn probe_socket(path: &Path) -> Result<SocketProbe, PathError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(SocketProbe::Absent),
        Err(error) => Err(PathError::Io(error)),
        Ok(meta) if !meta.file_type().is_socket() || meta.uid() != own_uid() => {
            Err(PathError::UnsafePath)
        }
        Ok(_) => match UnixStream::connect(path) {
            Ok(stream) => {
                drop(stream);
                Ok(SocketProbe::Live)
            }
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => Ok(SocketProbe::Stale),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(SocketProbe::Absent),
            Err(error) => Err(PathError::Io(error)),
        },
    }
}

/// Binds a non-blocking `UnixListener` at `path` with mode `0600` inside a
/// verified user-owned `0700`-or-stricter directory, without mutating the
/// process-wide `umask`, configured with [`host_listen_backlog`].
///
/// On Linux, `fchmod` pre-sets `0600` on the unbound socket descriptor so the
/// kernel creates the socket inode atomically at `0600` during `bind`.
/// On macOS (where `fchmod` on an unbound socket returns `EINVAL`), `bind`
/// runs inside the verified `0700` parent directory and `fchmodat` with
/// `AT_SYMLINK_NOFOLLOW` tightens the socket entry to `0600` before `listen`.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if the parent of `path` is a symlink, a
/// non-directory entry, owned by another user, or accessible to group or
/// others.
/// [`PathError::Io`] if `path` exceeds [`MAX_SOCKET_PATH`], lacks a file name,
/// or socket creation, bind, mode tightening, or listen fails.
pub fn bind_private_socket(path: &Path) -> Result<UnixListener, PathError> {
    check_socket_path(path)?;
    let (dir_fd, file_name) = open_private_parent(path)?;
    ensure_entry_absent(&dir_fd, file_name)?;
    let addr = SocketAddrUnix::new(path).map_err(IoError::from)?;
    let socket = stream_socket()?;
    bind_socket_private(&socket, &addr, &dir_fd, file_name, path)?;
    verify_bound_socket(&dir_fd, file_name, path)?;
    drop(dir_fd);
    net::listen(&socket, host_listen_backlog()).map_err(IoError::from)?;
    let listener = UnixListener::from(socket);
    listener.set_nonblocking(true)?;
    #[cfg(feature = "tracing")]
    tracing::debug!(backlog = host_listen_backlog(), "unixd.socket.bound");
    Ok(listener)
}

fn ensure_entry_absent(dir_fd: &OwnedFd, file_name: &OsStr) -> Result<(), PathError> {
    match statat(dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Ok(_) => Err(PathError::Io(IoError::from(Errno::ADDRINUSE))),
        Err(other) => Err(map_path_errno(other)),
    }
}

fn verify_bound_entry(dir_fd: &OwnedFd, file_name: &OsStr, path: &Path) -> Result<Mode, PathError> {
    let at = statat(dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW).map_err(map_path_errno)?;
    let bound = lstat(path).map_err(map_path_errno)?;
    let valid = at.st_dev == bound.st_dev
        && at.st_ino == bound.st_ino
        && FileType::from_raw_mode(at.st_mode) == FileType::Socket
        && at.st_uid == own_uid();
    valid
        .then(|| Mode::from_raw_mode(at.st_mode))
        .ok_or(PathError::UnsafePath)
}

fn verify_bound_socket(dir_fd: &OwnedFd, file_name: &OsStr, path: &Path) -> Result<(), PathError> {
    let mode = verify_bound_entry(dir_fd, file_name, path)?;
    if mode.intersects(Mode::XUSR | Mode::RWXG | Mode::RWXO) {
        let _ = unlinkat(dir_fd, file_name, AtFlags::empty());
        return Err(PathError::UnsafePath);
    }
    Ok(())
}

fn map_path_errno(errno: Errno) -> PathError {
    match errno {
        Errno::NOENT | Errno::NOTDIR | Errno::LOOP => PathError::UnsafePath,
        other => PathError::Io(IoError::from(other)),
    }
}

fn open_private_parent(path: &Path) -> Result<(OwnedFd, &OsStr), PathError> {
    let file_name = path.file_name().ok_or_else(|| {
        PathError::Io(IoError::new(
            ErrorKind::InvalidInput,
            "socket path must name a file",
        ))
    })?;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_fd = open(parent, dir_flags, Mode::empty()).map_err(|errno| match errno {
        Errno::LOOP | Errno::NOTDIR => PathError::UnsafePath,
        other => PathError::Io(IoError::from(other)),
    })?;
    let stat = fstat(&dir_fd).map_err(IoError::from)?;
    let is_private = stat.st_uid == own_uid()
        && !Mode::from_raw_mode(stat.st_mode).intersects(Mode::RWXG | Mode::RWXO);
    is_private
        .then_some((dir_fd, file_name))
        .ok_or(PathError::UnsafePath)
}

#[cfg(target_os = "linux")]
fn bind_socket_private(
    socket: &OwnedFd,
    addr: &SocketAddrUnix,
    _dir_fd: &OwnedFd,
    _file_name: &OsStr,
    _path: &Path,
) -> Result<(), PathError> {
    fchmod(socket, Mode::RUSR | Mode::WUSR).map_err(IoError::from)?;
    net::bind(socket, addr).map_err(IoError::from)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn bind_socket_private(
    socket: &OwnedFd,
    addr: &SocketAddrUnix,
    dir_fd: &OwnedFd,
    file_name: &OsStr,
    path: &Path,
) -> Result<(), PathError> {
    net::bind(socket, addr).map_err(IoError::from)?;
    verify_bound_entry(dir_fd, file_name, path)?;
    if let Err(err) = chmodat(
        dir_fd,
        file_name,
        Mode::RUSR | Mode::WUSR,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        let _ = unlinkat(dir_fd, file_name, AtFlags::empty());
        return Err(map_path_errno(err));
    }
    Ok(())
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
    let socket_path = address.as_pathname().ok_or(PathError::UnsafePath)?;
    let uid = own_uid();
    let meta = fs::symlink_metadata(socket_path)?;
    let owner_ok = meta.uid() == uid || (cfg!(target_os = "macos") && meta.uid() == 0);
    let open_mode = meta.permissions().mode() & 0o177 != 0;
    let socket_ok = meta.file_type().is_socket() && owner_ok && !open_mode;
    socket_ok.then_some(()).ok_or(PathError::UnsafePath)?;
    let parent = socket_path.parent().ok_or(PathError::UnsafePath)?;
    let dir_meta = fs::symlink_metadata(parent)?;
    let open_dir_mode = dir_meta.permissions().mode() & 0o077 != 0;
    let dir_ok = dir_meta.file_type().is_dir() && dir_meta.uid() == uid && !open_dir_mode;
    dir_ok.then_some(()).ok_or(PathError::UnsafePath)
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
    use rustix::io::{FdFlags, fcntl_setfd};

    let socket = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    Ok(socket)
}

#[cfg(test)]
mod tests;
