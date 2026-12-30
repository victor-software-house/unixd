//! Thin safe wrapper around the Objective-C `SMAppService` shim for macOS
//! bundled `LaunchAgents` and Login Items approval status checks.

use std::{
    ffi::{CString, c_char},
    io::{Error as IoError, ErrorKind},
    path::Path,
};

use crate::InstallError;

/// macOS `SMAppService` registration and Login Items approval status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceStatus {
    /// Service is not registered with `SMAppService`.
    NotRegistered,
    /// Service is registered and enabled by the user.
    Enabled,
    /// Service is registered or present as a legacy plist, but disabled in
    /// System Settings → Login Items and requires operator approval.
    RequiresApproval,
    /// Plist or bundled agent could not be found by `SMAppService`.
    NotFound,
    /// `SMAppService` is unavailable on this OS version or returned an
    /// unrecognized status.
    Unavailable,
}

#[expect(
    unsafe_code,
    reason = "declares Objective-C SMAppService shim C entry points"
)]
unsafe extern "C" {
    fn unixd_sm_register_agent(
        plist_name: *const c_char,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn unixd_sm_unregister_agent(
        plist_name: *const c_char,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn unixd_sm_agent_status(plist_name: *const c_char) -> i32;
    fn unixd_sm_legacy_plist_status(plist_path: *const c_char) -> i32;
}

const fn decode_status(code: i32) -> ServiceStatus {
    match code {
        0 => ServiceStatus::NotRegistered,
        1 => ServiceStatus::Enabled,
        2 => ServiceStatus::RequiresApproval,
        3 => ServiceStatus::NotFound,
        _ => ServiceStatus::Unavailable,
    }
}

fn c_error_message(buf: &[c_char]) -> String {
    let nul_pos = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
    let bytes: Vec<u8> = buf
        .get(..nul_pos)
        .unwrap_or_default()
        .iter()
        .map(|&ch| u8::from_ne_bytes(ch.to_ne_bytes()))
        .collect();
    let text = String::from_utf8_lossy(&bytes).trim().to_owned();
    if text.is_empty() { "SMAppService call failed".to_owned() } else { text }
}

/// Registers a bundled agent plist
/// (`Contents/Library/LaunchAgents/<plist_name>`) inside a Developer ID signed
/// `.app` bundle via `SMAppService.agent(plistName:)`.
///
/// # Errors
///
/// [`InstallError::InvalidUnitValue`] if `plist_name` contains a NUL byte, or
/// [`InstallError::Io`] if `SMAppService` rejects the registration.
#[expect(
    unsafe_code,
    reason = "calls the compiled Objective-C SMAppService shim with validated C strings and bounded error buffers"
)]
pub fn register_bundled_agent(plist_name: &str) -> Result<ServiceStatus, InstallError> {
    let Ok(c_name) = CString::new(plist_name) else {
        return Err(InstallError::InvalidUnitValue("PlistName".to_owned()));
    };
    let mut err_buf: [c_char; 512] = [0; 512];
    // SAFETY: `c_name` is a valid NUL-terminated C string and `err_buf` has
    // `err_buf.len()` writable bytes.
    let code =
        unsafe { unixd_sm_register_agent(c_name.as_ptr(), err_buf.as_mut_ptr(), err_buf.len()) };
    if code == -2 {
        return Err(InstallError::Io(IoError::other(c_error_message(&err_buf))));
    }
    Ok(decode_status(code))
}

/// Unregisters a bundled agent plist previously registered with
/// [`register_bundled_agent`].
///
/// # Errors
///
/// [`InstallError::InvalidUnitValue`] if `plist_name` contains a NUL byte, or
/// [`InstallError::Io`] if `SMAppService` fails to unregister the agent.
#[expect(
    unsafe_code,
    reason = "calls the compiled Objective-C SMAppService shim with validated C strings and bounded error buffers"
)]
pub fn unregister_bundled_agent(plist_name: &str) -> Result<(), InstallError> {
    let Ok(c_name) = CString::new(plist_name) else {
        return Err(InstallError::InvalidUnitValue("PlistName".to_owned()));
    };
    let mut err_buf: [c_char; 512] = [0; 512];
    // SAFETY: `c_name` is a valid NUL-terminated C string and `err_buf` has
    // `err_buf.len()` writable bytes.
    let code =
        unsafe { unixd_sm_unregister_agent(c_name.as_ptr(), err_buf.as_mut_ptr(), err_buf.len()) };
    if code == 0 {
        Ok(())
    } else if code == -1 {
        Err(InstallError::Io(IoError::new(
            ErrorKind::Unsupported,
            "SMAppService is unavailable on this macOS version",
        )))
    } else {
        Err(InstallError::Io(IoError::other(c_error_message(&err_buf))))
    }
}

/// Queries the current [`ServiceStatus`] of a bundled agent plist via
/// `SMAppService.agent(plistName:).status`.
#[must_use]
#[expect(
    unsafe_code,
    reason = "calls the compiled Objective-C SMAppService shim with a validated C string"
)]
pub fn bundled_agent_status(plist_name: &str) -> ServiceStatus {
    let Ok(c_name) = CString::new(plist_name) else {
        return ServiceStatus::NotFound;
    };
    // SAFETY: `c_name` is a valid NUL-terminated C string.
    let code = unsafe { unixd_sm_agent_status(c_name.as_ptr()) };
    decode_status(code)
}

/// Queries the macOS Login Items approval status for a per-user legacy plist
/// file via `SMAppService.statusForLegacyURL:`.
#[must_use]
#[expect(
    unsafe_code,
    reason = "calls the compiled Objective-C SMAppService shim with a validated UTF-8 path C string"
)]
pub fn legacy_plist_status(plist_path: &Path) -> ServiceStatus {
    let Some(path_str) = plist_path.to_str() else {
        return ServiceStatus::NotFound;
    };
    let Ok(c_path) = CString::new(path_str) else {
        return ServiceStatus::NotFound;
    };
    // SAFETY: `c_path` is a valid NUL-terminated C string.
    let code = unsafe { unixd_sm_legacy_plist_status(c_path.as_ptr()) };
    decode_status(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_status_maps_all_known_variants() {
        assert_eq!(decode_status(0), ServiceStatus::NotRegistered, "code 0");
        assert_eq!(decode_status(1), ServiceStatus::Enabled, "code 1");
        assert_eq!(decode_status(2), ServiceStatus::RequiresApproval, "code 2");
        assert_eq!(decode_status(3), ServiceStatus::NotFound, "code 3");
        assert_eq!(decode_status(-1), ServiceStatus::Unavailable, "code -1");
    }

    #[test]
    fn c_error_message_reads_valid_utf8_and_defaults_on_empty() {
        let empty: [c_char; 8] = [0; 8];
        assert_eq!(
            c_error_message(&empty),
            "SMAppService call failed",
            "empty error buffer falls back to generic message"
        );
        let denied: Vec<c_char> = b"denied\0"
            .iter()
            .map(|&byte| c_char::from_ne_bytes(byte.to_ne_bytes()))
            .collect();
        assert_eq!(
            c_error_message(&denied),
            "denied",
            "NUL-terminated UTF-8 error text is decoded"
        );
    }
}
