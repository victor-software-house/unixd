//! Zero-Tokio persistent OS credential stores returning zeroized
//! [`SecretBox`] values.
//!
//! - On macOS (`macos`), `macos::MacosKeychain` talks directly to
//!   `Security.framework` Data Protection Keychain (`KeychainSync::Local` or
//!   `KeychainSync::ICloud`) with Developer ID signature verification and no
//!   Legacy Login Keychain or ad-hoc fallback.
//! - On Linux (`linux`), [`CredentialsDir`] reads `systemd`
//!   `$CREDENTIALS_DIRECTORY` entries with symlink/FIFO rejection and bounded
//!   reads, and `linux::KeyutilsKeystore` talks to the kernel keyring via
//!   direct `add_key` and `keyctl` (`KEYCTL_SEARCH`, `KEYCTL_READ`,
//!   `KEYCTL_UNLINK`) syscalls.

mod credentials_dir;
#[cfg(target_os = "linux")]
#[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
pub mod linux;
#[cfg(target_os = "macos")]
#[cfg_attr(docsrs, doc(cfg(target_os = "macos")))]
pub mod macos;
#[cfg(target_os = "macos")]
mod macos_cf;

use std::{error::Error as StdError, fmt, io};

pub use credentials_dir::CredentialsDir;
use secrecy::SecretBox;

/// Default upper bound on bytes read from a persistent credential store
/// (`64 KiB`). Setting a store's `max_bytes` to `0` disables the cap.
pub const DEFAULT_MAX_SECRET_BYTES: usize = 64 * 1024;

/// Why a persistent OS keystore operation failed.
///
/// Neither `Display` nor `Debug` ever includes secret values.
#[derive(Debug)]
#[non_exhaustive]
pub enum KeystoreError {
    /// Service, account, or option value was empty, contained a NUL byte, or
    /// failed path safety checks.
    InvalidInput(&'static str),
    /// The running macOS binary lacks a valid Apple-anchored Developer ID code
    /// signature with hardened runtime enabled.
    NotDeveloperIdSigned,
    /// The keystore backend is unavailable or unsupported in the current
    /// environment.
    Unavailable(&'static str),
    /// The underlying OS keystore is locked (`errSecInteractionNotAllowed`).
    Locked,
    /// The stored secret exceeded the configured read byte limit.
    TooLarge {
        /// Configured byte cap that was exceeded.
        limit: usize,
    },
    /// The stored secret bytes were not valid UTF-8.
    InvalidUtf8,
    /// A platform keystore API returned a non-zero OS status code.
    Os(i32),
    /// An underlying OS I/O error.
    Io(io::Error),
}

impl fmt::Display for KeystoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(reason) => write!(f, "invalid keystore input: {reason}"),
            Self::NotDeveloperIdSigned => {
                f.write_str("binary lacks a valid Developer ID signature with hardened runtime")
            }
            Self::Unavailable(reason) => write!(f, "keystore backend unavailable: {reason}"),
            Self::Locked => f.write_str("OS keystore is locked"),
            Self::TooLarge { limit } => {
                write!(f, "stored secret exceeds {limit}-byte read limit")
            }
            Self::InvalidUtf8 => f.write_str("stored secret is not valid UTF-8"),
            Self::Os(status) => write!(f, "OS keystore operation failed ({status})"),
            Self::Io(err) => write!(f, "keystore I/O failed: {err}"),
        }
    }
}

impl StdError for KeystoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidInput(_)
            | Self::NotDeveloperIdSigned
            | Self::Unavailable(_)
            | Self::Locked
            | Self::TooLarge { limit: _ }
            | Self::InvalidUtf8
            | Self::Os(_) => None,
        }
    }
}

impl From<io::Error> for KeystoreError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Synchronous, zero-Tokio interface to a persistent OS credential store.
pub trait Keystore: fmt::Debug + Send + Sync {
    /// Short machine-readable backend identifier (for example
    /// `"macos-data-protection"` or `"credentials-directory"`).
    fn label(&self) -> &'static str;

    /// Reads the secret stored under `(service, account)`, returning `Ok(None)`
    /// when absent.
    ///
    /// # Errors
    ///
    /// Returns [`KeystoreError`] when inputs are invalid, the backend is
    /// unavailable or locked, the payload exceeds limits or is non-UTF-8, or
    /// the OS rejects the call.
    fn get(&self, service: &str, account: &str)
    -> Result<Option<SecretBox<String>>, KeystoreError>;

    /// Stores or replaces `secret` under `(service, account)`.
    ///
    /// # Errors
    ///
    /// Returns [`KeystoreError`] when inputs are invalid, the backend is
    /// read-only or unavailable, or the OS rejects the write.
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), KeystoreError>;

    /// Deletes the secret stored under `(service, account)`, returning `true`
    /// when an entry was removed and `false` when it was already absent.
    ///
    /// # Errors
    ///
    /// Returns [`KeystoreError`] when inputs are invalid, the backend is
    /// read-only or unavailable, or the OS rejects the delete.
    fn delete(&self, service: &str, account: &str) -> Result<bool, KeystoreError>;
}

pub(crate) fn validate_service_account(service: &str, account: &str) -> Result<(), KeystoreError> {
    if service.is_empty() || service.contains('\0') {
        return Err(KeystoreError::InvalidInput(
            "service must be non-empty and NUL-free",
        ));
    }
    if account.is_empty() || account.contains('\0') {
        return Err(KeystoreError::InvalidInput(
            "account must be non-empty and NUL-free",
        ));
    }
    Ok(())
}
