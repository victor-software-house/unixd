//! Verified `(dev, ino)` kernel `flock` locks for daemons, self-spawn
//! serialization, and per-key cache exclusion.

use std::fs::{self, File, TryLockError};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{error, fmt, io, thread};

use crate::private::{PathError, ensure_private_dir, open_private_lock};

/// Why acquiring or waiting on a kernel `flock` failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum LockError {
    /// Another process already holds the lock.
    AlreadyHeld,
    /// The lock file or its parent directory is a symlink or owned by another
    /// user.
    UnsafePath,
    /// An underlying OS I/O error.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyHeld => f.write_str("lock is already held by another process"),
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

impl From<PathError> for LockError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::UnsafePath => Self::UnsafePath,
            PathError::Io(io_error) => Self::Io(io_error),
        }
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
    /// locked descriptor's `(dev, ino)` still matches `path`.
    ///
    /// # Errors
    ///
    /// [`LockError::AlreadyHeld`] if another daemon holds the lock,
    /// [`LockError::UnsafePath`] if the directory or lock file is unsafe, or
    /// [`LockError::Io`] on OS failure.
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

/// Exclusive blocking lock held while spawning a managed daemon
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

/// Exclusive per-key lock that unlinks its lock file on [`Drop`] while the
/// kernel `flock` is still active, so lock files exist only while locked.
#[derive(Debug)]
pub struct KeyLockGuard {
    path: PathBuf,
    _file: File,
}

impl KeyLockGuard {
    /// Blocks until `path` is exclusively locked and `(dev, ino)` matches
    /// `path`.
    ///
    /// # Errors
    ///
    /// [`LockError::UnsafePath`] or [`LockError::Io`].
    pub fn lock_exclusive(path: impl AsRef<Path>) -> Result<Self, LockError> {
        let path = path.as_ref();
        loop {
            let file = open_private_lock(path)?;
            file.lock()?;
            if matches_path(path, &file)? {
                return Ok(Self {
                    path: path.to_path_buf(),
                    _file: file,
                });
            }
        }
    }

    /// Non-blocking sibling of [`Self::lock_exclusive`]; returns `Ok(None)`
    /// while another process holds the lock.
    ///
    /// # Errors
    ///
    /// [`LockError::UnsafePath`] or [`LockError::Io`].
    pub fn try_lock_exclusive(path: impl AsRef<Path>) -> Result<Option<Self>, LockError> {
        let path = path.as_ref();
        let file = open_private_lock(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
        }
        Ok(matches_path(path, &file)?.then(|| Self {
            path: path.to_path_buf(),
            _file: file,
        }))
    }
}

impl Drop for KeyLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Waits up to `deadline` for the process owning `lock_path` to release its
/// exclusive `flock`, without spawning any detached blocking thread.
///
/// Returns `Ok(true)` once the lock is released (or absent), and `Ok(false)`
/// if `deadline` expires first.
///
/// # Errors
///
/// [`LockError::UnsafePath`] or [`LockError::Io`] on filesystem error.
pub fn wait_for_release(lock_path: &Path, deadline: Instant) -> Result<bool, LockError> {
    let mut backoff = Duration::from_millis(2);
    let max_backoff = Duration::from_millis(25);
    loop {
        let file = match open_private_lock(lock_path) {
            Ok(file) => file,
            Err(PathError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(true);
            }
            Err(error) => return Err(error.into()),
        };
        match file.try_lock_shared() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(LockError::Io(error)),
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        if left.is_zero() {
            return Ok(false);
        }
        thread::sleep(left.min(backoff));
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
}

/// Waits up to `deadline` for `socket_path` to stop accepting connections.
#[must_use]
pub fn wait_for_socket_closed(socket_path: &Path, deadline: Instant) -> bool {
    let mut backoff = Duration::from_millis(2);
    let max_backoff = Duration::from_millis(25);
    loop {
        if UnixStream::connect(socket_path).is_err() {
            return true;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if left.is_zero() {
            return false;
        }
        thread::sleep(left.min(backoff));
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
}

fn matches_path(path: &Path, file: &File) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(named.dev() == held.dev() && named.ino() == held.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
