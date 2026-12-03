//! OS-specific primitives for Unix sockets, peer credentials, and process
//! hardening. All platform `#[cfg]` branches stay in this module and
//! [`super::memory`].

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use std::{env, io};

use rustix::io::Errno;
use rustix::net::sockopt::{self, Timeout};
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};
use rustix::process::{Resource, Rlimit, geteuid, getrlimit, setrlimit, setsid};

/// Maximum usable `sun_path` byte length (excluding the NUL terminator).
#[cfg(target_os = "macos")]
pub(crate) const MAX_SOCKET_PATH: usize = 103;

/// Maximum usable `sun_path` byte length (excluding the NUL terminator).
#[cfg(target_os = "linux")]
pub(crate) const MAX_SOCKET_PATH: usize = 107;

/// Effective UID of the current process.
#[must_use]
pub(crate) fn own_uid() -> u32 {
    geteuid().as_raw()
}

/// Whether a client may talk to a socket whose listener runs as `uid`.
/// `launchd` creates agent sockets as root before handing them to the user, so
/// macOS also admits root; the `0700` parent directory keeps other users out.
#[must_use]
pub(crate) fn trusted_listener(uid: u32) -> bool {
    uid == own_uid() || (cfg!(target_os = "macos") && uid == 0)
}

/// Effective UID of the peer connected to `socket`.
#[cfg(target_os = "linux")]
pub(crate) fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    Ok(sockopt::socket_peercred(socket)?.uid.as_raw())
}

/// Effective UID of the peer connected to `socket`.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes peer credentials for Unix stream sockets through BSD getpeereid(2)"
)]
pub(crate) fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    use std::ffi::c_int;
    use std::os::fd::AsRawFd as _;

    unsafe extern "C" {
        fn getpeereid(fd: c_int, euid: *mut u32, egid: *mut u32) -> c_int;
    }

    let mut euid: u32 = 0;
    let mut egid: u32 = 0;
    // SAFETY: `socket` is a valid open file descriptor borrowed for the
    // duration of the call, and `euid` / `egid` are valid writable
    // out-pointers.
    let rc = unsafe { getpeereid(socket.as_fd().as_raw_fd(), &raw mut euid, &raw mut egid) };
    if rc == 0 {
        Ok(euid)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Connects to a Unix stream socket with an optional send timeout applied
/// before connecting.
pub(crate) fn connect_with_timeout(
    path: &Path,
    timeout: Option<Duration>,
) -> io::Result<UnixStream> {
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

/// Disables core dumps (`RLIMIT_CORE = 0`) and on Linux marks the process
/// non-dumpable (`PR_SET_DUMPABLE = 0`) so another same-UID process cannot
/// attach a debugger or dump memory.
///
/// # Errors
///
/// An I/O error if the kernel rejects the limit or prctl change.
pub fn harden_process() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};

    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )?;
    #[cfg(target_os = "linux")]
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    Ok(())
}

/// Raises the soft open-file-descriptor limit (`RLIMIT_NOFILE`) to prevent
/// `EMFILE` under many concurrent clients.
///
/// On macOS the default soft limit is 256 and the kernel rejects
/// `RLIM_INFINITY`, so this clamps to the hard limit or a safe ceiling of
/// 10,240 descriptors.
///
/// # Errors
///
/// An I/O error if `setrlimit` fails.
pub fn raise_nofile_limit() -> io::Result<()> {
    const MACOS_SAFE_CEILING: u64 = 10_240;
    let limits = getrlimit(Resource::Nofile);
    let current = limits.current.unwrap_or(0);
    let target = if cfg!(target_os = "macos") {
        limits
            .maximum
            .map_or(MACOS_SAFE_CEILING, |max| max.min(MACOS_SAFE_CEILING))
    } else {
        limits.maximum.unwrap_or(current)
    };
    if target > current {
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(target),
                maximum: limits.maximum,
            },
        )?;
    }
    Ok(())
}

/// Moves the daemon into its own session (so closing the launching terminal
/// does not send `SIGHUP`) and changes working directory to `/` (so removing
/// the launching directory never strands the daemon).
pub(crate) fn detach_session() -> io::Result<()> {
    match setsid() {
        Ok(_) | Err(Errno::PERM) => {}
        Err(error) => return Err(error.into()),
    }
    env::set_current_dir("/")
}
