//! Symlink-safe, user-owned `0700` directory and `0600` file primitives
//! shared by daemon startup, service installation, and on-disk caches.

use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::SystemTime;
use std::{error, fmt};

use rustix::fs::{Mode, OFlags, fchmod, open};
use rustix::io::Errno;

use crate::identity::own_uid;

/// Why validating or opening a private filesystem path failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum PathError {
    /// The path is a symlink, the wrong file type, or owned by another user,
    /// or has permissions open to group/other.
    UnsafePath,
    /// An underlying OS I/O error.
    Io(io::Error),
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafePath => f.write_str("path is not private to the current user"),
            Self::Io(error) => write!(f, "filesystem I/O failed: {error}"),
        }
    }
}

impl error::Error for PathError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for PathError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Ensures `dir` exists as a real `0700` directory owned by the current user,
/// refusing symlinks and foreign-owned directories.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if `dir` is a symlink, a non-directory entry, or
/// owned by another user; [`PathError::Io`] on OS failure.
pub fn ensure_private_dir(dir: &Path) -> Result<(), PathError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || !owned(&meta) {
                return Err(PathError::UnsafePath);
            }
            set_mode(dir, 0o700)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
            {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(PathError::Io(create_err)),
            }
            validate_private_dir(dir)
        }
        Err(error) => Err(PathError::Io(error)),
    }
}

/// Validates that an existing directory `dir` is a real directory owned by the
/// current user and tightens its permissions to `0700`.
///
/// # Errors
///
/// [`PathError::UnsafePath`] when missing, symlinked, non-directory, or
/// foreign-owned; [`PathError::Io`] if tightening permissions fails.
pub fn validate_private_dir(dir: &Path) -> Result<(), PathError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "missing or inaccessible roots collapse to UnsafePath without echoing paths"
    )]
    let meta = fs::symlink_metadata(dir).map_err(|_| PathError::UnsafePath)?;
    if !meta.file_type().is_dir() || !owned(&meta) {
        return Err(PathError::UnsafePath);
    }
    set_mode(dir, 0o700)
}

/// Opens or creates a `0600` regular lock file at `path` without following a
/// symlink, verifying ownership and tightening mode on the open descriptor.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if `path` is a symlink, non-regular file, or
/// foreign-owned; [`PathError::Io`] on OS failure.
pub fn open_private_lock(path: &Path) -> Result<File, PathError> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let file = match open(path, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => File::from(fd),
        Err(errno) => {
            return Err(match fs::symlink_metadata(path) {
                Ok(meta) if !meta.file_type().is_file() => PathError::UnsafePath,
                _ => PathError::Io(errno.into()),
            });
        }
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || !owned(&meta) {
        return Err(PathError::UnsafePath);
    }
    fchmod(&file, Mode::RUSR | Mode::WUSR).map_err(|errno| PathError::Io(errno.into()))?;
    Ok(file)
}

/// Opens an existing regular private file read-only without following a
/// symlink, verifying ownership by the current user and capping the open to
/// non-blocking descriptors. Returns `Ok(None)` when absent, non-regular, or
/// larger than `max_bytes`.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if owned by another user, and [`PathError::Io`] on
/// unexpected OS errors.
pub fn open_private_file(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(File, Metadata)>, PathError> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(errno) => {
            return match fs::symlink_metadata(path) {
                Ok(meta) if !meta.file_type().is_file() => Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                _ => Err(PathError::Io(errno.into())),
            };
        }
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return Ok(None);
    }
    if !owned(&meta) {
        return Err(PathError::UnsafePath);
    }
    Ok(Some((file, meta)))
}

/// Reads a regular file up to `max_bytes` without following a symlink.
/// Returns `Ok(None)` when the path is absent, non-regular, or larger
/// than `max_bytes`.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if owned by another user, and [`PathError::Io`] on
/// unexpected OS I/O errors.
pub fn read_private_file(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(Vec<u8>, Metadata)>, PathError> {
    let Some((file, meta)) = open_private_file(path, max_bytes)? else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Ok(None);
    }
    Ok(Some((bytes, meta)))
}

/// Writes `bytes` to a brand-new `0600` file `dir/name` using
/// `O_CREAT | O_EXCL | O_NOFOLLOW`, leaving an existing file untouched.
///
/// # Errors
///
/// [`PathError::Io`] on write failure.
pub fn create_private_file_noclobber(
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), PathError> {
    let target = dir.join(name);
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut file = match open(&target, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => File::from(fd),
        Err(Errno::EXIST) => return Ok(()),
        Err(errno) => return Err(PathError::Io(errno.into())),
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Returns `Ok(Some(meta))` if `path` is a regular file, removes anything else
/// at `path` without following symlinks and returns `Ok(None)`, or returns
/// `Ok(None)` when absent.
///
/// # Errors
///
/// Returns an OS I/O error if stating or removing `path` fails.
pub fn regular_or_remove(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(meta)),
        Ok(_) => {
            remove_if_present(path)?;
            Ok(None)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Sets the modification time of `path` without following a symlink.
///
/// # Errors
///
/// Returns an OS I/O error if opening or updating mtime fails.
pub fn touch_nofollow(path: &Path, time: SystemTime) -> io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty())?);
    file.set_modified(time)
}

/// Removes a file, symlink, or directory at `path` without following symlinks;
/// succeeds when already absent.
///
/// # Errors
///
/// Returns an OS I/O error on failure other than `NotFound`.
pub fn remove_if_present(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Flushes directory entries to durable storage so renames survive a crash.
///
/// # Errors
///
/// Returns an OS I/O error if opening or syncing `path` fails.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Orders file data writes before a subsequent rename without waiting for a
/// full drive flush where the OS exposes a write barrier.
///
/// On macOS this calls `fcntl(fd, F_BARRIERFSYNC)` and falls back to
/// [`File::sync_data`] if the filesystem declines the barrier; elsewhere it
/// calls [`File::sync_data`].
///
/// # Errors
///
/// Returns an OS I/O error when data synchronization fails.
pub fn sync_file_barrier(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if macos_barrier_fsync(file).is_ok() {
        return Ok(());
    }
    file.sync_data()
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes F_BARRIERFSYNC only through fcntl(2)"
)]
fn macos_barrier_fsync(file: &File) -> io::Result<()> {
    use std::ffi::c_int;
    use std::os::fd::AsRawFd as _;

    // `F_BARRIERFSYNC` from macOS `<sys/fcntl.h>`.
    const F_BARRIERFSYNC: c_int = 85;

    unsafe extern "C" {
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    // SAFETY: `file.as_raw_fd()` is an open descriptor owned by `file`, and
    // `F_BARRIERFSYNC` takes no additional arguments.
    let rc = unsafe { fcntl(file.as_raw_fd(), F_BARRIERFSYNC) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn owned(meta: &Metadata) -> bool {
    meta.uid() == own_uid()
}

fn set_mode(path: &Path, mode: u32) -> Result<(), PathError> {
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(())
}
