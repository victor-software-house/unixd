//! Unified listener acquisition for verified service-manager socket activation
//! (`launchd` / `systemd --user`) and hardened self-spawn behind verified
//! kernel flocks.

use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::{env, error, fmt, fs, io, path};

use unixd_os::activation::{
    ActivationError, DEFAULT_SOCKET_NAME, activate_named_socket, activate_named_sockets,
};
use unixd_os::hardening::{detach_session, raise_nofile_limit};
use unixd_os::lock::{InstanceLock, LockError};
use unixd_os::private::{PathError, ensure_private_dir};
use unixd_os::socket::{SocketProbe, bind_private_socket, probe_socket, verify_activated_socket};

/// Readiness line written by a managed daemon once its socket is bound.
pub(crate) const READY_LINE: &str = "ready";

/// Instance lock file name held by a managed daemon inside its runtime dir.
pub(crate) const DAEMON_LOCK_NAME: &str = "daemon.lock";

/// How a managed daemon announces that its listening socket is ready.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadyNotify {
    /// Do not write any readiness line (for interactive runs or tests).
    None,
    /// Write `ready\n` to standard output and flush once bound.
    #[default]
    Stdout,
}

/// How a daemon gets its listening Unix socket.
#[derive(Debug)]
pub enum ListenerSource {
    /// Adopt and verify the primary listening socket from `launchd` or
    /// `systemd --user`. Tries named activation under
    /// [`crate::DEFAULT_SOCKET_NAME`] (`"Listener"`) first and falls back to
    /// legacy standard-input activation (`inetdCompatibility` /
    /// `StandardInput=socket`) when no named descriptor was passed. Use
    /// [`Self::ActivatedNamed`] for custom socket names.
    Activated,
    /// Adopt and verify one named listening socket from `launchd`
    /// (`launch_activate_socket`) or `systemd --user` (`LISTEN_PID`,
    /// `LISTEN_FDS`, `LISTEN_FDNAMES`) without reading or modifying fd `0`.
    /// Verifies `0600` socket permissions inside a `0700` user-owned directory,
    /// moves to `/`, raises `RLIMIT_NOFILE`, sets `O_CLOEXEC` and non-blocking
    /// mode, and never unlinks the socket on exit.
    ActivatedNamed(String),
    /// Bind and own a private `0600` socket inside a `0700` runtime directory
    /// under a verified `daemon.lock` instance lock with host listen backlog.
    /// Unlinks the socket on clean exit while the lock is still active.
    Managed {
        /// Private runtime directory containing the socket and `daemon.lock`.
        dir: PathBuf,
        /// Socket file name inside `dir` (for example `daemon.sock`).
        socket_name: String,
        /// Detach session with `setsid` and move to `/`.
        detach: bool,
        /// Readiness notification policy.
        ready_notify: ReadyNotify,
    },
    /// Serve an already-bound `UnixListener` (for tests or custom
    /// supervisors). Never unlinks any socket path.
    Bound(UnixListener),
}

impl ListenerSource {
    /// Standard production self-spawn configuration: detaches into its own
    /// session, moves to `/`, binds `<dir>/<socket_name>`, and writes `ready`
    /// to stdout.
    pub fn managed(dir: impl Into<PathBuf>, socket_name: impl Into<String>) -> Self {
        Self::Managed {
            dir: dir.into(),
            socket_name: socket_name.into(),
            detach: true,
            ready_notify: ReadyNotify::Stdout,
        }
    }

    /// Adopts one named socket from the platform service manager without
    /// touching standard input.
    pub fn activated_named(name: impl Into<String>) -> Self {
        Self::ActivatedNamed(name.into())
    }

    /// Adopts a set of named sockets (for example `&["rpc", "mcp"]`) from
    /// `launchd` or `systemd --user` without reading fd `0`.
    ///
    /// Changes working directory to `/` and raises `RLIMIT_NOFILE` once before
    /// verifying every adopted descriptor.
    ///
    /// # Errors
    ///
    /// [`StartupError::NotActivated`] if no activation descriptors were passed,
    /// [`StartupError::SocketNotFound`] if any requested name is absent,
    /// [`StartupError::UnsafePath`] if a socket fails private permission
    /// checks, or [`StartupError::Io`] on OS failure.
    pub fn bind_named_set(names: &[&str]) -> Result<Vec<(String, BoundListener)>, StartupError> {
        env::set_current_dir("/")?;
        let _ = raise_nofile_limit();
        let sockets = activate_named_sockets(names)?;
        Ok(sockets
            .into_iter()
            .map(|entry| {
                (
                    entry.name,
                    BoundListener {
                        listener: entry.listener,
                        guard: ListenerGuard {
                            owned_socket: None,
                            _lock: None,
                        },
                    },
                )
            })
            .collect())
    }

    /// Acquires and binds the listening socket according to this source.
    ///
    /// # Errors
    ///
    /// [`StartupError::AlreadyRunning`] if another managed daemon locks
    /// `daemon.lock` or answers on the socket, [`StartupError::NotActivated`]
    /// or [`StartupError::SocketNotFound`] for missing named activation
    /// sockets, [`StartupError::UnsafePath`] if the directory, lock, or
    /// activated socket is not private to the current user, or
    /// [`StartupError::Io`] on OS failure.
    pub fn bind(self) -> Result<BoundListener, StartupError> {
        match self {
            Self::Activated => {
                env::set_current_dir("/")?;
                let _ = raise_nofile_limit();
                let listener = match activate_named_socket(DEFAULT_SOCKET_NAME) {
                    Ok(listener) => listener,
                    Err(ActivationError::NotActivated | ActivationError::SocketNotFound(_)) => {
                        let owned = io::stdin().as_fd().try_clone_to_owned()?;
                        let listener = UnixListener::from(owned);
                        verify_activated_socket(&listener)?;
                        listener.set_nonblocking(true)?;
                        listener
                    }
                    Err(error) => return Err(error.into()),
                };
                Ok(BoundListener {
                    listener,
                    guard: ListenerGuard {
                        owned_socket: None,
                        _lock: None,
                    },
                })
            }
            Self::ActivatedNamed(name) => {
                env::set_current_dir("/")?;
                let _ = raise_nofile_limit();
                let listener = activate_named_socket(&name)?;
                Ok(BoundListener {
                    listener,
                    guard: ListenerGuard {
                        owned_socket: None,
                        _lock: None,
                    },
                })
            }
            Self::Managed {
                dir,
                socket_name,
                detach,
                ready_notify,
            } => bind_managed(&ManagedConfig {
                dir: &dir,
                socket_name: &socket_name,
                detach,
                ready_notify,
            }),
            Self::Bound(listener) => {
                listener.set_nonblocking(true)?;
                Ok(BoundListener {
                    listener,
                    guard: ListenerGuard {
                        owned_socket: None,
                        _lock: None,
                    },
                })
            }
        }
    }
}

struct ManagedConfig<'a> {
    dir: &'a Path,
    socket_name: &'a str,
    detach: bool,
    ready_notify: ReadyNotify,
}

fn bind_managed(cfg: &ManagedConfig<'_>) -> Result<BoundListener, StartupError> {
    let dir = path::absolute(cfg.dir)?;
    if cfg.detach {
        detach_session()?;
    }
    let _ = raise_nofile_limit();
    ensure_private_dir(&dir)?;
    let lock = InstanceLock::try_acquire(dir.join(DAEMON_LOCK_NAME))?;
    let socket_path = dir.join(cfg.socket_name);
    match probe_socket(&socket_path)? {
        SocketProbe::Absent => {}
        SocketProbe::Stale => {
            if let Err(error) = fs::remove_file(&socket_path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(StartupError::Io(error));
            }
        }
        SocketProbe::Live => return Err(StartupError::AlreadyRunning),
    }
    let listener = bind_private_socket(&socket_path)?;
    match cfg.ready_notify {
        ReadyNotify::None => {}
        ReadyNotify::Stdout => {
            let mut out = io::stdout();
            writeln!(out, "{READY_LINE}")?;
            out.flush()?;
        }
    }
    Ok(BoundListener {
        listener,
        guard: ListenerGuard {
            owned_socket: Some(socket_path),
            _lock: Some(lock),
        },
    })
}

/// An acquired non-blocking `UnixListener` together with any managed instance
/// lock and owned socket path.
#[derive(Debug)]
pub struct BoundListener {
    listener: UnixListener,
    guard: ListenerGuard,
}

impl BoundListener {
    /// Returns a reference to the underlying non-blocking `UnixListener`.
    #[must_use]
    pub const fn listener(&self) -> &UnixListener {
        &self.listener
    }

    /// Returns the managed socket path when this listener created the socket
    /// file.
    #[must_use]
    pub fn owned_socket(&self) -> Option<&Path> {
        self.guard.owned_socket.as_deref()
    }

    pub(crate) fn into_parts(self) -> (UnixListener, ListenerGuard) {
        (self.listener, self.guard)
    }
}

#[derive(Debug)]
pub(crate) struct ListenerGuard {
    owned_socket: Option<PathBuf>,
    _lock: Option<InstanceLock>,
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.owned_socket {
            let _ = fs::remove_file(path);
        }
    }
}

/// Why acquiring a listener or starting a daemon failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartupError {
    /// Another daemon already locks `daemon.lock` or answers on the socket.
    AlreadyRunning,
    /// The process was not started with service-manager socket activation.
    NotActivated,
    /// The requested named activation socket was not passed by the service
    /// manager.
    SocketNotFound(String),
    /// The runtime directory, lock path, or activated socket is not private to
    /// the current user.
    UnsafePath,
    /// An underlying OS error.
    Io(io::Error),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another daemon instance is already running"),
            Self::NotActivated => f.write_str("process has no activated sockets"),
            Self::SocketNotFound(name) => {
                write!(f, "activated socket `{name}` was not provided")
            }
            Self::UnsafePath => f.write_str("runtime path is not private to the current user"),
            Self::Io(error) => write!(f, "daemon I/O failed: {error}"),
        }
    }
}

impl error::Error for StartupError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::AlreadyRunning
            | Self::NotActivated
            | Self::SocketNotFound(_)
            | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for StartupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PathError> for StartupError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::Io(io_error) => Self::Io(io_error),
            PathError::UnsafePath | _ => Self::UnsafePath,
        }
    }
}

impl From<LockError> for StartupError {
    fn from(error: LockError) -> Self {
        match error {
            LockError::AlreadyHeld => Self::AlreadyRunning,
            LockError::Io(io_error) => Self::Io(io_error),
            LockError::UnsafePath | _ => Self::UnsafePath,
        }
    }
}

impl From<ActivationError> for StartupError {
    fn from(error: ActivationError) -> Self {
        match error {
            ActivationError::NotActivated => Self::NotActivated,
            ActivationError::SocketNotFound(name) => Self::SocketNotFound(name),
            ActivationError::UnsafePath => Self::UnsafePath,
            ActivationError::Io(io_error) => Self::Io(io_error),
            _ => Self::Io(io::Error::other(error.to_string())),
        }
    }
}
