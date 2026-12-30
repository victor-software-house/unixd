//! macOS Data Protection Keychain adapter delegating to
//! [`unixd_secrets::keystore::macos`] plus `LocalAuthentication` user-presence
//! confirmation.

use std::{
    ffi::{CStr, CString, c_char},
    time::Duration,
};

use unixd_secrets::{
    ExposeSecret as _,
    keystore::{
        Keystore as _, KeystoreError,
        macos::{
            KeychainOptions, KeychainSync, MacosKeychain, is_developer_id_signed as secrets_signed,
        },
    },
};

use super::TokenError;

const TOKEN_KEYCHAIN_LABEL: &str = "unixd-mcp: bearer token";

#[expect(
    unsafe_code,
    reason = "declares Objective-C LocalAuthentication shim C entry point"
)]
unsafe extern "C" {
    fn unixd_mcp_confirm_user_presence(
        reason: *const c_char,
        timeout_ms: u64,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
}

pub(super) fn is_developer_id_signed() -> bool {
    secrets_signed()
}

pub(super) fn read_keychain_token(
    service: &str,
    account: &str,
) -> Result<Option<String>, TokenError> {
    let store = keychain();
    let secret = store.get(service, account).map_err(map_keystore_error)?;
    Ok(secret.map(|box_val| box_val.expose_secret().clone()))
}

pub(super) fn save_keychain_token(
    service: &str,
    account: &str,
    token: &str,
) -> Result<(), TokenError> {
    keychain()
        .set(service, account, token)
        .map_err(map_keystore_error)
}

pub(super) fn delete_keychain_token(service: &str, account: &str) -> Result<(), TokenError> {
    let _ = keychain()
        .delete(service, account)
        .map_err(map_keystore_error)?;
    Ok(())
}

fn keychain() -> MacosKeychain {
    MacosKeychain::new(
        KeychainOptions::new(KeychainSync::Local)
            .with_label(TOKEN_KEYCHAIN_LABEL)
            .without_developer_id_check(),
    )
}

fn map_keystore_error(err: KeystoreError) -> TokenError {
    match err {
        KeystoreError::Locked => TokenError::KeychainLocked,
        KeystoreError::NotDeveloperIdSigned | KeystoreError::Unavailable(_) => {
            TokenError::KeychainUnavailable
        }
        KeystoreError::Os(status) => TokenError::Keychain(status),
        KeystoreError::Io(io_err) => TokenError::Io(io_err),
        KeystoreError::InvalidUtf8
        | KeystoreError::InvalidInput(_)
        | KeystoreError::TooLarge { limit: _ }
        | _ => TokenError::InvalidToken,
    }
}

/// Requests interactive macOS user presence (Touch ID, Apple Watch, or login
/// password) via `LocalAuthentication` before exporting the bearer token.
#[expect(
    unsafe_code,
    reason = "calls macOS LocalAuthentication Objective-C shim compiled via cc"
)]
pub(super) fn confirm_user_presence(reason: &str, timeout: Duration) -> Result<(), TokenError> {
    let Ok(c_reason) = CString::new(reason) else {
        return Err(TokenError::UserPresenceFailed(
            "confirmation reason contains NUL byte".to_owned(),
        ));
    };
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    let mut err_buf: [c_char; 512] = [0; 512];
    // SAFETY: `c_reason` is a valid NUL-terminated string and `err_buf` has
    // `err_buf.len()` writable bytes.
    let rc = unsafe {
        unixd_mcp_confirm_user_presence(
            c_reason.as_ptr(),
            timeout_ms,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    match rc {
        0 => Ok(()),
        1 => Err(TokenError::UserPresenceCancelled),
        2 => Err(TokenError::UserPresenceUnavailable),
        _ => {
            // SAFETY: `unixd_mcp_confirm_user_presence` NUL-terminates
            // `err_buf` via `snprintf` when writing an error message.
            let detail = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            Err(TokenError::UserPresenceFailed(detail))
        }
    }
}
