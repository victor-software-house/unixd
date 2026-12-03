//! Verified kernel `flock` instance and start locks (`O_NOFOLLOW`, `0600`,
//! `(dev, ino)` path verification).

use std::fs::{self, File, TryLockError};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{error, fmt, io, thread};

use rustix::fs::{Mode, OFlags, fchmod, open};

use super::socket::ensure_private_dir;
use super::sys::own_uid;

/// Why acquiring a daemon lock failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum LockError {
    /// Another daemon already holds the instance lock.
    AlreadyHeld,
    /// The lock file or its parent directory is a symlink or owned by another
    /// user.
    UnsafePath,
    /// An underlying OS error.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyHeld => f.write_str("daemon instance lock is already held"),
            Self::UnsafePath => f.write_str("lock path is not a user-owned regular file"),
            Self::Io(error) => write!(f, "lock I/O failed: {error}"),
        }
    }
}

impl error::Error for LockError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::AlreadyHeld | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for LockError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Exclusive non-blocking instance lock held for the lifetime of a managed
/// daemon (`<dir>/daemon.lock`).
#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    _file: File,
}

impl InstanceLock {
    /// Acquires the exclusive non-blocking lock at `path`, verifying that the
    /// locked file's `(dev, ino)` still matches `path`.
    ///
    /// # Errors
    ///
    /// [`LockError::AlreadyHeld`] if another daemon holds the lock,
    /// [`LockError::UnsafePath`] if the directory or lock file is a symlink or
    /// owned by another user, or [`LockError::Io`] on OS failure.
    pub fn try_acquire(path: impl AsRef<Path>) -> Result<Self, LockError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        loop {
            let file = open_private_lock(path)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(LockError::AlreadyHeld),
                Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
            }
            if matches_path(path, &file)? {
                return Ok(Self {
                    path: path.to_path_buf(),
                    _file: file,
                });
            }
        }
    }

    /// Path of the held lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Exclusive blocking lock held by a client while spawning a managed daemon
/// (`<dir>/start.lock`), serializing concurrent first starts.
#[derive(Debug)]
pub struct StartLock {
    _file: File,
}

impl StartLock {
    /// Acquires the exclusive blocking start lock at `path`, verifying
    /// `(dev, ino)` against `path`.
    ///
    /// # Errors
    ///
    /// [`LockError::UnsafePath`] or [`LockError::Io`].
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, LockError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        loop {
            let file = open_private_lock(path)?;
            file.lock()?;
            if matches_path(path, &file)? {
                return Ok(Self { _file: file });
            }
        }
    }
}

/// Waits up to `deadline` for the daemon holding `lock_path` to release its
/// exclusive `flock`, using a blocking shared lock so it returns immediately
/// on exit without sleep polling. Returns `true` if released in time.
pub(crate) fn wait_for_release(lock_path: &Path, deadline: Instant) -> Result<bool, LockError> {
    let file = match open_private_lock(lock_path) {
        Ok(file) => file,
        Err(LockError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => return Ok(true),
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Ok(false);
    };
    if remaining.is_zero() {
        return Ok(false);
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(file.lock_shared());
    });
    match rx.recv_timeout(remaining) {
        Ok(Ok(())) => Ok(true),
        Ok(Err(error)) => Err(LockError::Io(error)),
        Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => Ok(false),
    }
}

/// Waits briefly for a path to stop accepting connections if no lock file is
/// present (e.g. a daemon whose lock lives elsewhere).
pub(crate) fn wait_for_socket_closed(socket_path: &Path, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if UnixStream::connect(socket_path).is_err() {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        thread::sleep(left.min(Duration::from_millis(25)));
    }
    UnixStream::connect(socket_path).is_err()
}

fn open_private_lock(path: &Path) -> Result<File, LockError> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let file = match open(path, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => File::from(fd),
        Err(errno) => {
            return Err(match fs::symlink_metadata(path) {
                Ok(meta) if !meta.file_type().is_file() => LockError::UnsafePath,
                _ => LockError::Io(errno.into()),
            });
        }
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != own_uid() {
        return Err(LockError::UnsafePath);
    }
    fchmod(&file, Mode::RUSR | Mode::WUSR).map_err(|errno| LockError::Io(errno.into()))?;
    Ok(file)
}

fn matches_path(path: &Path, file: &File) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(named.dev() == held.dev() && named.ino() == held.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
