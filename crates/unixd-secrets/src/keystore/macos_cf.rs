//! Owned CoreFoundation FFI wrappers (`CFString`, `CFData`, `CFDictionary`,
//! `CFNumber`) used by macOS Data Protection Keychain and code-signing checks.

use std::ffi::c_void;
use std::{ptr, slice};

pub(super) type CFIndex = isize;
pub(super) type CFTypeID = usize;
pub(super) type CFTypeRef = *const c_void;
pub(super) type CFAllocatorRef = *const c_void;
pub(super) type CFBooleanRef = *const c_void;
pub(super) type CFStringRef = *const c_void;
pub(super) type CFDataRef = *const c_void;
pub(super) type CFDictionaryRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[expect(
    unsafe_code,
    reason = "declares macOS CoreFoundation framework C FFI symbols"
)]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(super) static kCFBooleanTrue: CFBooleanRef;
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
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFNumberGetTypeID() -> CFTypeID;
}

pub(super) struct CfOwned(CFTypeRef);

impl CfOwned {
    pub(super) fn from_non_null(ptr: CFTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    pub(super) const fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

#[expect(
    unsafe_code,
    reason = "CoreFoundation ownership requires CFRelease on non-null owned handles"
)]
impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned non-null CoreFoundation reference.
        unsafe {
            CFRelease(self.0);
        }
    }
}

#[expect(
    unsafe_code,
    reason = "creates a CoreFoundation UTF-8 CFStringRef from a Rust &str"
)]
pub(super) fn cf_string(text: &str) -> Option<CfOwned> {
    let len = CFIndex::try_from(text.len()).ok()?;
    // SAFETY: `text` points to `len` valid UTF-8 bytes for the call.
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
    reason = "creates a CoreFoundation CFDataRef from a byte slice"
)]
pub(super) fn cf_data(bytes: &[u8]) -> Option<CfOwned> {
    let len = CFIndex::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` points to `len` readable bytes for the call.
    CfOwned::from_non_null(unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), len) })
}

#[expect(
    unsafe_code,
    reason = "constructs an immutable CFDictionaryRef from parallel key/value arrays"
)]
pub(super) fn build_dict(entries: &[(CFTypeRef, CFTypeRef)]) -> Option<CfOwned> {
    let mut keys = Vec::with_capacity(entries.len());
    let mut values = Vec::with_capacity(entries.len());
    for &(key, value) in entries {
        keys.push(key);
        values.push(value);
    }
    let count = CFIndex::try_from(entries.len()).ok()?;
    // SAFETY: `kCFTypeDictionaryKeyCallBacks` is an immutable framework global.
    let key_cb = unsafe { &raw const kCFTypeDictionaryKeyCallBacks };
    // SAFETY: `kCFTypeDictionaryValueCallBacks` is an immutable framework
    // global.
    let val_cb = unsafe { &raw const kCFTypeDictionaryValueCallBacks };
    // SAFETY: `keys` and `values` hold `count` valid CoreFoundation references.
    CfOwned::from_non_null(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            count,
            key_cb,
            val_cb,
        )
    })
}

#[expect(
    unsafe_code,
    reason = "extracts u32 from CFNumberRef inside Security.framework dictionary"
)]
pub(super) fn dict_u32(dict: &CfOwned, key: CFStringRef) -> Option<u32> {
    // SAFETY: `dict` and `key` are valid CoreFoundation references.
    let val = unsafe { CFDictionaryGetValue(dict.as_ptr(), key) };
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is a valid CoreFoundation reference.
    let kind = unsafe { CFGetTypeID(val) };
    // SAFETY: `CFNumberGetTypeID` returns a constant type ID.
    let num_kind = unsafe { CFNumberGetTypeID() };
    if kind != num_kind {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: `val` is verified as CFNumberRef and `out` is writable.
    let ok = unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) };
    (ok != 0).then(|| u32::try_from(out).ok()).flatten()
}

#[expect(
    unsafe_code,
    reason = "copies byte payload from an owned CFDataRef returned by SecItemCopyMatching"
)]
pub(super) fn cf_data_bytes(data: &CfOwned) -> Option<Vec<u8>> {
    // SAFETY: `data` is an owned CoreFoundation object.
    let kind = unsafe { CFGetTypeID(data.as_ptr()) };
    // SAFETY: `CFDataGetTypeID` returns a constant type ID.
    let data_kind = unsafe { CFDataGetTypeID() };
    if kind != data_kind {
        return None;
    }
    // SAFETY: `data` is verified as CFDataRef.
    let len = unsafe { CFDataGetLength(data.as_ptr()) };
    let count = usize::try_from(len).ok()?;
    if count == 0 {
        return Some(Vec::new());
    }
    // SAFETY: `data` is verified as CFDataRef.
    let ptr = unsafe { CFDataGetBytePtr(data.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` points to `count` readable bytes owned by `data`.
    Some(unsafe { slice::from_raw_parts(ptr, count) }.to_vec())
}
