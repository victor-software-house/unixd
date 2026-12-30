//! 256-bit bearer-token provisioning, constant-time verification,
//! `unixd-secrets` in-memory storage, macOS Data Protection Keychain
//! integration, and peer-authorized Unix socket token export.

pub mod export;
pub(crate) mod file;
#[cfg(target_os = "macos")]
mod macos;

use std::{error::Error, fmt, hint::black_box, io, path::PathBuf, time::Duration};

pub use export::{TokenExportServer, export_token_from_socket};
use file::{generate_random_hex, load_or_create_private_file};
use unixd_os::private::PathError;
use unixd_secrets::{SecretBox, SecretLimits, SecretStore, Zeroize as _};

/// Default macOS Data Protection Keychain service name for the MCP router
/// bearer token.
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "com.victor-software-house.unixd.mcp-token";
/// Default macOS Data Protection Keychain account name.
pub const DEFAULT_KEYCHAIN_ACCOUNT: &str = "bearer";
/// Default filename used inside a private `0700` runtime directory on Linux and
/// unsigned local macOS builds.
pub const DEFAULT_TOKEN_FILENAME: &str = "router.token";

const TOKEN_STORE_KEY: &str = "mcp_router_bearer";
pub(super) const TOKEN_RANDOM_BYTES: usize = 32;
pub(super) const TOKEN_HEX_LEN: usize = TOKEN_RANDOM_BYTES * 2;

/// Where [`TokenStore`] persists the router bearer token.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenStorage {
    /// Automatically selects the macOS Data Protection Keychain on Developer ID
    /// signed macOS builds (failing closed if Keychain access fails, never
    /// writing a plaintext file) and a `0600` runtime file inside `runtime_dir`
    /// on Linux and unsigned local dev/test macOS builds.
    Auto {
        /// Private `0700` runtime directory for Linux / unsigned dev fallback.
        runtime_dir: PathBuf,
        /// Keychain `kSecAttrService` on signed macOS builds.
        keychain_service: String,
        /// Keychain `kSecAttrAccount` on signed macOS builds.
        keychain_account: String,
    },
    /// Always use the macOS Data Protection Keychain (fails closed on
    /// non-macOS platforms).
    Keychain {
        /// Keychain `kSecAttrService`.
        service: String,
        /// Keychain `kSecAttrAccount`.
        account: String,
    },
    /// Store the token in an explicit `0600` private file (`O_NOFOLLOW`).
    /// Refused on Developer ID signed macOS builds.
    PrivateFile(PathBuf),
}

impl TokenStorage {
    /// Standard [`Self::Auto`] storage using [`DEFAULT_KEYCHAIN_SERVICE`] and
    /// [`DEFAULT_KEYCHAIN_ACCOUNT`].
    #[must_use]
    pub fn auto(runtime_dir: impl Into<PathBuf>) -> Self {
        Self::Auto {
            runtime_dir: runtime_dir.into(),
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            keychain_account: DEFAULT_KEYCHAIN_ACCOUNT.to_owned(),
        }
    }

    /// Forces macOS Data Protection Keychain storage under `service` and
    /// `account`.
    #[must_use]
    pub fn keychain(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self::Keychain {
            service: service.into(),
            account: account.into(),
        }
    }

    /// Explicit `0600` file storage at `path` (rejected on Developer ID signed
    /// macOS builds).
    #[must_use]
    pub fn private_file(path: impl Into<PathBuf>) -> Self {
        Self::PrivateFile(path.into())
    }
}

/// Active persistence backend chosen by [`TokenStore::provision_or_load`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenBackend {
    /// macOS Data Protection Keychain (`kSecUseDataProtectionKeychain`).
    MacosDataProtectionKeychain,
    /// `0600` per-user runtime file inside a `0700` user-owned directory.
    PrivateRuntimeFile,
}

/// Zeroized bearer token value whose `Debug` and `Display` implementations
/// always redact the secret.
pub struct BearerToken {
    value: String,
}

impl BearerToken {
    /// Validates and wraps a bearer token string (must be non-empty ASCII
    /// visible characters without whitespace or control characters).
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::InvalidToken`] if `value` is empty or contains
    /// whitespace or non-ASCII control characters.
    pub fn try_new(value: String) -> Result<Self, TokenError> {
        if value.is_empty()
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b' ')
        {
            #[expect(
                clippy::collection_is_never_read,
                reason = "buffer is zeroized in place before drop to scrub invalid token bytes"
            )]
            let mut doomed = value;
            doomed.zeroize();
            return Err(TokenError::InvalidToken);
        }
        Ok(Self { value })
    }

    /// Exposes the raw bearer token string for header construction or CLI
    /// export.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.value
    }

    /// Compares `candidate` against this token in constant time.
    #[must_use]
    pub fn constant_time_eq(&self, candidate: &str) -> bool {
        constant_time_str_eq(&self.value, candidate)
    }
}

impl Drop for BearerToken {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken([REDACTED])")
    }
}

impl fmt::Display for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Why provisioning, loading, or exporting a bearer token failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum TokenError {
    /// Stored or supplied token was empty or malformed.
    InvalidToken,
    /// Plaintext file storage was requested on a Developer ID signed macOS
    /// build.
    PlaintextForbiddenOnSignedBuild,
    /// Data Protection Keychain is unavailable on this platform.
    KeychainUnavailable,
    /// macOS Data Protection Keychain is locked
    /// (`errSecInteractionNotAllowed`).
    KeychainLocked,
    /// macOS Security.framework Keychain call returned an error `OSStatus`.
    Keychain(i32),
    /// User cancelled `LocalAuthentication` confirmation.
    UserPresenceCancelled,
    /// `LocalAuthentication` is unavailable in the current session.
    UserPresenceUnavailable,
    /// `LocalAuthentication` returned an OS error.
    UserPresenceFailed(String),
    /// Runtime path is not a private `0700`/`0600` user-owned location.
    UnsafePath,
    /// Underlying OS I/O error.
    Io(io::Error),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken => f.write_str("bearer token is empty or malformed"),
            Self::PlaintextForbiddenOnSignedBuild => {
                f.write_str("signed macOS builds forbid plaintext bearer-token files")
            }
            Self::KeychainUnavailable => {
                f.write_str("macOS Data Protection Keychain is unavailable on this platform")
            }
            Self::KeychainLocked => f.write_str("macOS Data Protection Keychain is locked"),
            Self::Keychain(status) => write!(f, "macOS Keychain operation failed ({status})"),
            Self::UserPresenceCancelled => f.write_str("user presence confirmation cancelled"),
            Self::UserPresenceUnavailable => {
                f.write_str("interactive user presence confirmation is unavailable")
            }
            Self::UserPresenceFailed(detail) => {
                write!(f, "user presence confirmation failed: {detail}")
            }
            Self::UnsafePath => f.write_str("token path is not private to the current user"),
            Self::Io(error) => write!(f, "token storage I/O failed: {error}"),
        }
    }
}

impl Error for TokenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::InvalidToken
            | Self::PlaintextForbiddenOnSignedBuild
            | Self::KeychainUnavailable
            | Self::KeychainLocked
            | Self::Keychain(_)
            | Self::UserPresenceCancelled
            | Self::UserPresenceUnavailable
            | Self::UserPresenceFailed(_)
            | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for TokenError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PathError> for TokenError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::Io(io_error) => Self::Io(io_error),
            PathError::UnsafePath | _ => Self::UnsafePath,
        }
    }
}

/// Process-hardened, zeroized in-memory bearer token store backed by
/// [`unixd_secrets::SecretStore`].
pub struct TokenStore {
    secrets: SecretStore<String>,
    backend: TokenBackend,
    require_user_presence: bool,
}

impl fmt::Debug for TokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenStore")
            .field("backend", &self.backend)
            .field("require_user_presence", &self.require_user_presence)
            .field("secrets", &self.secrets)
            .finish()
    }
}

impl TokenStore {
    /// Loads an existing 256-bit bearer token from `storage` or generates and
    /// persists a fresh one, storing it in memory inside
    /// [`unixd_secrets::SecretStore`].
    ///
    /// Fails closed if storage cannot be read or written.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError`] if Keychain access, file permissions, random
    /// generation, or process hardening fails.
    pub fn provision_or_load(storage: &TokenStorage) -> Result<Self, TokenError> {
        let signed_macos = is_signed_macos_build();
        let (token_str, backend) = match storage {
            TokenStorage::Auto {
                runtime_dir,
                keychain_service,
                keychain_account,
            } => {
                if signed_macos {
                    let loaded = load_or_create_keychain(keychain_service, keychain_account)?;
                    (loaded, TokenBackend::MacosDataProtectionKeychain)
                } else {
                    let path = runtime_dir.join(DEFAULT_TOKEN_FILENAME);
                    let loaded = load_or_create_private_file(&path)?;
                    (loaded, TokenBackend::PrivateRuntimeFile)
                }
            }
            TokenStorage::Keychain { service, account } => {
                let loaded = load_or_create_keychain(service, account)?;
                (loaded, TokenBackend::MacosDataProtectionKeychain)
            }
            TokenStorage::PrivateFile(path) => {
                if signed_macos {
                    return Err(TokenError::PlaintextForbiddenOnSignedBuild);
                }
                let loaded = load_or_create_private_file(path)?;
                (loaded, TokenBackend::PrivateRuntimeFile)
            }
        };
        let secrets = SecretStore::new(SecretLimits {
            idle: Duration::ZERO,
            max_age: Duration::ZERO,
            sweep_every: Duration::ZERO,
        })?;
        secrets.put(TOKEN_STORE_KEY, SecretBox::new(Box::new(token_str)));
        Ok(Self {
            secrets,
            backend,
            require_user_presence: signed_macos,
        })
    }

    /// Creates an ephemeral in-memory [`TokenStore`] with a fresh 256-bit
    /// random token (intended for local tests or ephemeral router runs).
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::Io`] if random generation or process hardening
    /// fails.
    pub fn ephemeral() -> Result<Self, TokenError> {
        let token = generate_random_hex(TOKEN_RANDOM_BYTES)?;
        let secrets = SecretStore::new(SecretLimits {
            idle: Duration::ZERO,
            max_age: Duration::ZERO,
            sweep_every: Duration::ZERO,
        })?;
        secrets.put(TOKEN_STORE_KEY, SecretBox::new(Box::new(token)));
        Ok(Self {
            secrets,
            backend: TokenBackend::PrivateRuntimeFile,
            require_user_presence: false,
        })
    }

    /// Returns which backing store provisioned this token.
    #[must_use]
    pub const fn backend(&self) -> TokenBackend {
        self.backend
    }

    /// Verifies `candidate` against the stored bearer token in constant time.
    #[must_use]
    pub fn verify(&self, candidate: &str) -> bool {
        self.secrets
            .get(TOKEN_STORE_KEY, |stored| {
                constant_time_str_eq(stored, candidate)
            })
            .unwrap_or(false)
    }

    /// Exports the bearer token for CLI output (for example `unixd-mcp token`).
    ///
    /// On Developer ID signed macOS builds, requires interactive
    /// `LocalAuthentication` confirmation (`reason`, bounded by `timeout`)
    /// before reading the secret.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError`] if user presence confirmation is cancelled,
    /// unavailable, or fails, or if the token is missing.
    pub fn export_with_presence(
        &self,
        reason: &str,
        timeout: Duration,
    ) -> Result<BearerToken, TokenError> {
        #[cfg(target_os = "macos")]
        if self.require_user_presence {
            macos::confirm_user_presence(reason, timeout)?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (reason, timeout, self.require_user_presence);
        }
        self.export_for_authorized_peer()
    }

    /// Exports the bearer token after the caller has already verified an
    /// authorized peer (for example via [`TokenExportServer`]).
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::InvalidToken`] if no token is present.
    pub fn export_for_authorized_peer(&self) -> Result<BearerToken, TokenError> {
        let copy = self
            .secrets
            .get(TOKEN_STORE_KEY, ToOwned::to_owned)
            .ok_or(TokenError::InvalidToken)?;
        BearerToken::try_new(copy)
    }
}

/// Deletes any persisted bearer token from the macOS Data Protection Keychain.
///
/// # Errors
///
/// Returns [`TokenError::KeychainUnavailable`] on non-macOS platforms or a
/// Keychain error status on failure.
pub fn delete_keychain_token(service: &str, account: &str) -> Result<(), TokenError> {
    #[cfg(target_os = "macos")]
    {
        macos::delete_keychain_token(service, account)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(TokenError::KeychainUnavailable)
    }
}

/// Returns `true` when the running binary is a Developer ID signed macOS
/// executable with the hardened runtime enabled.
#[must_use]
pub fn is_signed_macos_build() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_developer_id_signed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Constant-time comparison for bearer tokens: always scans `expected` in full
/// and combines length equality without early exits on byte mismatch.
#[must_use]
pub fn constant_time_str_eq(expected: &str, candidate: &str) -> bool {
    let a = expected.as_bytes();
    let b = candidate.as_bytes();
    let max_len = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for index in 0..max_len {
        let lhs = a.get(index).copied().unwrap_or(0);
        let rhs = b.get(index).copied().unwrap_or(0);
        diff |= black_box(lhs ^ rhs);
    }
    black_box(diff) == 0 && !a.is_empty()
}

fn load_or_create_keychain(service: &str, account: &str) -> Result<String, TokenError> {
    #[cfg(target_os = "macos")]
    {
        if let Some(existing) = macos::read_keychain_token(service, account)? {
            let trimmed = existing.trim().to_owned();
            if file::is_valid_token_text(&trimmed) {
                return Ok(trimmed);
            }
        }
        let fresh = generate_random_hex(TOKEN_RANDOM_BYTES)?;
        macos::save_keychain_token(service, account, &fresh)?;
        Ok(fresh)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(TokenError::KeychainUnavailable)
    }
}
