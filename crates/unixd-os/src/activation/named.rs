//! Named socket activation without touching standard input
//! (`launch_activate_socket` on macOS, `LISTEN_PID` / `LISTEN_FDS` /
//! `LISTEN_FDNAMES` on Linux).

use std::os::unix::net::UnixListener;
use std::{error, fmt, io};

use crate::private::PathError;

/// Default named activation socket key used by `launchd` (`Sockets`) and
/// `systemd --user` (`FileDescriptorName=`).
pub const DEFAULT_SOCKET_NAME: &str = "Listener";

/// A named, non-blocking, `O_CLOEXEC`, permission-verified listening socket
/// adopted from the platform service manager (`launchd` or `systemd --user`).
#[derive(Debug)]
pub struct ActivatedSocket {
    /// Logical socket name (`Sockets` key on macOS, `FileDescriptorName=` on
    /// Linux).
    pub name: String,
    /// Non-blocking, `O_CLOEXEC`, `0600`-verified listening Unix socket.
    pub listener: UnixListener,
}

/// Why named socket activation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ActivationError {
    /// The process was not started with service-manager socket activation.
    NotActivated,
    /// The service manager did not pass a socket with this name.
    SocketNotFound(String),
    /// An adopted socket failed private `0600`/`0700` ownership or mode checks.
    UnsafePath,
    /// An underlying OS error while adopting or configuring the descriptor.
    Io(io::Error),
}

impl fmt::Display for ActivationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotActivated => f.write_str("process has no activated sockets"),
            Self::SocketNotFound(name) => {
                write!(
                    f,
                    "activated socket `{name}` was not provided by the service manager"
                )
            }
            Self::UnsafePath => f.write_str("activated socket is not private to the current user"),
            Self::Io(error) => write!(f, "socket activation I/O failed: {error}"),
        }
    }
}

impl error::Error for ActivationError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::NotActivated | Self::SocketNotFound(_) | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for ActivationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PathError> for ActivationError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::Io(io_error) => Self::Io(io_error),
            PathError::UnsafePath => Self::UnsafePath,
        }
    }
}

/// Adopts all named sockets listed in `names` from `launchd` (via
/// `launch_activate_socket`) or `systemd --user` (via `LISTEN_PID`,
/// `LISTEN_FDS`, and `LISTEN_FDNAMES`) without reading or modifying fd `0`.
///
/// On Linux, all `LISTEN_*` environment variables are cleared immediately on
/// the first call and every passed descriptor receives `O_CLOEXEC` before any
/// handler or child process runs. Unclaimed descriptors remain available for
/// subsequent calls in the same process.
///
/// Every returned listener is verified with
/// [`crate::socket::verify_activated_socket`] (`0600` socket inside a `0700`
/// user-owned directory) and configured non-blocking.
///
/// # Errors
///
/// - [`ActivationError::NotActivated`] if no activation descriptors were passed
///   to this process.
/// - [`ActivationError::SocketNotFound`] if any requested name is absent.
/// - [`ActivationError::UnsafePath`] if a socket fails private permission or
///   ownership verification.
/// - [`ActivationError::Io`] on underlying OS failure.
pub fn activate_named_sockets(names: &[&str]) -> Result<Vec<ActivatedSocket>, ActivationError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(target_os = "macos")]
    {
        macos::activate(names)
    }
    #[cfg(target_os = "linux")]
    {
        linux::activate(names)
    }
}

/// Adopts one named socket from the platform service manager without touching
/// standard input.
///
/// # Errors
///
/// Returns the same errors as [`activate_named_sockets`].
pub fn activate_named_socket(name: &str) -> Result<UnixListener, ActivationError> {
    let mut sockets = activate_named_sockets(&[name])?;
    sockets
        .drain(..)
        .next()
        .map(|entry| entry.listener)
        .ok_or_else(|| ActivationError::SocketNotFound(name.to_owned()))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::net::UnixListener;
    use std::{io, ptr, slice};

    use rustix::io::{Errno, FdFlags, fcntl_setfd};

    use super::{ActivatedSocket, ActivationError};
    use crate::socket::verify_activated_socket;

    #[expect(
        unsafe_code,
        reason = "declares libSystem launch_activate_socket and free C FFI symbols"
    )]
    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const c_char,
            fds: *mut *mut c_int,
            cnt: *mut usize,
        ) -> c_int;
        fn free(ptr: *mut c_void);
    }

    struct MallocGuard(*mut c_int);

    #[expect(
        unsafe_code,
        reason = "launch_activate_socket requires the caller to free(3) the returned fd array"
    )]
    impl Drop for MallocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `launch_activate_socket`
                // and has not been freed yet.
                unsafe {
                    free(self.0.cast());
                }
            }
        }
    }

    pub(super) fn activate(names: &[&str]) -> Result<Vec<ActivatedSocket>, ActivationError> {
        let mut adopted = Vec::with_capacity(names.len());
        for &name in names {
            let raw_fds = fetch_launchd_fds(name)?;
            if raw_fds.is_empty() {
                return Err(ActivationError::SocketNotFound(name.to_owned()));
            }
            for fd in raw_fds {
                fcntl_setfd(&fd, FdFlags::CLOEXEC).map_err(io::Error::from)?;
                let listener = UnixListener::from(fd);
                verify_activated_socket(&listener)?;
                listener.set_nonblocking(true)?;
                adopted.push(ActivatedSocket {
                    name: name.to_owned(),
                    listener,
                });
            }
        }
        Ok(adopted)
    }

    #[expect(
        unsafe_code,
        reason = "macOS named socket activation uses libSystem launch_activate_socket(3)"
    )]
    fn fetch_launchd_fds(name: &str) -> Result<Vec<OwnedFd>, ActivationError> {
        let Ok(c_name) = CString::new(name) else {
            return Err(ActivationError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket name contains NUL byte",
            )));
        };
        let mut fds_ptr: *mut c_int = ptr::null_mut();
        let mut count: usize = 0;
        // SAFETY: `c_name` is a valid NUL-terminated C string; `fds_ptr` and
        // `count` are valid writable out-pointers.
        let rc =
            unsafe { launch_activate_socket(c_name.as_ptr(), &raw mut fds_ptr, &raw mut count) };
        let _free_guard = MallocGuard(fds_ptr);
        if rc != 0 {
            if rc == Errno::SRCH.raw_os_error() {
                return Err(ActivationError::NotActivated);
            }
            if rc == Errno::NOENT.raw_os_error() {
                return Err(ActivationError::SocketNotFound(name.to_owned()));
            }
            return Err(ActivationError::Io(io::Error::from_raw_os_error(rc)));
        }
        if count == 0 || fds_ptr.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: `launch_activate_socket` returned 0 and populated `count`
        // readable `c_int` descriptors in `fds_ptr`.
        let slice_fds = unsafe { slice::from_raw_parts(fds_ptr, count) };
        let mut owned = Vec::with_capacity(slice_fds.len());
        for &raw_fd in slice_fds {
            // SAFETY: each descriptor returned by `launch_activate_socket` is
            // newly owned by this process and not duplicated in the array.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            owned.push(fd);
        }
        Ok(owned)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::{FromRawFd as _, IntoRawFd as _, OwnedFd};
    use std::os::unix::net::UnixListener;
    use std::sync::{Mutex, PoisonError};
    use std::{env, io, process};

    use rustix::io::{Errno, FdFlags, fcntl_setfd};

    use super::{ActivatedSocket, ActivationError};
    use crate::socket::verify_activated_socket;

    const SD_LISTEN_FDS_START: i32 = 3;

    #[derive(Debug)]
    struct StashState {
        activated: bool,
        entries: Vec<(String, UnixListener)>,
    }

    static STASH: Mutex<Option<StashState>> = Mutex::new(None);

    pub(super) fn activate(names: &[&str]) -> Result<Vec<ActivatedSocket>, ActivationError> {
        let mut guard = STASH.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            let (stash, init_error) = init_from_env();
            *guard = Some(stash);
            if let Some(error) = init_error {
                return Err(error);
            }
        }
        let Some(state) = guard.as_mut() else {
            return Err(ActivationError::NotActivated);
        };
        if !state.activated {
            return Err(ActivationError::NotActivated);
        }
        for &wanted in names {
            if !state.entries.iter().any(|(name, _)| name == wanted) {
                return Err(ActivationError::SocketNotFound(wanted.to_owned()));
            }
        }
        // Verify and configure every matching descriptor in place before
        // removing anything from the stash so a failure never drops or closes
        // listeners that systemd passed only once.
        for (name, listener) in &state.entries {
            if names.contains(&name.as_str()) {
                verify_activated_socket(listener)?;
                listener.set_nonblocking(true)?;
            }
        }
        let mut adopted = Vec::with_capacity(names.len());
        for &wanted in names {
            let mut index = 0;
            while index < state.entries.len() {
                if state.entries[index].0 == wanted {
                    let (name, listener) = state.entries.remove(index);
                    adopted.push(ActivatedSocket { name, listener });
                } else {
                    index += 1;
                }
            }
        }
        drop(guard);
        Ok(adopted)
    }

    #[expect(
        unsafe_code,
        reason = "systemd sd_listen_fds protocol adopts fds starting at 3 and clears LISTEN_* env vars at startup"
    )]
    fn init_from_env() -> (StashState, Option<ActivationError>) {
        let raw_pid = env::var("LISTEN_PID").ok();
        let raw_fds = env::var("LISTEN_FDS").ok();
        let raw_names = env::var("LISTEN_FDNAMES").ok();

        // Clear all three variables unconditionally so child processes never
        // inherit service-manager activation metadata.
        // SAFETY: called during daemon startup before spawning child processes
        // or concurrent environment readers, following sd_listen_fds(3).
        unsafe {
            env::remove_var("LISTEN_PID");
        }
        // SAFETY: see above.
        unsafe {
            env::remove_var("LISTEN_FDS");
        }
        // SAFETY: see above.
        unsafe {
            env::remove_var("LISTEN_FDNAMES");
        }

        let empty = || StashState {
            activated: false,
            entries: Vec::new(),
        };
        let Some(pid_text) = raw_pid else {
            return (empty(), None);
        };
        let Ok(listen_pid) = pid_text.parse::<u32>() else {
            return (empty(), None);
        };
        if listen_pid != process::id() {
            return (empty(), None);
        }
        let Some(fds_text) = raw_fds else {
            return (empty(), None);
        };
        let Ok(count) = fds_text.parse::<usize>() else {
            return (empty(), None);
        };
        if count == 0 {
            return (empty(), None);
        }

        let mut raw_fds_list = Vec::with_capacity(count);
        for offset in 0..count {
            let Ok(offset_i32) = i32::try_from(offset) else {
                return (
                    empty(),
                    Some(ActivationError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "LISTEN_FDS exceeds supported file descriptor range",
                    ))),
                );
            };
            let Some(raw_fd) = SD_LISTEN_FDS_START.checked_add(offset_i32) else {
                return (
                    empty(),
                    Some(ActivationError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "LISTEN_FDS overflows file descriptor range",
                    ))),
                );
            };
            raw_fds_list.push(raw_fd);
        }

        let mut names_iter = raw_names
            .as_deref()
            .into_iter()
            .flat_map(|value| value.split(':'));
        let mut entries = Vec::with_capacity(count);
        let mut first_error = None;
        for raw_fd in raw_fds_list {
            let name = names_iter
                .next()
                .filter(|item| !item.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            // SAFETY: `LISTEN_PID` matches this process and `systemd` passed
            // `count` inherited descriptors starting at fd 3
            // (`SD_LISTEN_FDS_START`).
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            if let Err(error) = fcntl_setfd(&owned, FdFlags::CLOEXEC) {
                if first_error.is_none() {
                    first_error = Some(ActivationError::Io(io::Error::from(error)));
                }
                if error == Errno::BADF {
                    // Never drop an invalid fd number so we cannot later close
                    // an unrelated descriptor that reused that slot.
                    let _ = owned.into_raw_fd();
                }
                continue;
            }
            entries.push((name, UnixListener::from(owned)));
        }

        (
            StashState {
                activated: true,
                entries,
            },
            first_error,
        )
    }
}
