//! Read-only credential store backed by a `systemd` `$CREDENTIALS_DIRECTORY`
//! folder with `O_NOFOLLOW` symlink rejection and bounded reads.

use std::{
    env,
    fs::File,
    io::{Error as IoError, Read as _},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
};
use secrecy::{SecretBox, zeroize::Zeroize as _};

use super::{DEFAULT_MAX_SECRET_BYTES, Keystore, KeystoreError, validate_service_account};

/// Read-only credential reader over a `systemd` `LoadCredential` /
/// `LoadCredentialEncrypted` directory (`$CREDENTIALS_DIRECTORY`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialsDir {
    dir: PathBuf,
    max_bytes: usize,
}

impl CredentialsDir {
    /// Creates a [`CredentialsDir`] rooted at `dir` with the default
    /// [`DEFAULT_MAX_SECRET_BYTES`] read cap.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: DEFAULT_MAX_SECRET_BYTES,
        }
    }

    /// Reads `CREDENTIALS_DIRECTORY` from the process environment, returning
    /// `None` when unset or empty.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let dir = env::var_os("CREDENTIALS_DIRECTORY")?;
        (!dir.is_empty()).then(|| Self::new(PathBuf::from(dir)))
    }

    /// Overrides the maximum bytes read per credential file (`0` disables the
    /// cap).
    #[must_use]
    pub const fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Returns the credential directory path.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the configured read cap in bytes (`0` means unlimited).
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

impl Keystore for CredentialsDir {
    fn label(&self) -> &'static str {
        "credentials-directory"
    }

    fn get(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<SecretBox<String>>, KeystoreError> {
        validate_service_account(service, account)?;
        validate_credential_filename(account)?;
        let path = self.dir.join(account);
        let fd = match open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(KeystoreError::InvalidInput(
                    "credential entry must not be a symlink",
                ));
            }
            Err(err) => return Err(KeystoreError::Io(IoError::from(err))),
        };
        let mut file = File::from(fd);
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(KeystoreError::InvalidInput(
                "credential entry must be a regular file",
            ));
        }
        let mut buf = Vec::new();
        if self.max_bytes > 0 {
            let cap = u64::try_from(self.max_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            file.take(cap).read_to_end(&mut buf)?;
            if buf.len() > self.max_bytes {
                buf.zeroize();
                return Err(KeystoreError::TooLarge {
                    limit: self.max_bytes,
                });
            }
        } else {
            #[expect(
                clippy::verbose_file_reads,
                reason = "reads from already-opened O_NOFOLLOW handle to avoid TOCTOU path reopen"
            )]
            file.read_to_end(&mut buf)?;
        }
        let mut text = match String::from_utf8(buf) {
            Ok(text) => text,
            Err(err) => {
                #[expect(
                    clippy::collection_is_never_read,
                    reason = "buffer is zeroized in place before drop to scrub invalid UTF-8 secret bytes"
                )]
                let mut raw = err.into_bytes();
                raw.zeroize();
                return Err(KeystoreError::InvalidUtf8);
            }
        };
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        Ok(Some(SecretBox::new(Box::new(text))))
    }

    fn set(&self, service: &str, account: &str, _secret: &str) -> Result<(), KeystoreError> {
        validate_service_account(service, account)?;
        Err(KeystoreError::Unavailable(
            "credentials directory is read-only",
        ))
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool, KeystoreError> {
        validate_service_account(service, account)?;
        Err(KeystoreError::Unavailable(
            "credentials directory is read-only",
        ))
    }
}

fn validate_credential_filename(name: &str) -> Result<(), KeystoreError> {
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(KeystoreError::InvalidInput(
            "credential name must be a single filename without path separators",
        ));
    }
    Ok(())
}
