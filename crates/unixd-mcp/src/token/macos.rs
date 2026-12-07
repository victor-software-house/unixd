//! macOS Data Protection Keychain storage (`Security.framework`), self
//! Developer ID signature detection, and `LocalAuthentication` user-presence
//! confirmation.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::time::Duration;

use super::TokenError;
use super::macos_cf::{
    CFBooleanRef, CFDictionaryRef, CFStringRef, CFTypeRef, CfOwned, build_dict, cf_data,
    cf_data_bytes, cf_string, dict_u32, kCFBooleanTrue,
};

const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
const K_SEC_CODE_SIGNATURE_ADHOC: u32 = 0x0002;
const K_SEC_CODE_SIGNATURE_RUNTIME: u32 = 0x10000;

const ERR_SEC_SUCCESS: OSStatus = 0;
const ERR_SEC_DUPLICATE_ITEM: OSStatus = -25299;
const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
const ERR_SEC_INTERACTION_NOT_ALLOWED: OSStatus = -25308;

const DEVELOPER_ID_REQUIREMENT: &str = "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13]";

type OSStatus = i32;
type SecCodeRef = *const c_void;
type SecStaticCodeRef = *const c_void;
type SecRequirementRef = *const c_void;

unsafe extern "C" {
    fn unixd_mcp_confirm_user_presence(
        reason: *const c_char,
        timeout_ms: u64,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> i32;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecClass: CFStringRef;
    static kSecClassGenericPassword: CFStringRef;
    static kSecAttrService: CFStringRef;
    static kSecAttrAccount: CFStringRef;
    static kSecAttrLabel: CFStringRef;
    static kSecAttrAccessible: CFStringRef;
    static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFStringRef;
    static kSecUseDataProtectionKeychain: CFStringRef;
    static kSecReturnData: CFStringRef;
    static kSecValueData: CFStringRef;
    static kSecCodeInfoFlags: CFStringRef;

    fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
    fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> OSStatus;
    fn SecItemUpdate(query: CFDictionaryRef, attributes_to_update: CFDictionaryRef) -> OSStatus;
    fn SecItemDelete(query: CFDictionaryRef) -> OSStatus;

    fn SecCodeCopySelf(flags: u32, self_code: *mut SecCodeRef) -> OSStatus;
    fn SecCodeCopyStaticCode(
        code: SecCodeRef,
        flags: u32,
        static_code: *mut SecStaticCodeRef,
    ) -> OSStatus;
    fn SecRequirementCreateWithString(
        text: CFStringRef,
        flags: u32,
        requirement: *mut SecRequirementRef,
    ) -> OSStatus;
    fn SecCodeCheckValidity(
        code: SecCodeRef,
        flags: u32,
        requirement: SecRequirementRef,
    ) -> OSStatus;
    fn SecCodeCopySigningInformation(
        code: SecStaticCodeRef,
        flags: u32,
        information: *mut CFDictionaryRef,
    ) -> OSStatus;
}

struct KeychainSymbols {
    class: CFStringRef,
    generic_password: CFStringRef,
    service: CFStringRef,
    account: CFStringRef,
    label: CFStringRef,
    accessible: CFStringRef,
    after_first_unlock: CFStringRef,
    data_protection: CFStringRef,
    return_data: CFStringRef,
    value_data: CFStringRef,
    bool_true: CFBooleanRef,
}

#[expect(
    unsafe_code,
    reason = "reads immutable Security and CoreFoundation framework global constants"
)]
fn keychain_symbols() -> KeychainSymbols {
    // SAFETY: immutable Security framework constant.
    let class = unsafe { kSecClass };
    // SAFETY: immutable Security framework constant.
    let generic_password = unsafe { kSecClassGenericPassword };
    // SAFETY: immutable Security framework constant.
    let service = unsafe { kSecAttrService };
    // SAFETY: immutable Security framework constant.
    let account = unsafe { kSecAttrAccount };
    // SAFETY: immutable Security framework constant.
    let label = unsafe { kSecAttrLabel };
    // SAFETY: immutable Security framework constant.
    let accessible = unsafe { kSecAttrAccessible };
    // SAFETY: immutable Security framework constant.
    let after_first_unlock = unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly };
    // SAFETY: immutable Security framework constant.
    let data_protection = unsafe { kSecUseDataProtectionKeychain };
    // SAFETY: immutable Security framework constant.
    let return_data = unsafe { kSecReturnData };
    // SAFETY: immutable Security framework constant.
    let value_data = unsafe { kSecValueData };
    // SAFETY: immutable CoreFoundation constant.
    let bool_true = unsafe { kCFBooleanTrue };
    KeychainSymbols {
        class,
        generic_password,
        service,
        account,
        label,
        accessible,
        after_first_unlock,
        data_protection,
        return_data,
        value_data,
        bool_true,
    }
}

/// Returns `true` when the running process carries a valid Apple-anchored
/// Developer ID code signature with the hardened runtime enabled and without
/// the ad-hoc flag.
#[expect(
    unsafe_code,
    reason = "checks running process Developer ID code signature via Security.framework"
)]
pub(super) fn is_developer_id_signed() -> bool {
    let mut self_code: SecCodeRef = ptr::null();
    // SAFETY: `self_code` is a valid writable out-pointer.
    let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &raw mut self_code) };
    if status != ERR_SEC_SUCCESS {
        return false;
    }
    let Some(code) = CfOwned::from_non_null(self_code) else {
        return false;
    };
    let Some(req_text) = cf_string(DEVELOPER_ID_REQUIREMENT) else {
        return false;
    };
    let mut requirement: SecRequirementRef = ptr::null();
    // SAFETY: `req_text` is a valid CFStringRef and `requirement` is a valid
    // out-pointer.
    let req_rc = unsafe {
        SecRequirementCreateWithString(
            req_text.as_ptr(),
            K_SEC_CS_DEFAULT_FLAGS,
            &raw mut requirement,
        )
    };
    let Some(req) = (req_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(requirement))
        .flatten()
    else {
        return false;
    };
    // SAFETY: `code` and `req` are valid owned Security.framework references.
    if unsafe { SecCodeCheckValidity(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, req.as_ptr()) }
        != ERR_SEC_SUCCESS
    {
        return false;
    }
    let mut static_raw: SecStaticCodeRef = ptr::null();
    // SAFETY: `code` is valid and `static_raw` is a writable out-pointer.
    let sc_rc = unsafe {
        SecCodeCopyStaticCode(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &raw mut static_raw)
    };
    let Some(static_code) = (sc_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(static_raw))
        .flatten()
    else {
        return false;
    };
    let mut info_raw: CFDictionaryRef = ptr::null();
    // SAFETY: `static_code` is valid and `info_raw` is a writable out-pointer.
    let info_rc = unsafe {
        SecCodeCopySigningInformation(
            static_code.as_ptr(),
            K_SEC_CS_SIGNING_INFORMATION,
            &raw mut info_raw,
        )
    };
    let Some(info) = (info_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(info_raw))
        .flatten()
    else {
        return false;
    };
    // SAFETY: `kSecCodeInfoFlags` is a constant framework global.
    let flags_key = unsafe { kSecCodeInfoFlags };
    let Some(flags) = dict_u32(&info, flags_key) else {
        return false;
    };
    (flags & K_SEC_CODE_SIGNATURE_ADHOC) == 0 && (flags & K_SEC_CODE_SIGNATURE_RUNTIME) != 0
}

/// Reads the bearer token from the macOS Data Protection Keychain.
#[expect(
    unsafe_code,
    reason = "reads generic password from macOS Data Protection Keychain via SecItemCopyMatching"
)]
pub(super) fn read_keychain_token(
    service: &str,
    account: &str,
) -> Result<Option<String>, TokenError> {
    let cf_service =
        cf_string(service).ok_or(TokenError::Keychain(ERR_SEC_INTERACTION_NOT_ALLOWED))?;
    let cf_account =
        cf_string(account).ok_or(TokenError::Keychain(ERR_SEC_INTERACTION_NOT_ALLOWED))?;
    let sym = keychain_symbols();
    let query = build_dict(&[
        (sym.class, sym.generic_password),
        (sym.service, cf_service.as_ptr()),
        (sym.account, cf_account.as_ptr()),
        (sym.data_protection, sym.bool_true),
        (sym.return_data, sym.bool_true),
    ])
    .ok_or(TokenError::Keychain(-1))?;
    let mut result: CFTypeRef = ptr::null();
    // SAFETY: `query` is a valid CFDictionaryRef and `result` is a writable
    // out-pointer.
    let status = unsafe { SecItemCopyMatching(query.as_ptr(), &raw mut result) };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Ok(None);
    }
    check_keychain_status(status)?;
    let data = CfOwned::from_non_null(result).ok_or(TokenError::InvalidToken)?;
    let bytes = cf_data_bytes(&data).ok_or(TokenError::InvalidToken)?;
    let Ok(token) = String::from_utf8(bytes) else {
        return Err(TokenError::InvalidToken);
    };
    Ok(Some(token))
}

/// Stores or replaces `token` in the macOS Data Protection Keychain using
/// `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` (no hardcoded Team ID).
#[expect(
    unsafe_code,
    reason = "writes generic password to macOS Data Protection Keychain via SecItemUpdate and SecItemAdd"
)]
pub(super) fn save_keychain_token(
    service: &str,
    account: &str,
    token: &str,
) -> Result<(), TokenError> {
    let cf_service = cf_string(service).ok_or(TokenError::Keychain(-1))?;
    let cf_account = cf_string(account).ok_or(TokenError::Keychain(-1))?;
    let cf_label = cf_string("unixd-mcp: bearer token").ok_or(TokenError::Keychain(-1))?;
    let cf_data = cf_data(token.as_bytes()).ok_or(TokenError::Keychain(-1))?;
    let sym = keychain_symbols();

    let base_query = build_dict(&[
        (sym.class, sym.generic_password),
        (sym.service, cf_service.as_ptr()),
        (sym.account, cf_account.as_ptr()),
        (sym.data_protection, sym.bool_true),
    ])
    .ok_or(TokenError::Keychain(-1))?;
    let update_attrs =
        build_dict(&[(sym.value_data, cf_data.as_ptr())]).ok_or(TokenError::Keychain(-1))?;

    // SAFETY: `base_query` and `update_attrs` are valid CFDictionaryRefs.
    let update_rc = unsafe { SecItemUpdate(base_query.as_ptr(), update_attrs.as_ptr()) };
    if update_rc != ERR_SEC_ITEM_NOT_FOUND {
        return check_keychain_status(update_rc);
    }

    let add_attrs = build_dict(&[
        (sym.class, sym.generic_password),
        (sym.service, cf_service.as_ptr()),
        (sym.account, cf_account.as_ptr()),
        (sym.data_protection, sym.bool_true),
        (sym.label, cf_label.as_ptr()),
        (sym.accessible, sym.after_first_unlock),
        (sym.value_data, cf_data.as_ptr()),
    ])
    .ok_or(TokenError::Keychain(-1))?;

    // SAFETY: `add_attrs` is a valid CFDictionaryRef.
    let add_rc = unsafe { SecItemAdd(add_attrs.as_ptr(), ptr::null_mut()) };
    if add_rc == ERR_SEC_DUPLICATE_ITEM {
        // SAFETY: concurrent add won; replace via `SecItemUpdate`.
        let retry_rc = unsafe { SecItemUpdate(base_query.as_ptr(), update_attrs.as_ptr()) };
        return check_keychain_status(retry_rc);
    }
    check_keychain_status(add_rc)
}

/// Deletes the bearer token from the macOS Data Protection Keychain; absence
/// is treated as success.
#[expect(
    unsafe_code,
    reason = "deletes generic password from macOS Data Protection Keychain via SecItemDelete"
)]
pub(super) fn delete_keychain_token(service: &str, account: &str) -> Result<(), TokenError> {
    let cf_service = cf_string(service).ok_or(TokenError::Keychain(-1))?;
    let cf_account = cf_string(account).ok_or(TokenError::Keychain(-1))?;
    let sym = keychain_symbols();
    let query = build_dict(&[
        (sym.class, sym.generic_password),
        (sym.service, cf_service.as_ptr()),
        (sym.account, cf_account.as_ptr()),
        (sym.data_protection, sym.bool_true),
    ])
    .ok_or(TokenError::Keychain(-1))?;
    // SAFETY: `query` is a valid CFDictionaryRef.
    let status = unsafe { SecItemDelete(query.as_ptr()) };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Ok(());
    }
    check_keychain_status(status)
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

const fn check_keychain_status(status: OSStatus) -> Result<(), TokenError> {
    match status {
        ERR_SEC_SUCCESS => Ok(()),
        ERR_SEC_INTERACTION_NOT_ALLOWED => Err(TokenError::KeychainLocked),
        other => Err(TokenError::Keychain(other)),
    }
}
