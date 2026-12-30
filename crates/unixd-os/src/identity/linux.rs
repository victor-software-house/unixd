//! Linux peer credential extraction (`SO_PEERCRED`, optional `SO_PEERPIDFD`,
//! and `/proc/<pid>/exe`).

use std::{
    ffi::{c_int, c_void},
    fs,
    io::{self, Error as IoError},
    os::{
        fd::{AsFd, AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::ffi::OsStrExt as _,
    },
    path::{Path, PathBuf},
};

use rustix::{io::Errno, net::sockopt};

use super::{BinaryStatus, PeerIdentity};

const SOL_SOCKET: c_int = 1;

#[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
const SO_PEERPIDFD: c_int = 86;

#[cfg(not(any(target_arch = "sparc", target_arch = "sparc64")))]
const SO_PEERPIDFD: c_int = 77;

pub(super) fn check_process_binary(pid: u32, expected_path: Option<&Path>) -> BinaryStatus {
    let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) else {
        return BinaryStatus::Unknown;
    };
    if exe.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return BinaryStatus::Stale {
            reason: "executable was unlinked or replaced on disk",
        };
    }
    if let Some(expected) = expected_path {
        let expected_canon = fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
        let live_canon = fs::canonicalize(&exe).unwrap_or(exe);
        if live_canon != expected_canon {
            return BinaryStatus::Stale {
                reason: "running executable path does not match expected binary",
            };
        }
    }
    BinaryStatus::Current
}

pub(super) fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    Ok(sockopt::socket_peercred(socket)?.uid.as_raw())
}

pub(super) fn peer_identity(socket: impl AsFd) -> io::Result<PeerIdentity> {
    let fd = socket.as_fd();
    let cred = sockopt::socket_peercred(fd)?;
    let pid = u32::try_from(cred.pid.as_raw_nonzero().get()).ok();
    let pidfd = peer_pidfd(fd).ok().flatten();
    let executable_path = pid.and_then(|peer_pid| resolve_executable(peer_pid, pidfd.as_ref()));
    Ok(PeerIdentity {
        uid: cred.uid.as_raw(),
        gid: cred.gid.as_raw(),
        pid,
        executable_path,
    })
}

fn resolve_executable(pid: u32, pidfd: Option<&OwnedFd>) -> Option<PathBuf> {
    if let Some(pinned) = pidfd
        && !pidfd_matches_pid(pinned, pid)
    {
        return None;
    }
    let path = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if let Some(pinned) = pidfd
        && !pidfd_matches_pid(pinned, pid)
    {
        return None;
    }
    Some(path)
}

fn pidfd_matches_pid(pidfd: &OwnedFd, expected_pid: u32) -> bool {
    let Ok(info) = fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())) else {
        return false;
    };
    info.lines().any(|line| {
        line.strip_prefix("Pid:")
            .and_then(|rest| rest.trim().parse::<u32>().ok())
            == Some(expected_pid)
    })
}

#[expect(
    unsafe_code,
    reason = "rustix does not wrap Linux SO_PEERPIDFD yet, so we query getsockopt(2) directly"
)]
pub(super) fn peer_pidfd(socket: impl AsFd) -> io::Result<Option<OwnedFd>> {
    unsafe extern "C" {
        fn getsockopt(
            sockfd: c_int,
            level: c_int,
            optname: c_int,
            optval: *mut c_void,
            optlen: *mut u32,
        ) -> c_int;
    }

    let mut raw_fd: c_int = -1;
    let mut len = u32::try_from(size_of::<c_int>()).unwrap_or(4);
    // SAFETY: `socket` is a valid borrowed descriptor, `raw_fd` is writable for
    // `len` bytes, and `getsockopt` writes a new close-on-exec pidfd on Linux
    // 6.5+.
    let rc = unsafe {
        getsockopt(
            socket.as_fd().as_raw_fd(),
            SOL_SOCKET,
            SO_PEERPIDFD,
            (&raw mut raw_fd).cast(),
            &raw mut len,
        )
    };
    if rc == 0 && raw_fd >= 0 {
        // SAFETY: `getsockopt(SO_PEERPIDFD)` returned a freshly allocated owned
        // file descriptor (`O_CLOEXEC`) on success.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        return Ok(Some(owned));
    }
    let error = IoError::last_os_error();
    match error.raw_os_error() {
        Some(code)
            if code == Errno::NOPROTOOPT.raw_os_error()
                || code == Errno::INVAL.raw_os_error()
                || code == Errno::NOSYS.raw_os_error()
                || code == Errno::OPNOTSUPP.raw_os_error() =>
        {
            Ok(None)
        }
        _ => Err(error),
    }
}
