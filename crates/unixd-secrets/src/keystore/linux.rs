//! Linux persistent credential backends: `systemd` [`CredentialsDir`] and
//! kernel [`KeyutilsKeystore`].

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::ffi::{CString, c_char, c_int, c_long, c_void};
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::{io, ptr};

use secrecy::SecretBox;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use secrecy::zeroize::Zeroize as _;

pub use super::credentials_dir::CredentialsDir;
use super::{DEFAULT_MAX_SECRET_BYTES, Keystore, KeystoreError, validate_service_account};

#[cfg(target_arch = "x86_64")]
const SYS_ADD_KEY: c_long = 248;
#[cfg(target_arch = "x86_64")]
const SYS_KEYCTL: c_long = 250;

#[cfg(target_arch = "aarch64")]
const SYS_ADD_KEY: c_long = 217;
#[cfg(target_arch = "aarch64")]
const SYS_KEYCTL: c_long = 219;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const KEY_SPEC_SESSION_KEYRING: i32 = -3;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const KEY_SPEC_USER_KEYRING: i32 = -4;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const KEYCTL_UNLINK: c_int = 9;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const KEYCTL_SEARCH: c_int = 10;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const KEYCTL_READ: c_int = 11;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const ZERO_ARG: c_long = 0;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_READ_RETRIES: usize = 4;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const EPERM: i32 = 1;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const ENOENT: i32 = 2;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const EACCES: i32 = 13;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const ENOSYS: i32 = 38;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const ENOKEY: i32 = 126;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const EKEYEXPIRED: i32 = 127;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const EKEYREVOKED: i32 = 128;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "declares C syscall(2) entry point for Linux keyutils syscalls"
)]
unsafe extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
}

/// Target Linux kernel keyring for [`KeyutilsKeystore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyringTarget {
    /// Per-UID kernel user keyring (`KEY_SPEC_USER_KEYRING`).
    #[default]
    User,
    /// Per-session kernel keyring (`KEY_SPEC_SESSION_KEYRING`).
    Session,
}

impl KeyringTarget {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    const fn raw_id(self) -> i32 {
        match self {
            Self::User => KEY_SPEC_USER_KEYRING,
            Self::Session => KEY_SPEC_SESSION_KEYRING,
        }
    }
}

/// Pure-Rust Linux kernel keyring backend using direct `add_key` and `keyctl`
/// (`KEYCTL_SEARCH`, `KEYCTL_READ`, `KEYCTL_UNLINK`) syscalls with zero
/// external crates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyutilsKeystore {
    target: KeyringTarget,
    max_bytes: usize,
}

impl Default for KeyutilsKeystore {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyutilsKeystore {
    /// Creates a [`KeyutilsKeystore`] targeting [`KeyringTarget::User`] with
    /// [`DEFAULT_MAX_SECRET_BYTES`] read cap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            target: KeyringTarget::User,
            max_bytes: DEFAULT_MAX_SECRET_BYTES,
        }
    }

    /// Selects the target kernel keyring ([`KeyringTarget::User`] or
    /// [`KeyringTarget::Session`]).
    #[must_use]
    pub const fn with_target(mut self, target: KeyringTarget) -> Self {
        self.target = target;
        self
    }

    /// Overrides the maximum bytes read per key (`0` disables the cap).
    #[must_use]
    pub const fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Returns the configured [`KeyringTarget`].
    #[must_use]
    pub const fn target(&self) -> KeyringTarget {
        self.target
    }

    /// Returns the configured read cap in bytes (`0` means unlimited).
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

impl Keystore for KeyutilsKeystore {
    fn label(&self) -> &'static str {
        "linux-keyutils"
    }

    fn get(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<SecretBox<String>>, KeystoreError> {
        validate_service_account(service, account)?;
        get_key(service, account, self.target, self.max_bytes)
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), KeystoreError> {
        validate_service_account(service, account)?;
        set_key(service, account, secret, self.target)
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool, KeystoreError> {
        validate_service_account(service, account)?;
        delete_key(service, account, self.target)
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn key_description(service: &str, account: &str) -> Result<CString, KeystoreError> {
    let Ok(desc) = CString::new(format!("{service}:{account}")) else {
        return Err(KeystoreError::InvalidInput(
            "key description contains NUL byte",
        ));
    };
    Ok(desc)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn map_keyutils_errno(err: io::Error) -> KeystoreError {
    match err.raw_os_error() {
        Some(ENOSYS | EACCES | EPERM) => {
            KeystoreError::Unavailable("Linux kernel keyring syscall denied or unsupported")
        }
        Some(code) => KeystoreError::Os(code),
        None => KeystoreError::Io(err),
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn is_missing_key(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(ENOKEY | EKEYEXPIRED | EKEYREVOKED))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "invokes Linux keyctl(KEYCTL_READ) on the target keyring to verify direct membership"
)]
fn is_direct_child(target: KeyringTarget, serial: i32) -> Result<bool, KeystoreError> {
    let keyring_id = c_long::from(target.raw_id());
    // SAFETY: querying keyring byte length with NULL buffer and length 0 is
    // documented by `keyctl_read(3)`.
    let len_rc = unsafe {
        syscall(
            SYS_KEYCTL,
            c_long::from(KEYCTL_READ),
            keyring_id,
            ptr::null_mut::<c_char>(),
            0_usize,
            ZERO_ARG,
        )
    };
    if len_rc < 0 {
        let err = io::Error::last_os_error();
        if is_missing_key(&err) {
            return Ok(false);
        }
        return Err(map_keyutils_errno(err));
    }
    let Ok(mut byte_len) = usize::try_from(len_rc) else {
        return Err(KeystoreError::Os(-1));
    };

    for _ in 0..MAX_READ_RETRIES {
        if byte_len == 0 {
            return Ok(false);
        }
        let mut buf = vec![0_u8; byte_len];
        // SAFETY: `buf` has `byte_len` writable bytes for `KEYCTL_READ`.
        let read_rc = unsafe {
            syscall(
                SYS_KEYCTL,
                c_long::from(KEYCTL_READ),
                keyring_id,
                buf.as_mut_ptr(),
                byte_len,
                ZERO_ARG,
            )
        };
        if read_rc < 0 {
            let err = io::Error::last_os_error();
            if is_missing_key(&err) {
                return Ok(false);
            }
            return Err(map_keyutils_errno(err));
        }
        let Ok(actual) = usize::try_from(read_rc) else {
            return Err(KeystoreError::Os(-1));
        };
        if actual > byte_len {
            byte_len = actual;
            continue;
        }
        buf.truncate(actual);
        return Ok(buf.chunks_exact(size_of::<i32>()).any(|chunk| {
            <[u8; 4]>::try_from(chunk).is_ok_and(|bytes| i32::from_ne_bytes(bytes) == serial)
        }));
    }

    Err(KeystoreError::Io(io::Error::new(
        io::ErrorKind::Interrupted,
        "kernel keyring grew concurrently across membership read retries",
    )))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "invokes Linux keyctl(KEYCTL_SEARCH) syscall scoped to one target keyring with no linking"
)]
fn lookup_serial(desc: &CString, target: KeyringTarget) -> Result<Option<i32>, KeystoreError> {
    let key_type = c"user";
    let keyring_id = c_long::from(target.raw_id());
    // SAFETY: `key_type` and `desc` are valid NUL-terminated C strings; a
    // destination keyring of `0` searches only `keyring_id` without linking.
    let rc = unsafe {
        syscall(
            SYS_KEYCTL,
            c_long::from(KEYCTL_SEARCH),
            keyring_id,
            key_type.as_ptr(),
            desc.as_ptr(),
            ZERO_ARG,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if is_missing_key(&err) {
            return Ok(None);
        }
        return Err(map_keyutils_errno(err));
    }
    let Ok(serial) = i32::try_from(rc) else {
        return Err(KeystoreError::Os(-1));
    };
    if !is_direct_child(target, serial)? {
        return Ok(None);
    }
    Ok(Some(serial))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "invokes Linux keyctl(KEYCTL_READ) syscall to size and read a kernel user key payload"
)]
fn get_key(
    service: &str,
    account: &str,
    target: KeyringTarget,
    max_bytes: usize,
) -> Result<Option<SecretBox<String>>, KeystoreError> {
    let desc = key_description(service, account)?;
    let Some(serial) = lookup_serial(&desc, target)? else {
        return Ok(None);
    };
    let serial_arg = c_long::from(serial);
    // SAFETY: querying key payload length with NULL buffer and length 0 is
    // documented by `keyctl_read(3)`.
    let len_rc = unsafe {
        syscall(
            SYS_KEYCTL,
            c_long::from(KEYCTL_READ),
            serial_arg,
            ptr::null_mut::<c_char>(),
            0_usize,
            ZERO_ARG,
        )
    };
    if len_rc < 0 {
        let err = io::Error::last_os_error();
        if is_missing_key(&err) {
            return Ok(None);
        }
        return Err(map_keyutils_errno(err));
    }
    let Ok(mut payload_len) = usize::try_from(len_rc) else {
        return Err(KeystoreError::Os(-1));
    };

    for _ in 0..MAX_READ_RETRIES {
        if max_bytes > 0 && payload_len > max_bytes {
            return Err(KeystoreError::TooLarge { limit: max_bytes });
        }
        if payload_len == 0 {
            return Ok(Some(SecretBox::new(Box::new(String::new()))));
        }
        let mut buf = vec![0_u8; payload_len];
        // SAFETY: `buf` has `payload_len` writable bytes for `KEYCTL_READ`.
        let read_rc = unsafe {
            syscall(
                SYS_KEYCTL,
                c_long::from(KEYCTL_READ),
                serial_arg,
                buf.as_mut_ptr(),
                payload_len,
                ZERO_ARG,
            )
        };
        if read_rc < 0 {
            buf.zeroize();
            let err = io::Error::last_os_error();
            if is_missing_key(&err) {
                return Ok(None);
            }
            return Err(map_keyutils_errno(err));
        }
        let Ok(actual) = usize::try_from(read_rc) else {
            buf.zeroize();
            return Err(KeystoreError::Os(-1));
        };
        if actual > payload_len {
            buf.zeroize();
            payload_len = actual;
            continue;
        }
        buf.truncate(actual);
        return match String::from_utf8(buf) {
            Ok(text) => Ok(Some(SecretBox::new(Box::new(text)))),
            Err(err) => {
                let mut raw = err.into_bytes();
                raw.zeroize();
                Err(KeystoreError::InvalidUtf8)
            }
        };
    }

    Err(KeystoreError::Io(io::Error::new(
        io::ErrorKind::Interrupted,
        "kernel key payload grew concurrently across read retries",
    )))
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "invokes Linux add_key(2) syscall to store a user key payload in the target keyring"
)]
fn set_key(
    service: &str,
    account: &str,
    secret: &str,
    target: KeyringTarget,
) -> Result<(), KeystoreError> {
    let desc = key_description(service, account)?;
    let key_type = c"user";
    let payload = secret.as_bytes();
    let keyring_id = c_long::from(target.raw_id());
    let payload_ptr = if payload.is_empty() {
        ptr::null::<c_void>()
    } else {
        payload.as_ptr().cast::<c_void>()
    };
    // SAFETY: `key_type` and `desc` are valid NUL-terminated C strings and
    // `payload_ptr` points to `payload.len()` readable bytes (or NULL if 0).
    let rc = unsafe {
        syscall(
            SYS_ADD_KEY,
            key_type.as_ptr(),
            desc.as_ptr(),
            payload_ptr,
            payload.len(),
            keyring_id,
        )
    };
    if rc < 0 {
        return Err(map_keyutils_errno(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(
    unsafe_code,
    reason = "invokes Linux keyctl(KEYCTL_UNLINK) syscall to unlink a user key from the target keyring"
)]
fn delete_key(service: &str, account: &str, target: KeyringTarget) -> Result<bool, KeystoreError> {
    let desc = key_description(service, account)?;
    let Some(serial) = lookup_serial(&desc, target)? else {
        return Ok(false);
    };
    // SAFETY: `serial` and `target.raw_id()` are integer key identifiers.
    let rc = unsafe {
        syscall(
            SYS_KEYCTL,
            c_long::from(KEYCTL_UNLINK),
            c_long::from(serial),
            c_long::from(target.raw_id()),
            ZERO_ARG,
            ZERO_ARG,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if is_missing_key(&err) || err.raw_os_error() == Some(ENOENT) {
            return Ok(false);
        }
        return Err(map_keyutils_errno(err));
    }
    Ok(true)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn get_key(
    _service: &str,
    _account: &str,
    _target: KeyringTarget,
    _max_bytes: usize,
) -> Result<Option<SecretBox<String>>, KeystoreError> {
    Err(KeystoreError::Unavailable(
        "Linux kernel keyutils syscalls are only wired for x86_64 and aarch64",
    ))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn set_key(
    _service: &str,
    _account: &str,
    _secret: &str,
    _target: KeyringTarget,
) -> Result<(), KeystoreError> {
    Err(KeystoreError::Unavailable(
        "Linux kernel keyutils syscalls are only wired for x86_64 and aarch64",
    ))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn delete_key(
    _service: &str,
    _account: &str,
    _target: KeyringTarget,
) -> Result<bool, KeystoreError> {
    Err(KeystoreError::Unavailable(
        "Linux kernel keyutils syscalls are only wired for x86_64 and aarch64",
    ))
}
