//! Unified listener acquisition for both service-manager socket activation
//! (`launchd` / `systemd --user`) and hardened self-spawn behind verified
//! kernel flocks.

use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::{env, error, fmt, fs, io, path};

use crate::platform::lock::{InstanceLock, LockError};
use crate::platform::socket::{SocketProbe, bind_private_socket, ensure_private_dir, probe_socket};
use crate::platform::sys::{detach_session, raise_nofile_limit};

/// Readiness line written to stdout by a managed daemon once its socket is
/// bound and accepting connections.
pub(crate) const READY_LINE: &str = "ready";

/// Default lock file name held by a managed daemon in its runtime directory.
pub(crate) const DAEMON_LOCK_NAME: &str = "daemon.lock";

/// Default lock file name held by a client while spawning a managed daemon.
pub(crate) const START_LOCK_NAME: &str = "start.lock";

/// How a daemon obtains its listening Unix socket.
#[derive(Debug)]
pub enum ListenerSource {
    /// Adopt the listening socket passed on standard input by `launchd`
    /// (`inetdCompatibility` `Wait = true`) or `systemd --user`
    /// (`StandardInput=socket`). Changes working directory to `/` and never
    /// unlinks the socket on exit.
    Activated,
    /// Bind and own a private `0600` socket inside a `0700` runtime directory
    /// under a verified `daemon.lock` instance lock. Unlinks the socket on
    /// clean exit while still holding the lock.
    Managed {
        /// Private runtime directory holding the socket and `daemon.lock`.
        dir: PathBuf,
        /// Socket file name inside `dir` (for example `daemon.sock`).
        socket_name: String,
        /// Detach session with `setsid` and change working directory to `/`.
        /// Set to `true` for real daemons and `false` for in-process tests.
        detach: bool,
        /// Write `ready\n` to stdout once bound so a spawning client can
        /// connect immediately without polling.
        notify_ready: bool,
    },
    /// Serve an already-bound `UnixListener` (useful for tests or custom
    /// supervisor integrations). Never unlinks any socket path.
    Bound(UnixListener),
}

impl ListenerSource {
    /// Standard production self-spawn configuration: detaches into its own
    /// session, moves to `/`, binds `<dir>/<socket_name>`, and prints `ready`
    /// on stdout.
    pub fn managed(dir: impl Into<PathBuf>, socket_name: impl Into<String>) -> Self {
        Self::Managed {
            dir: dir.into(),
            socket_name: socket_name.into(),
            detach: true,
            notify_ready: true,
        }
    }

    /// Acquires and binds the listening socket according to this source.
    ///
    /// # Errors
    ///
    /// [`StartupError::AlreadyRunning`] if another managed daemon holds
    /// `daemon.lock` or answers on the socket, [`StartupError::UnsafePath`] if
    /// the directory or lock is a symlink or owned by another user, or
    /// [`StartupError::Io`] on OS failure.
    pub fn bind(self) -> Result<BoundListener, StartupError> {
        match self {
            Self::Activated => {
                env::set_current_dir("/")?;
                let _ = raise_nofile_limit();
                let owned = io::stdin().as_fd().try_clone_to_owned()?;
                let listener = UnixListener::from(owned);
                listener.set_nonblocking(true)?;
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
                notify_ready,
            } => bind_managed(&ManagedConfig {
                dir: &dir,
                socket_name: &socket_name,
                detach,
                notify_ready,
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
    notify_ready: bool,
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
    if cfg.notify_ready {
        let mut out = io::stdout();
        writeln!(out, "{READY_LINE}")?;
        out.flush()?;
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
/// lock and owned socket path. Dropping it removes the socket file (for
/// [`ListenerSource::Managed`] only) before releasing `daemon.lock`.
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

    /// Returns the managed socket path, if this daemon owns the socket file.
    #[must_use]
    pub fn owned_socket(&self) -> Option<&Path> {
        self.guard.owned_socket.as_deref()
    }

    /// Consumes the wrapper and returns its parts so a server can drop the
    /// listener (stopping accept) before draining connections and releasing
    /// the lock.
    pub(crate) fn into_parts(self) -> (UnixListener, ListenerGuard) {
        (self.listener, self.guard)
    }
}

/// Holds the managed socket path and instance lock across drain so the socket
/// is removed and `daemon.lock` is released only once drain completes.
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

/// Why starting or running a daemon failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartupError {
    /// Another daemon already holds `daemon.lock` or answers on the socket.
    AlreadyRunning,
    /// The runtime directory or lock path is a symlink or owned by another
    /// user.
    UnsafePath,
    /// An underlying OS error.
    Io(io::Error),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another daemon instance is already running"),
            Self::UnsafePath => f.write_str("runtime path is not private to the current user"),
            Self::Io(error) => write!(f, "daemon I/O failed: {error}"),
        }
    }
}

impl error::Error for StartupError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::AlreadyRunning | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for StartupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<LockError> for StartupError {
    fn from(error: LockError) -> Self {
        match error {
            LockError::AlreadyHeld => Self::AlreadyRunning,
            LockError::UnsafePath => Self::UnsafePath,
            LockError::Io(io_error) => Self::Io(io_error),
        }
    }
}
