//! macOS peer credential extraction (`getpeereid`, `LOCAL_PEERTOKEN`,
//! `LOCAL_PEERPID`, `proc_pidpath`) and Apple Developer ID `SecCode`
//! verification via Security.framework.

use std::ffi::{CStr, OsString, c_char, c_int, c_void};
use std::os::fd::{AsFd, AsRawFd as _};
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::{fs, io, ptr, slice};

use super::{AuditToken, PeerAuthError, PeerIdentity, PeerPolicy};

const SOL_LOCAL: c_int = 0;
const LOCAL_PEERPID: c_int = 0x002;
const LOCAL_PEERTOKEN: c_int = 0x006;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
const K_SEC_CODE_SIGNATURE_ADHOC: u32 = 0x0002;
const K_SEC_CODE_SIGNATURE_RUNTIME: u32 = 0x10000;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

type OSStatus = i32;
type CFIndex = isize;
type CFTypeID = usize;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFDataRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type SecCodeRef = *const c_void;
type SecStaticCodeRef = *const c_void;
type SecRequirementRef = *const c_void;

unsafe extern "C" {
    fn getpeereid(fd: c_int, euid: *mut u32, egid: *mut u32) -> c_int;
    fn getsockopt(
        sockfd: c_int,
        level: c_int,
        optname: c_int,
        optval: *mut c_void,
        optlen: *mut u32,
    ) -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFDataCreate(allocator: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
    fn CFDataGetLength(the_data: CFDataRef) -> CFIndex;
    fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
    fn CFDataGetTypeID() -> CFTypeID;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFDictionaryGetTypeID() -> CFTypeID;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFStringGetCStringPtr(the_string: CFStringRef, encoding: u32) -> *const c_char;
    fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: CFIndex,
        encoding: u32,
    ) -> u8;
    fn CFStringGetTypeID() -> CFTypeID;
    fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
    fn CFArrayGetTypeID() -> CFTypeID;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CFStringRef;
    static kSecCodeInfoFlags: CFStringRef;
    static kSecCodeInfoTeamIdentifier: CFStringRef;
    static kSecCodeInfoIdentifier: CFStringRef;
    static kSecCodeInfoEntitlementsDict: CFStringRef;
    static kSecCodeInfoUnique: CFStringRef;
    static kSecCodeInfoCdHashes: CFStringRef;

    fn SecCodeCopyGuestWithAttributes(
        host: SecCodeRef,
        attributes: CFDictionaryRef,
        flags: u32,
        guest: *mut SecCodeRef,
    ) -> OSStatus;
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

struct CfOwned(CFTypeRef);

impl CfOwned {
    fn from_non_null(ptr: CFTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    const fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

#[expect(
    unsafe_code,
    reason = "CoreFoundation ownership requires calling CFRelease on non-null owned handles"
)]
impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null owned CoreFoundation reference created
        // by a `Create` or `Copy` API.
        unsafe {
            CFRelease(self.0);
        }
    }
}

pub(super) fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    let (uid, _) = peer_euid_egid(socket)?;
    Ok(uid)
}

#[expect(
    unsafe_code,
    reason = "macOS exposes Unix stream peer credentials through BSD getpeereid(2)"
)]
fn peer_euid_egid(socket: impl AsFd) -> io::Result<(u32, u32)> {
    let mut euid: u32 = 0;
    let mut egid: u32 = 0;
    // SAFETY: `socket` is a valid open file descriptor borrowed for the call,
    // and `euid` and `egid` are valid writable pointers.
    let rc = unsafe { getpeereid(socket.as_fd().as_raw_fd(), &raw mut euid, &raw mut egid) };
    if rc == 0 {
        Ok((euid, egid))
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn peer_identity(socket: impl AsFd) -> io::Result<PeerIdentity> {
    let fd = socket.as_fd();
    let (uid, gid) = peer_euid_egid(fd)?;
    let audit_token = peer_audit_token(fd);
    let pid = peer_pid(fd).or_else(|| audit_token.map(|token| token.as_raw()[5]));
    let executable_path = pid.and_then(resolve_pid_path);
    Ok(PeerIdentity {
        uid,
        gid,
        pid,
        executable_path,
        audit_token,
    })
}

#[expect(
    unsafe_code,
    reason = "macOS exposes LOCAL_PEERPID via getsockopt(SOL_LOCAL, LOCAL_PEERPID)"
)]
fn peer_pid(socket: impl AsFd) -> Option<u32> {
    let mut pid: c_int = 0;
    let mut len = u32::try_from(size_of::<c_int>()).ok()?;
    // SAFETY: `socket` is a valid open descriptor and `pid` has `len` writable
    // bytes.
    let rc = unsafe {
        getsockopt(
            socket.as_fd().as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
        )
    };
    (rc == 0 && pid > 0)
        .then(|| u32::try_from(pid).ok())
        .flatten()
}

#[expect(
    unsafe_code,
    reason = "macOS exposes LOCAL_PEERTOKEN via getsockopt(SOL_LOCAL, LOCAL_PEERTOKEN)"
)]
fn peer_audit_token(socket: impl AsFd) -> Option<AuditToken> {
    let mut words = [0_u32; 8];
    let expected = u32::try_from(size_of::<[u32; 8]>()).ok()?;
    let mut len = expected;
    // SAFETY: `socket` is a valid open descriptor and `words` has 32 writable
    // bytes.
    let rc = unsafe {
        getsockopt(
            socket.as_fd().as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERTOKEN,
            (&raw mut words).cast(),
            &raw mut len,
        )
    };
    (rc == 0 && len == expected).then_some(AuditToken::from_raw(words))
}

#[expect(
    unsafe_code,
    reason = "macOS resolves a process executable path via libproc proc_pidpath(3)"
)]
fn resolve_pid_path(pid: u32) -> Option<PathBuf> {
    let raw_pid = c_int::try_from(pid).ok()?;
    let mut buf = vec![0_u8; PROC_PIDPATHINFO_MAXSIZE];
    let buf_len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is a valid writable allocation of `buf_len` bytes.
    let written = unsafe { proc_pidpath(raw_pid, buf.as_mut_ptr().cast(), buf_len) };
    let used = usize::try_from(written).ok()?;
    if used == 0 || used > buf.len() {
        return None;
    }
    buf.truncate(used);
    let raw = PathBuf::from(OsString::from_vec(buf));
    Some(fs::canonicalize(&raw).unwrap_or(raw))
}

pub(super) fn verify_signing_policy(
    identity: &PeerIdentity,
    policy: &PeerPolicy,
) -> Result<(), PeerAuthError> {
    let token = identity
        .audit_token
        .ok_or(PeerAuthError::CodeSignatureRejected)?;
    let code = copy_guest_for_audit_token(token).ok_or(PeerAuthError::CodeSignatureRejected)?;
    let requirement =
        create_requirement("anchor apple generic").ok_or(PeerAuthError::CodeSignatureRejected)?;
    if !check_code_validity(&code, &requirement) {
        return Err(PeerAuthError::CodeSignatureRejected);
    }
    let static_code = copy_static_code(&code).ok_or(PeerAuthError::CodeSignatureRejected)?;
    let info = copy_signing_info(&static_code).ok_or(PeerAuthError::CodeSignatureRejected)?;

    let flags = dict_u32(&info, sec_key_flags()).ok_or(PeerAuthError::CodeSignatureRejected)?;
    if (flags & K_SEC_CODE_SIGNATURE_ADHOC) != 0 || (flags & K_SEC_CODE_SIGNATURE_RUNTIME) == 0 {
        return Err(PeerAuthError::CodeSignatureRejected);
    }
    let team_id =
        dict_string(&info, sec_key_team_id()).ok_or(PeerAuthError::CodeSignatureRejected)?;
    if team_id.is_empty() {
        return Err(PeerAuthError::CodeSignatureRejected);
    }

    let matched = match policy {
        PeerPolicy::SameUid | PeerPolicy::Uid(_) => true,
        PeerPolicy::RequireTeamId(expected) => !expected.is_empty() && team_id == *expected,
        PeerPolicy::RequireSigningId(expected) => {
            !expected.is_empty()
                && dict_string(&info, sec_key_identifier()).as_deref() == Some(expected.as_str())
        }
        PeerPolicy::RequireEntitlement(key) => {
            !key.is_empty() && dict_has_true_entitlement(&info, key)
        }
        PeerPolicy::RequireCdHash(expected) => {
            !expected.is_empty() && dict_matches_cdhash(&info, expected)
        }
    };
    if matched {
        Ok(())
    } else {
        Err(PeerAuthError::CodeSignatureRejected)
    }
}

#[expect(
    unsafe_code,
    reason = "reads Security.framework static CFStringRef extern symbol"
)]
fn sec_key_flags() -> CFStringRef {
    // SAFETY: `kSecCodeInfoFlags` is a constant immutable framework global.
    unsafe { kSecCodeInfoFlags }
}

#[expect(
    unsafe_code,
    reason = "reads Security.framework static CFStringRef extern symbol"
)]
fn sec_key_team_id() -> CFStringRef {
    // SAFETY: `kSecCodeInfoTeamIdentifier` is a constant immutable framework
    // global.
    unsafe { kSecCodeInfoTeamIdentifier }
}

#[expect(
    unsafe_code,
    reason = "reads Security.framework static CFStringRef extern symbol"
)]
fn sec_key_identifier() -> CFStringRef {
    // SAFETY: `kSecCodeInfoIdentifier` is a constant immutable framework
    // global.
    unsafe { kSecCodeInfoIdentifier }
}

#[expect(
    unsafe_code,
    reason = "calls CoreFoundation and Security.framework to resolve SecCode from audit_token_t"
)]
fn copy_guest_for_audit_token(token: AuditToken) -> Option<CfOwned> {
    let raw = token.to_ne_bytes();
    let raw_len = CFIndex::try_from(raw.len()).ok()?;
    // SAFETY: `raw` is a valid 32-byte slice for the duration of
    // `CFDataCreate`.
    let data = CfOwned::from_non_null(unsafe { CFDataCreate(ptr::null(), raw.as_ptr(), raw_len) })?;
    // SAFETY: `kSecGuestAttributeAudit` is a constant immutable framework
    // global.
    let key: CFTypeRef = unsafe { kSecGuestAttributeAudit };
    let val: CFTypeRef = data.as_ptr();
    // SAFETY: `kCFTypeDictionaryKeyCallBacks` is an immutable framework global.
    let key_callbacks: *const c_void = unsafe { &raw const kCFTypeDictionaryKeyCallBacks };
    // SAFETY: `kCFTypeDictionaryValueCallBacks` is an immutable framework
    // global.
    let value_callbacks: *const c_void = unsafe { &raw const kCFTypeDictionaryValueCallBacks };
    // SAFETY: `key` and `val` are single-element valid pointers with standard
    // CF callbacks.
    let attrs = CfOwned::from_non_null(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            &raw const key,
            &raw const val,
            1,
            key_callbacks,
            value_callbacks,
        )
    })?;
    let mut guest: SecCodeRef = ptr::null();
    // SAFETY: `attrs` is a valid CFDictionary and `guest` is a valid
    // out-pointer.
    let status = unsafe {
        SecCodeCopyGuestWithAttributes(
            ptr::null(),
            attrs.as_ptr(),
            K_SEC_CS_DEFAULT_FLAGS,
            &raw mut guest,
        )
    };
    (status == 0)
        .then(|| CfOwned::from_non_null(guest))
        .flatten()
}

#[expect(unsafe_code, reason = "creates an immutable CFString from UTF-8 bytes")]
fn cf_string_from_str(text: &str) -> Option<CfOwned> {
    let len = CFIndex::try_from(text.len()).ok()?;
    // SAFETY: `text` is valid UTF-8 for `len` bytes.
    CfOwned::from_non_null(unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            text.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    })
}

#[expect(
    unsafe_code,
    reason = "compiles a Security.framework code signing requirement string"
)]
fn create_requirement(text: &str) -> Option<CfOwned> {
    let cf_text = cf_string_from_str(text)?;
    let mut req: SecRequirementRef = ptr::null();
    // SAFETY: `cf_text` is a valid CFStringRef and `req` is a valid
    // out-pointer.
    let status = unsafe {
        SecRequirementCreateWithString(cf_text.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &raw mut req)
    };
    (status == 0).then(|| CfOwned::from_non_null(req)).flatten()
}

#[expect(
    unsafe_code,
    reason = "validates a dynamic SecCodeRef against a SecRequirementRef"
)]
fn check_code_validity(code: &CfOwned, requirement: &CfOwned) -> bool {
    // SAFETY: `code` and `requirement` are valid owned Security.framework refs.
    let status = unsafe {
        SecCodeCheckValidity(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, requirement.as_ptr())
    };
    status == 0
}

#[expect(
    unsafe_code,
    reason = "converts a dynamic SecCodeRef to a SecStaticCodeRef for signing info inspection"
)]
fn copy_static_code(code: &CfOwned) -> Option<CfOwned> {
    let mut static_code: SecStaticCodeRef = ptr::null();
    // SAFETY: `code` is a valid SecCodeRef and `static_code` is a valid
    // out-pointer.
    let status = unsafe {
        SecCodeCopyStaticCode(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &raw mut static_code)
    };
    (status == 0)
        .then(|| CfOwned::from_non_null(static_code))
        .flatten()
}

#[expect(
    unsafe_code,
    reason = "copies signing information CFDictionary from a SecStaticCodeRef"
)]
fn copy_signing_info(static_code: &CfOwned) -> Option<CfOwned> {
    let mut info: CFDictionaryRef = ptr::null();
    // SAFETY: `static_code` is a valid SecStaticCodeRef and `info` is a valid
    // out-pointer.
    let status = unsafe {
        SecCodeCopySigningInformation(
            static_code.as_ptr(),
            K_SEC_CS_SIGNING_INFORMATION,
            &raw mut info,
        )
    };
    (status == 0)
        .then(|| CfOwned::from_non_null(info))
        .flatten()
}

#[expect(unsafe_code, reason = "reads a borrowed entry from a CFDictionaryRef")]
fn dict_value(dict: CFDictionaryRef, key: CFTypeRef) -> Option<CFTypeRef> {
    // SAFETY: `dict` and `key` are valid non-null CoreFoundation references.
    let value = unsafe { CFDictionaryGetValue(dict, key) };
    (!value.is_null()).then_some(value)
}

#[expect(
    unsafe_code,
    reason = "extracts a u32 from a CFNumberRef stored in signing info"
)]
fn dict_u32(dict: &CfOwned, key: CFStringRef) -> Option<u32> {
    let val = dict_value(dict.as_ptr(), key)?;
    // SAFETY: `val` is a valid CoreFoundation reference from `dict`.
    let type_id = unsafe { CFGetTypeID(val) };
    // SAFETY: `CFNumberGetTypeID` takes no arguments and returns a constant
    // type ID.
    let number_type = unsafe { CFNumberGetTypeID() };
    if type_id != number_type {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: `val` is verified to be a CFNumberRef and `out` is a writable
    // i64.
    let ok = unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) };
    (ok != 0).then(|| u32::try_from(out).ok()).flatten()
}

#[expect(unsafe_code, reason = "converts a CFStringRef to an owned Rust String")]
fn cf_string_to_string(value: CFTypeRef) -> Option<String> {
    // SAFETY: `value` is a valid non-null CoreFoundation reference.
    let type_id = unsafe { CFGetTypeID(value) };
    // SAFETY: `CFStringGetTypeID` returns a constant type ID.
    let str_type = unsafe { CFStringGetTypeID() };
    if type_id != str_type {
        return None;
    }
    // SAFETY: `value` is verified to be a CFStringRef.
    let fast_ptr = unsafe { CFStringGetCStringPtr(value, K_CF_STRING_ENCODING_UTF8) };
    if !fast_ptr.is_null() {
        // SAFETY: `CFStringGetCStringPtr` returned a NUL-terminated UTF-8 C
        // string valid while `value` stays alive.
        let cstr = unsafe { CStr::from_ptr(fast_ptr) };
        return cstr.to_str().ok().map(str::to_owned);
    }
    // SAFETY: `value` is verified to be a CFStringRef.
    let utf16_len = unsafe { CFStringGetLength(value) };
    // SAFETY: `CFStringGetMaximumSizeForEncoding` is pure arithmetic on length.
    let max_bytes =
        unsafe { CFStringGetMaximumSizeForEncoding(utf16_len, K_CF_STRING_ENCODING_UTF8) };
    let buf_size = usize::try_from(max_bytes).ok()?.checked_add(1)?;
    let mut buf = vec![0_u8; buf_size];
    let cf_buf_size = CFIndex::try_from(buf.len()).ok()?;
    // SAFETY: `value` is a valid CFStringRef and `buf` has `cf_buf_size`
    // writable bytes.
    let ok = unsafe {
        CFStringGetCString(
            value,
            buf.as_mut_ptr().cast(),
            cf_buf_size,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let nul = buf.iter().position(|&byte| byte == 0)?;
    String::from_utf8(buf[..nul].to_vec()).ok()
}

fn dict_string(dict: &CfOwned, key: CFStringRef) -> Option<String> {
    let val = dict_value(dict.as_ptr(), key)?;
    cf_string_to_string(val)
}

#[expect(
    unsafe_code,
    reason = "checks a boolean entitlement inside kSecCodeInfoEntitlementsDict"
)]
fn dict_has_true_entitlement(info: &CfOwned, entitlement_key: &str) -> bool {
    // SAFETY: `kSecCodeInfoEntitlementsDict` is a constant immutable framework
    // global.
    let ent_key = unsafe { kSecCodeInfoEntitlementsDict };
    let Some(ent_dict) = dict_value(info.as_ptr(), ent_key) else {
        return false;
    };
    // SAFETY: `ent_dict` is a valid CoreFoundation reference from `info`.
    let ent_type = unsafe { CFGetTypeID(ent_dict) };
    // SAFETY: `CFDictionaryGetTypeID` returns a constant type ID.
    let dict_type = unsafe { CFDictionaryGetTypeID() };
    if ent_type != dict_type {
        return false;
    }
    let Some(cf_key) = cf_string_from_str(entitlement_key) else {
        return false;
    };
    let Some(val) = dict_value(ent_dict, cf_key.as_ptr()) else {
        return false;
    };
    // SAFETY: `val` is a valid CoreFoundation reference from `ent_dict`.
    let val_type = unsafe { CFGetTypeID(val) };
    // SAFETY: `CFBooleanGetTypeID` returns a constant type ID.
    let bool_type = unsafe { CFBooleanGetTypeID() };
    if val_type != bool_type {
        return false;
    }
    // SAFETY: `val` is verified to be a CFBooleanRef.
    unsafe { CFBooleanGetValue(val) != 0 }
}

#[expect(unsafe_code, reason = "reads a CFDataRef byte slice from signing info")]
fn cf_data_equals(value: CFTypeRef, expected: &[u8]) -> bool {
    // SAFETY: `value` is a valid non-null CoreFoundation reference.
    let val_type = unsafe { CFGetTypeID(value) };
    // SAFETY: `CFDataGetTypeID` returns a constant type ID.
    let data_type = unsafe { CFDataGetTypeID() };
    if val_type != data_type {
        return false;
    }
    // SAFETY: `value` is verified to be a CFDataRef.
    let len = unsafe { CFDataGetLength(value) };
    let Ok(byte_len) = usize::try_from(len) else {
        return false;
    };
    if byte_len != expected.len() {
        return false;
    }
    // SAFETY: `value` is verified to be a CFDataRef.
    let ptr = unsafe { CFDataGetBytePtr(value) };
    if ptr.is_null() {
        return expected.is_empty();
    }
    // SAFETY: `ptr` points to `byte_len` readable bytes owned by `value`.
    let bytes = unsafe { slice::from_raw_parts(ptr, byte_len) };
    constant_time_eq(bytes, expected)
}

#[expect(
    unsafe_code,
    reason = "compares kSecCodeInfoUnique and kSecCodeInfoCdHashes against expected bytes"
)]
fn dict_matches_cdhash(info: &CfOwned, expected: &[u8]) -> bool {
    // SAFETY: `kSecCodeInfoUnique` is a constant immutable framework global.
    let unique_key = unsafe { kSecCodeInfoUnique };
    if let Some(unique) = dict_value(info.as_ptr(), unique_key)
        && cf_data_equals(unique, expected)
    {
        return true;
    }
    // SAFETY: `kSecCodeInfoCdHashes` is a constant immutable framework global.
    let hashes_key = unsafe { kSecCodeInfoCdHashes };
    let Some(hashes) = dict_value(info.as_ptr(), hashes_key) else {
        return false;
    };
    // SAFETY: `hashes` is a valid CoreFoundation reference from `info`.
    let val_type = unsafe { CFGetTypeID(hashes) };
    // SAFETY: `CFArrayGetTypeID` returns a constant type ID.
    let arr_type = unsafe { CFArrayGetTypeID() };
    if val_type != arr_type {
        return false;
    }
    // SAFETY: `hashes` is verified to be a CFArrayRef.
    let count = unsafe { CFArrayGetCount(hashes) };
    for idx in 0..count {
        // SAFETY: `idx` is strictly within `0..count` of `hashes`.
        let item = unsafe { CFArrayGetValueAtIndex(hashes, idx) };
        if !item.is_null() && cf_data_equals(item, expected) {
            return true;
        }
    }
    false
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
