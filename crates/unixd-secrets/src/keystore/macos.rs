//! macOS Data Protection Keychain backend (`Security.framework`) with local and
//! iCloud Keychain (`kSecAttrSynchronizable`) modes plus self Developer ID
//! signature verification.

use std::{ffi::c_void, ptr};

use secrecy::{SecretBox, zeroize::Zeroize as _};

use super::{
    Keystore, KeystoreError,
    macos_cf::{
        CFBooleanRef, CFDictionaryRef, CFStringRef, CFTypeRef, CfOwned, build_dict, cf_data,
        cf_data_bytes, cf_string, dict_u32, kCFBooleanTrue,
    },
    validate_service_account,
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

#[expect(
    unsafe_code,
    reason = "declares macOS Security framework C FFI symbols for Data Protection Keychain and SecCode"
)]
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecClass: CFStringRef;
    static kSecClassGenericPassword: CFStringRef;
    static kSecAttrService: CFStringRef;
    static kSecAttrAccount: CFStringRef;
    static kSecAttrLabel: CFStringRef;
    static kSecAttrAccessGroup: CFStringRef;
    static kSecAttrAccessible: CFStringRef;
    static kSecAttrAccessibleAfterFirstUnlock: CFStringRef;
    static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: CFStringRef;
    static kSecAttrSynchronizable: CFStringRef;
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

/// Synchronization scope for macOS Data Protection Keychain items.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeychainSync {
    /// Device-local Data Protection item
    /// (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`, never synced).
    #[default]
    Local,
    /// iCloud Keychain synchronized Data Protection item
    /// (`kSecAttrSynchronizable = kCFBooleanTrue`,
    /// `kSecAttrAccessibleAfterFirstUnlock`).
    ICloud,
}

/// Configuration for [`MacosKeychain`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainOptions {
    sync: KeychainSync,
    access_group: Option<String>,
    label: Option<String>,
    require_developer_id: bool,
}

impl Default for KeychainOptions {
    fn default() -> Self {
        Self::new(KeychainSync::Local)
    }
}

impl KeychainOptions {
    /// Creates options for `sync` with `require_developer_id` enabled and no
    /// explicit access group or label override.
    #[must_use]
    pub const fn new(sync: KeychainSync) -> Self {
        Self {
            sync,
            access_group: None,
            label: None,
            require_developer_id: true,
        }
    }

    /// Sets an explicit `kSecAttrAccessGroup` (leaving the binary's default
    /// entitlement access group when omitted).
    #[must_use]
    pub fn with_access_group(mut self, access_group: impl Into<String>) -> Self {
        self.access_group = Some(access_group.into());
        self
    }

    /// Sets the human-readable `kSecAttrLabel` stored on newly created items.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Disables the [`is_developer_id_signed`] check so [`MacosKeychain`]
    /// attempts `Security.framework` calls directly (for example in
    /// custom-entitled test harnesses).
    #[must_use]
    pub const fn without_developer_id_check(mut self) -> Self {
        self.require_developer_id = false;
        self
    }

    /// Returns the configured [`KeychainSync`] scope.
    #[must_use]
    pub const fn sync(&self) -> KeychainSync {
        self.sync
    }

    /// Returns the optional explicit `kSecAttrAccessGroup`.
    #[must_use]
    pub fn access_group(&self) -> Option<&str> {
        self.access_group.as_deref()
    }

    /// Returns the optional item label.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Returns whether Developer ID verification is enforced before Keychain
    /// calls.
    #[must_use]
    pub const fn require_developer_id(&self) -> bool {
        self.require_developer_id
    }
}

/// Pure-Rust `Security.framework` Data Protection Keychain backend.
///
/// Always sets `kSecUseDataProtectionKeychain = kCFBooleanTrue` and never falls
/// back to the Legacy Login Keychain or ad-hoc signing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacosKeychain {
    options: KeychainOptions,
}

impl MacosKeychain {
    /// Creates a [`MacosKeychain`] with explicit `options`.
    #[must_use]
    pub const fn new(options: KeychainOptions) -> Self {
        Self { options }
    }

    /// Creates a device-local Data Protection Keychain backend.
    #[must_use]
    pub const fn local() -> Self {
        Self::new(KeychainOptions::new(KeychainSync::Local))
    }

    /// Creates an iCloud-synchronized (`kSecAttrSynchronizable`) Data
    /// Protection Keychain backend.
    #[must_use]
    pub const fn icloud() -> Self {
        Self::new(KeychainOptions::new(KeychainSync::ICloud))
    }

    /// Returns the active [`KeychainOptions`].
    #[must_use]
    pub const fn options(&self) -> &KeychainOptions {
        &self.options
    }

    fn check_signing(&self) -> Result<(), KeystoreError> {
        if self.options.require_developer_id && !is_developer_id_signed() {
            return Err(KeystoreError::NotDeveloperIdSigned);
        }
        Ok(())
    }

    fn validate_options(&self) -> Result<(), KeystoreError> {
        if let Some(group) = &self.options.access_group
            && (group.is_empty() || group.contains('\0'))
        {
            return Err(KeystoreError::InvalidInput(
                "access_group must be non-empty and NUL-free",
            ));
        }
        if let Some(label) = &self.options.label
            && (label.is_empty() || label.contains('\0'))
        {
            return Err(KeystoreError::InvalidInput(
                "label must be non-empty and NUL-free",
            ));
        }
        Ok(())
    }
}

impl Keystore for MacosKeychain {
    fn label(&self) -> &'static str {
        match self.options.sync {
            KeychainSync::Local => "macos-data-protection",
            KeychainSync::ICloud => "macos-data-protection-icloud",
        }
    }

    fn get(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<SecretBox<String>>, KeystoreError> {
        validate_service_account(service, account)?;
        self.validate_options()?;
        self.check_signing()?;
        read_item(service, account, &self.options)
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), KeystoreError> {
        validate_service_account(service, account)?;
        self.validate_options()?;
        self.check_signing()?;
        write_item(service, account, secret, &self.options)
    }

    fn delete(&self, service: &str, account: &str) -> Result<bool, KeystoreError> {
        validate_service_account(service, account)?;
        self.validate_options()?;
        self.check_signing()?;
        delete_item(service, account, &self.options)
    }
}

struct KeychainSymbols {
    class: CFStringRef,
    generic_password: CFStringRef,
    service: CFStringRef,
    account: CFStringRef,
    label: CFStringRef,
    access_group: CFStringRef,
    accessible: CFStringRef,
    after_first_unlock: CFStringRef,
    after_first_unlock_this_device_only: CFStringRef,
    synchronizable: CFStringRef,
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
    let access_group = unsafe { kSecAttrAccessGroup };
    // SAFETY: immutable Security framework constant.
    let accessible = unsafe { kSecAttrAccessible };
    // SAFETY: immutable Security framework constant.
    let after_first_unlock = unsafe { kSecAttrAccessibleAfterFirstUnlock };
    // SAFETY: immutable Security framework constant.
    let after_first_unlock_this_device_only =
        unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly };
    // SAFETY: immutable Security framework constant.
    let synchronizable = unsafe { kSecAttrSynchronizable };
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
        access_group,
        accessible,
        after_first_unlock,
        after_first_unlock_this_device_only,
        synchronizable,
        data_protection,
        return_data,
        value_data,
        bool_true,
    }
}

/// Returns `true` when the running process has a valid Apple-anchored
/// Developer ID code signature with the hardened runtime enabled and without
/// the ad-hoc flag.
#[must_use]
pub fn is_developer_id_signed() -> bool {
    self_signing_flags().is_some_and(|flags| {
        (flags & K_SEC_CODE_SIGNATURE_ADHOC) == 0 && (flags & K_SEC_CODE_SIGNATURE_RUNTIME) != 0
    })
}

#[expect(
    unsafe_code,
    reason = "checks running process Developer ID code signature via Security.framework"
)]
fn self_signing_flags() -> Option<u32> {
    let mut self_code: SecCodeRef = ptr::null();
    // SAFETY: `self_code` is a valid writable out-pointer.
    let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &raw mut self_code) };
    let code = (status == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(self_code))
        .flatten()?;
    let req_text = cf_string(DEVELOPER_ID_REQUIREMENT)?;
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
    let req = (req_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(requirement))
        .flatten()?;
    // SAFETY: `code` and `req` are valid owned Security.framework references.
    if unsafe { SecCodeCheckValidity(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, req.as_ptr()) }
        != ERR_SEC_SUCCESS
    {
        return None;
    }
    let mut static_raw: SecStaticCodeRef = ptr::null();
    // SAFETY: `code` is valid and `static_raw` is a writable out-pointer.
    let sc_rc = unsafe {
        SecCodeCopyStaticCode(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &raw mut static_raw)
    };
    let static_code = (sc_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(static_raw))
        .flatten()?;
    let mut info_raw: CFDictionaryRef = ptr::null();
    // SAFETY: `static_code` is valid and `info_raw` is a writable out-pointer.
    let info_rc = unsafe {
        SecCodeCopySigningInformation(
            static_code.as_ptr(),
            K_SEC_CS_SIGNING_INFORMATION,
            &raw mut info_raw,
        )
    };
    let info = (info_rc == ERR_SEC_SUCCESS)
        .then(|| CfOwned::from_non_null(info_raw))
        .flatten()?;
    // SAFETY: `kSecCodeInfoFlags` is a constant framework global.
    let flags_key = unsafe { kSecCodeInfoFlags };
    dict_u32(&info, flags_key)
}

#[expect(
    unsafe_code,
    reason = "reads generic password from macOS Data Protection Keychain via SecItemCopyMatching"
)]
fn read_item(
    service: &str,
    account: &str,
    options: &KeychainOptions,
) -> Result<Option<SecretBox<String>>, KeystoreError> {
    let cf_service = cf_string(service).ok_or(KeystoreError::Os(-1))?;
    let cf_account = cf_string(account).ok_or(KeystoreError::Os(-1))?;
    let cf_group = options
        .access_group
        .as_deref()
        .map(|g| cf_string(g).ok_or(KeystoreError::Os(-1)))
        .transpose()?;
    let sym = keychain_symbols();

    let mut entries = Vec::with_capacity(7);
    entries.push((sym.class, sym.generic_password));
    entries.push((sym.service, cf_service.as_ptr()));
    entries.push((sym.account, cf_account.as_ptr()));
    entries.push((sym.data_protection, sym.bool_true));
    entries.push((sym.return_data, sym.bool_true));
    if options.sync == KeychainSync::ICloud {
        entries.push((sym.synchronizable, sym.bool_true));
    }
    if let Some(group) = &cf_group {
        entries.push((sym.access_group, group.as_ptr()));
    }

    let query = build_dict(&entries).ok_or(KeystoreError::Os(-1))?;
    let mut result: CFTypeRef = ptr::null();
    // SAFETY: `query` is a valid CFDictionaryRef and `result` is a writable
    // out-pointer.
    let status = unsafe { SecItemCopyMatching(query.as_ptr(), &raw mut result) };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Ok(None);
    }
    check_status(status)?;
    let data = CfOwned::from_non_null(result).ok_or(KeystoreError::InvalidUtf8)?;
    let bytes = cf_data_bytes(&data).ok_or(KeystoreError::InvalidUtf8)?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Some(SecretBox::new(Box::new(text)))),
        Err(err) => {
            #[expect(
                clippy::collection_is_never_read,
                reason = "buffer is zeroized in place before drop to scrub invalid UTF-8 secret bytes"
            )]
            let mut raw = err.into_bytes();
            raw.zeroize();
            Err(KeystoreError::InvalidUtf8)
        }
    }
}

#[expect(
    unsafe_code,
    reason = "writes generic password to macOS Data Protection Keychain via SecItemUpdate and SecItemAdd"
)]
fn write_item(
    service: &str,
    account: &str,
    secret: &str,
    options: &KeychainOptions,
) -> Result<(), KeystoreError> {
    let cf_service = cf_string(service).ok_or(KeystoreError::Os(-1))?;
    let cf_account = cf_string(account).ok_or(KeystoreError::Os(-1))?;
    let cf_group = options
        .access_group
        .as_deref()
        .map(|g| cf_string(g).ok_or(KeystoreError::Os(-1)))
        .transpose()?;
    let cf_label = options
        .label
        .as_deref()
        .map(|l| cf_string(l).ok_or(KeystoreError::Os(-1)))
        .transpose()?;
    let cf_value = cf_data(secret.as_bytes()).ok_or(KeystoreError::Os(-1))?;
    let sym = keychain_symbols();

    let mut base_entries = Vec::with_capacity(6);
    base_entries.push((sym.class, sym.generic_password));
    base_entries.push((sym.service, cf_service.as_ptr()));
    base_entries.push((sym.account, cf_account.as_ptr()));
    base_entries.push((sym.data_protection, sym.bool_true));
    if options.sync == KeychainSync::ICloud {
        base_entries.push((sym.synchronizable, sym.bool_true));
    }
    if let Some(group) = &cf_group {
        base_entries.push((sym.access_group, group.as_ptr()));
    }

    let base_query = build_dict(&base_entries).ok_or(KeystoreError::Os(-1))?;
    let update_attrs =
        build_dict(&[(sym.value_data, cf_value.as_ptr())]).ok_or(KeystoreError::Os(-1))?;

    // SAFETY: `base_query` and `update_attrs` are valid CFDictionaryRefs.
    let update_rc = unsafe { SecItemUpdate(base_query.as_ptr(), update_attrs.as_ptr()) };
    if update_rc != ERR_SEC_ITEM_NOT_FOUND {
        return check_status(update_rc);
    }

    let accessible = match options.sync {
        KeychainSync::Local => sym.after_first_unlock_this_device_only,
        KeychainSync::ICloud => sym.after_first_unlock,
    };
    let mut add_entries = base_entries;
    add_entries.push((sym.accessible, accessible));
    add_entries.push((sym.value_data, cf_value.as_ptr()));
    if let Some(label) = &cf_label {
        add_entries.push((sym.label, label.as_ptr()));
    }
    let add_attrs = build_dict(&add_entries).ok_or(KeystoreError::Os(-1))?;

    // SAFETY: `add_attrs` is a valid CFDictionaryRef.
    let add_rc = unsafe { SecItemAdd(add_attrs.as_ptr(), ptr::null_mut()) };
    if add_rc == ERR_SEC_DUPLICATE_ITEM {
        // SAFETY: concurrent add won; replace via `SecItemUpdate`.
        let retry_rc = unsafe { SecItemUpdate(base_query.as_ptr(), update_attrs.as_ptr()) };
        return check_status(retry_rc);
    }
    check_status(add_rc)
}

#[expect(
    unsafe_code,
    reason = "deletes generic password from macOS Data Protection Keychain via SecItemDelete"
)]
fn delete_item(
    service: &str,
    account: &str,
    options: &KeychainOptions,
) -> Result<bool, KeystoreError> {
    let cf_service = cf_string(service).ok_or(KeystoreError::Os(-1))?;
    let cf_account = cf_string(account).ok_or(KeystoreError::Os(-1))?;
    let cf_group = options
        .access_group
        .as_deref()
        .map(|g| cf_string(g).ok_or(KeystoreError::Os(-1)))
        .transpose()?;
    let sym = keychain_symbols();

    let mut entries = Vec::with_capacity(6);
    entries.push((sym.class, sym.generic_password));
    entries.push((sym.service, cf_service.as_ptr()));
    entries.push((sym.account, cf_account.as_ptr()));
    entries.push((sym.data_protection, sym.bool_true));
    if options.sync == KeychainSync::ICloud {
        entries.push((sym.synchronizable, sym.bool_true));
    }
    if let Some(group) = &cf_group {
        entries.push((sym.access_group, group.as_ptr()));
    }

    let query = build_dict(&entries).ok_or(KeystoreError::Os(-1))?;
    // SAFETY: `query` is a valid CFDictionaryRef.
    let status = unsafe { SecItemDelete(query.as_ptr()) };
    if status == ERR_SEC_ITEM_NOT_FOUND {
        return Ok(false);
    }
    check_status(status)?;
    Ok(true)
}

const fn check_status(status: OSStatus) -> Result<(), KeystoreError> {
    match status {
        ERR_SEC_SUCCESS => Ok(()),
        ERR_SEC_INTERACTION_NOT_ALLOWED => Err(KeystoreError::Locked),
        other => Err(KeystoreError::Os(other)),
    }
}
