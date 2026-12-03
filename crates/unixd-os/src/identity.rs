//! Effective user identity and Unix socket peer-credential verification.

use std::io;
use std::os::fd::AsFd;

use rustix::process::geteuid;

/// Effective UID of the current process.
#[must_use]
pub fn own_uid() -> u32 {
    geteuid().as_raw()
}

/// Whether a client may connect to a Unix socket whose peer runs as `uid`.
///
/// On macOS, `launchd` creates agent sockets as root before handing them to
/// the user's daemon, so root (`0`) is also admitted; the `0700` parent
/// directory keeps other users out.
#[must_use]
pub fn trusted_listener(uid: u32) -> bool {
    uid == own_uid() || (cfg!(target_os = "macos") && uid == 0)
}

/// Returns the effective UID of the peer connected to `socket`.
///
/// # Errors
///
/// Returns an OS I/O error if querying peer credentials fails.
#[cfg(target_os = "linux")]
pub fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    use rustix::net::sockopt;

    Ok(sockopt::socket_peercred(socket)?.uid.as_raw())
}

/// Returns the effective UID of the peer connected to `socket`.
///
/// # Errors
///
/// Returns an OS I/O error if `getpeereid(2)` fails.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes Unix stream peer credentials through BSD getpeereid(2)"
)]
pub fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    use std::ffi::c_int;
    use std::os::fd::AsRawFd as _;

    unsafe extern "C" {
        fn getpeereid(fd: c_int, euid: *mut u32, egid: *mut u32) -> c_int;
    }

    let mut euid: u32 = 0;
    let mut egid: u32 = 0;
    // SAFETY: `socket` is a valid open file descriptor borrowed for the
    // duration of the call, and `euid` and `egid` are valid writable pointers.
    let rc = unsafe { getpeereid(socket.as_fd().as_raw_fd(), &raw mut euid, &raw mut egid) };
    if rc == 0 {
        Ok(euid)
    } else {
        Err(io::Error::last_os_error())
    }
}
