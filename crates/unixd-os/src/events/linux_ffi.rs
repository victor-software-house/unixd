//! Raw Linux `signalfd(2)`, `pthread_sigmask(3)`, and async-signal-safe
//! `eventfd` fallback helpers for [`super::linux`].

use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::{io, ptr};

use rustix::event::{EventfdFlags, eventfd};
use rustix::io::read;

pub(super) const SIGINT_NUM: c_int = 2;
pub(super) const SIGTERM_NUM: c_int = 15;
const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
const SFD_NONBLOCK: c_int = 0o4000;
const SFD_CLOEXEC: c_int = 0o2_000_000;

pub(super) const BIT_INT: u8 = 0b01;
pub(super) const BIT_TERM: u8 = 0b10;

/// Process-global async-signal-safe fallback wakeup for multi-threaded
/// processes where another thread did not block `SIGINT`/`SIGTERM` before
/// `watch_signals` ran. Single-threaded daemons receive signals straight from
/// `signalfd(2)` without running this handler.
static FALLBACK_SIGNAL_BITS: AtomicU8 = AtomicU8::new(0);
static FALLBACK_EFD_RAW: AtomicI32 = AtomicI32::new(-1);
static FALLBACK_EFD: OnceLock<OwnedFd> = OnceLock::new();

#[derive(Default)]
struct SignalSlot {
    count: usize,
    previous: usize,
}

#[derive(Default)]
struct GlobalSignalState {
    int: SignalSlot,
    term: SignalSlot,
}

static GLOBAL_SIGNALS: OnceLock<Mutex<GlobalSignalState>> = OnceLock::new();

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SigSet {
    words: [u64; 16],
}

impl Default for SigSet {
    fn default() -> Self {
        Self { words: [0; 16] }
    }
}

#[expect(
    unsafe_code,
    reason = "C FFI declarations for Linux signalfd, sigset, and signal syscalls"
)]
unsafe extern "C" {
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, signum: c_int) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const SigSet, oldset: *mut SigSet) -> c_int;
    fn signalfd(fd: c_int, mask: *const SigSet, flags: c_int) -> c_int;
    fn signal(signum: c_int, handler: *const c_void) -> *const c_void;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

#[expect(
    unsafe_code,
    reason = "POSIX async-signal-safe signal handler writes one 8-byte counter to eventfd"
)]
extern "C" fn fallback_signal_handler(sig: c_int) {
    let bit = match sig {
        SIGINT_NUM => BIT_INT,
        SIGTERM_NUM => BIT_TERM,
        _ => return,
    };
    FALLBACK_SIGNAL_BITS.fetch_or(bit, Ordering::Release);
    let fd = FALLBACK_EFD_RAW.load(Ordering::Acquire);
    if fd >= 0 {
        let one: u64 = 1;
        let ptr: *const c_void = ptr::from_ref(&one).cast();
        // SAFETY: `write(2)` is async-signal-safe and `FALLBACK_EFD` lives for
        // the process lifetime once initialized in `FALLBACK_EFD`.
        let _ = unsafe { write(fd, ptr, size_of::<u64>()) };
    }
}

pub(super) fn fallback_eventfd() -> io::Result<&'static OwnedFd> {
    if let Some(fd) = FALLBACK_EFD.get() {
        return Ok(fd);
    }
    let created =
        eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC).map_err(io::Error::from)?;
    let _ = FALLBACK_EFD.set(created);
    let fd = FALLBACK_EFD
        .get()
        .ok_or_else(|| io::Error::other("fallback eventfd initialization failed"))?;
    FALLBACK_EFD_RAW.store(fd.as_raw_fd(), Ordering::Release);
    Ok(fd)
}

pub(super) fn existing_fallback_eventfd() -> Option<&'static OwnedFd> {
    FALLBACK_EFD.get()
}

pub(super) fn take_fallback_bits(watched_mask: u8) -> u8 {
    if let Some(efd) = FALLBACK_EFD.get() {
        let mut buf = [0_u8; 8];
        while read(efd, &mut buf).is_ok() {}
    }
    FALLBACK_SIGNAL_BITS.swap(0, Ordering::AcqRel) & watched_mask
}

#[expect(
    unsafe_code,
    reason = "Linux sigset_t initialization uses POSIX sigemptyset and sigaddset"
)]
pub(super) fn build_sigset(bits: u8) -> io::Result<SigSet> {
    let mut set = SigSet::default();
    // SAFETY: `set` is a valid, properly aligned `sigset_t` buffer.
    if unsafe { sigemptyset(ptr::from_mut(&mut set)) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (bits & BIT_INT) != 0 {
        // SAFETY: `set` was initialized by `sigemptyset` and `SIGINT_NUM` is a
        // valid signal.
        if unsafe { sigaddset(ptr::from_mut(&mut set), SIGINT_NUM) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if (bits & BIT_TERM) != 0 {
        // SAFETY: `set` was initialized by `sigemptyset` and `SIGTERM_NUM` is a
        // valid signal.
        if unsafe { sigaddset(ptr::from_mut(&mut set), SIGTERM_NUM) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(set)
}

#[expect(
    unsafe_code,
    reason = "blocking signals for signalfd(2) requires pthread_sigmask"
)]
pub(super) fn block_thread_signals(mask: &SigSet) -> io::Result<SigSet> {
    let mut old = SigSet::default();
    // SAFETY: Both pointers reference valid `SigSet` structs on the stack.
    let rc = unsafe { pthread_sigmask(SIG_BLOCK, ptr::from_ref(mask), ptr::from_mut(&mut old)) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(old)
}

#[expect(
    unsafe_code,
    reason = "restoring the caller thread's signal mask requires pthread_sigmask"
)]
pub(super) fn restore_thread_signals(old_mask: &SigSet) {
    // SAFETY: `old_mask` is a valid `SigSet` saved by `pthread_sigmask`.
    let _ = unsafe { pthread_sigmask(SIG_SETMASK, ptr::from_ref(old_mask), ptr::null_mut()) };
}

#[expect(
    unsafe_code,
    reason = "creating a Linux signalfd(2) requires the C syscall wrapper and OwnedFd::from_raw_fd"
)]
pub(super) fn create_signalfd(mask: &SigSet) -> io::Result<OwnedFd> {
    // SAFETY: `mask` is an initialized `SigSet`; passing `-1` allocates a new
    // signalfd.
    let raw = unsafe { signalfd(-1, ptr::from_ref(mask), SFD_NONBLOCK | SFD_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `signalfd` returned a freshly created, exclusively owned file
    // descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[expect(
    unsafe_code,
    reason = "updating an existing signalfd(2) mask requires the C syscall wrapper"
)]
pub(super) fn update_signalfd(raw_fd: RawFd, mask: &SigSet) -> io::Result<()> {
    // SAFETY: `raw_fd` is an open signalfd owned by `self` and `mask` is
    // initialized.
    let rc = unsafe { signalfd(raw_fd, ptr::from_ref(mask), SFD_NONBLOCK | SFD_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    clippy::as_conversions,
    reason = "installing the async-signal-safe fallback handler uses POSIX signal() with a C function pointer"
)]
fn install_one_handler(signum: c_int, slot: &mut SignalSlot) -> io::Result<()> {
    if slot.count == 0 {
        let handler_ptr = fallback_signal_handler as *const () as *const c_void;
        // SAFETY: `fallback_signal_handler` is `extern "C"` and strictly
        // async-signal-safe.
        let prev = unsafe { signal(signum, handler_ptr) };
        if prev.addr() == usize::MAX {
            return Err(io::Error::last_os_error());
        }
        slot.previous = prev.addr();
    }
    slot.count = slot.count.saturating_add(1);
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "restoring the previous POSIX signal disposition requires signal()"
)]
fn uninstall_one_handler(signum: c_int, slot: &mut SignalSlot) {
    if slot.count == 0 {
        return;
    }
    slot.count -= 1;
    if slot.count == 0 {
        let prev = ptr::without_provenance::<c_void>(slot.previous);
        // SAFETY: `prev` is the exact opaque handler pointer returned by
        // `signal()`.
        let _ = unsafe { signal(signum, prev) };
    }
}

pub(super) fn install_global_fallback_handlers(added_bits: u8) -> io::Result<()> {
    let lock = GLOBAL_SIGNALS.get_or_init(|| Mutex::new(GlobalSignalState::default()));
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if (added_bits & BIT_INT) != 0 {
        install_one_handler(SIGINT_NUM, &mut state.int)?;
    }
    if (added_bits & BIT_TERM) != 0
        && let Err(err) = install_one_handler(SIGTERM_NUM, &mut state.term)
    {
        if (added_bits & BIT_INT) != 0 {
            uninstall_one_handler(SIGINT_NUM, &mut state.int);
        }
        return Err(err);
    }
    Ok(())
}

pub(super) fn uninstall_global_fallback_handlers(bits: u8) {
    let Some(lock) = GLOBAL_SIGNALS.get() else {
        return;
    };
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if (bits & BIT_INT) != 0 {
        uninstall_one_handler(SIGINT_NUM, &mut state.int);
    }
    if (bits & BIT_TERM) != 0 {
        uninstall_one_handler(SIGTERM_NUM, &mut state.term);
    }
}
