use std::{
    error::Error as StdError,
    fmt,
    io::{self, ErrorKind},
};

use unixd_os::{lock::LockError, private::PathError};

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
    Io(ErrorKind),
    /// A file lock could not be taken.
    Lock,
    /// The same key part name was given twice.
    DuplicateKeyPart(String),
    /// A value could not be serialized or compressed.
    Encode,
    /// No valid entry or referenced blob existed for revalidation.
    NotFound,
    /// A stored or streamed blob did not match the expected SHA-256 digest.
    DigestMismatch,
    /// A blob uses an encoding whose feature is not enabled in this build.
    UnsupportedEncoding,
}

impl Error {
    pub(crate) fn io(error: &io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<PathError> for Error {
    fn from(error: PathError) -> Self {
        match error {
            PathError::UnsafePath => Self::UnsafeRoot,
            PathError::Io(io_error) => Self::io(&io_error),
            _ => Self::Io(ErrorKind::Other),
        }
    }
}

impl From<LockError> for Error {
    fn from(error: LockError) -> Self {
        match error {
            LockError::UnsafePath => Self::UnsafeRoot,
            LockError::Io(io_error) => Self::io(&io_error),
            LockError::AlreadyHeld | _ => Self::Lock,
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
            Self::NotFound => f.write_str("cache entry or blob does not exist"),
            Self::DigestMismatch => f.write_str("blob SHA-256 digest mismatch"),
            Self::UnsupportedEncoding => {
                f.write_str("blob encoding is not supported in this build")
            }
        }
    }
}

impl StdError for Error {}
