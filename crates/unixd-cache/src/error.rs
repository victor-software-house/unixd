use std::{error, fmt, io};

use unixd_os::lock::LockError;
use unixd_os::private::PathError;

/// Why a cache operation failed.
///
/// No variant carries a path, a key value, or file contents, so an error is
/// safe to log and to return across a process boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The root, or a directory or lock file under it, is a symlink, the wrong
    /// kind of file, or owned by another user.
    UnsafeRoot,
    /// A filesystem call failed.
    Io(io::ErrorKind),
    /// A file lock could not be taken.
    Lock,
    /// The same key part name was given twice.
    DuplicateKeyPart(String),
    /// A value could not be serialized.
    Encode,
}

impl Error {
    pub(crate) fn io(error: &io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<PathError> for Error {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unixd_os::private::PathError is non_exhaustive across crate boundaries"
    )]
    fn from(error: PathError) -> Self {
        match error {
            PathError::UnsafePath => Self::UnsafeRoot,
            PathError::Io(io_error) => Self::io(&io_error),
            _ => Self::Io(io::ErrorKind::Other),
        }
    }
}

impl From<LockError> for Error {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unixd_os::lock::LockError is non_exhaustive across crate boundaries"
    )]
    fn from(error: LockError) -> Self {
        match error {
            LockError::AlreadyHeld => Self::Lock,
            LockError::UnsafePath => Self::UnsafeRoot,
            LockError::Io(io_error) => Self::io(&io_error),
            _ => Self::Lock,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeRoot => f.write_str("cache root is not a private directory"),
            Self::Io(kind) => write!(f, "cache I/O failed: {kind}"),
            Self::Lock => f.write_str("cache lock could not be taken"),
            Self::DuplicateKeyPart(name) => write!(f, "key part `{name}` given twice"),
            Self::Encode => f.write_str("value could not be serialized"),
        }
    }
}

impl error::Error for Error {}
