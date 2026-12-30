//! Raw Linux `signalfd(2)`, `pthread_sigmask(3)`, and lock-free per-poller
//! `eventfd` signal broadcast helpers for [`super::linux`].

use std::{
    ffi::{c_int, c_void},
    io::{self, Error as IoError},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
    },
};

use rustix::{
    event::{EventfdFlags, eventfd},
    io::read,
};

pub(super) const SIGINT_NUM: c_int = 2;
pub(super) const SIGTERM_NUM: c_int = 15;
const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
const SFD_NONBLOCK: c_int = 0o4000;
const SFD_CLOEXEC: c_int = 0o2_000_000;

pub(super) const BIT_INT: u8 = 0b01;
pub(super) const BIT_TERM: u8 = 0b10;

/// Maximum concurrent `Poller` instances watching signals in one process.
const MAX_SIGNAL_WATCHERS: usize = 64;

/// Lock-free per-poller signal broadcast slot.
///
/// Once created, a slot's `eventfd` lives for the process lifetime inside
/// `OnceLock<OwnedFd>` so async-signal-safe `write(2)` calls never race with
/// `close(2)`. When a `Poller` drops, its slot is returned to the pool with
/// `mask == 0` so future pollers reuse the same descriptor.
struct WatcherSlot {
    claimed: AtomicBool,
    mask: AtomicU8,
    pending: AtomicU8,
    efd_raw: AtomicI32,
    efd_owned: OnceLock<OwnedFd>,
}

impl WatcherSlot {
    const fn new() -> Self {
        Self {
            claimed: AtomicBool::new(false),
            mask: AtomicU8::new(0),
            pending: AtomicU8::new(0),
            efd_raw: AtomicI32::new(-1),
            efd_owned: OnceLock::new(),
        }
    }

    fn eventfd(&self) -> io::Result<&OwnedFd> {
        if let Some(fd) = self.efd_owned.get() {
            return Ok(fd);
        }
        let created =
            eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC).map_err(IoError::from)?;
        let _ = self.efd_owned.set(created);
        let fd = self
            .efd_owned
            .get()
            .ok_or_else(|| IoError::other("watcher eventfd initialization failed"))?;
        self.efd_raw.store(fd.as_raw_fd(), Ordering::Release);
        Ok(fd)
    }

    fn drain_efd(&self) {
        if let Some(efd) = self.efd_owned.get() {
            let mut buf = [0_u8; 8];
            while read(efd, &mut buf).is_ok() {}
        }
    }
}

static WATCHERS: [WatcherSlot; MAX_SIGNAL_WATCHERS] =
    [const { WatcherSlot::new() }; MAX_SIGNAL_WATCHERS];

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
#[derive(Clone, Copy, Default)]
pub(super) struct SigSet {
    words: [u64; 16],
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

/// Async-signal-safe fan-out: sets `bit` and pokes the `eventfd` of every
/// active `Poller` watching that signal bit.
#[expect(
    unsafe_code,
    reason = "async-signal-safe eventfd wakeup writes one 8-byte counter via write(2)"
)]
pub(super) fn broadcast_signal_bit(bit: u8) {
    let one: u64 = 1;
    let ptr: *const c_void = ptr::from_ref(&one).cast();
    for slot in &WATCHERS {
        if (slot.mask.load(Ordering::Acquire) & bit) != 0 {
            slot.pending.fetch_or(bit, Ordering::Release);
            let fd = slot.efd_raw.load(Ordering::Acquire);
            if fd >= 0 {
                // SAFETY: `write(2)` is async-signal-safe and `slot.efd_owned`
                // lives for the process lifetime once initialized.
                let _ = unsafe { write(fd, ptr, size_of::<u64>()) };
            }
        }
    }
}

extern "C" fn fallback_signal_handler(sig: c_int) {
    let bit = match sig {
        SIGINT_NUM => BIT_INT,
        SIGTERM_NUM => BIT_TERM,
        _ => return,
    };
    broadcast_signal_bit(bit);
}

pub(super) fn claim_watcher_slot() -> io::Result<(usize, &'static OwnedFd)> {
    for (idx, slot) in WATCHERS.iter().enumerate() {
        if slot
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            slot.mask.store(0, Ordering::Release);
            slot.pending.store(0, Ordering::Release);
            match slot.eventfd() {
                Ok(efd) => {
                    slot.drain_efd();
                    return Ok((idx, efd));
                }
                Err(err) => {
                    slot.claimed.store(false, Ordering::Release);
                    return Err(err);
                }
            }
        }
    }
    Err(IoError::other("too many concurrent signal watchers"))
}

pub(super) fn set_watcher_mask(slot_idx: usize, mask: u8) {
    if let Some(slot) = WATCHERS.get(slot_idx) {
        slot.mask.store(mask, Ordering::Release);
    }
}

pub(super) fn take_watcher_bits(slot_idx: usize, watched_mask: u8) -> u8 {
    let Some(slot) = WATCHERS.get(slot_idx) else {
        return 0;
    };
    slot.drain_efd();
    slot.pending.swap(0, Ordering::AcqRel) & watched_mask
}

pub(super) fn release_watcher_slot(slot_idx: usize) -> Option<&'static OwnedFd> {
    let slot = WATCHERS.get(slot_idx)?;
    slot.mask.store(0, Ordering::Release);
    slot.pending.store(0, Ordering::Release);
    slot.drain_efd();
    let efd = slot.efd_owned.get();
    slot.claimed.store(false, Ordering::Release);
    efd
}

#[expect(
    unsafe_code,
    reason = "Linux sigset_t initialization uses POSIX sigemptyset and sigaddset"
)]
pub(super) fn build_sigset(bits: u8) -> io::Result<SigSet> {
    let mut set = SigSet::default();
    // SAFETY: `set` is a valid, properly aligned `sigset_t` buffer.
    if unsafe { sigemptyset(ptr::from_mut(&mut set)) } != 0 {
        return Err(IoError::last_os_error());
    }
    if (bits & BIT_INT) != 0 {
        // SAFETY: `set` was initialized by `sigemptyset` and `SIGINT_NUM` is a
        // valid signal.
        if unsafe { sigaddset(ptr::from_mut(&mut set), SIGINT_NUM) } != 0 {
            return Err(IoError::last_os_error());
        }
    }
    if (bits & BIT_TERM) != 0 {
        // SAFETY: `set` was initialized by `sigemptyset` and `SIGTERM_NUM` is a
        // valid signal.
        if unsafe { sigaddset(ptr::from_mut(&mut set), SIGTERM_NUM) } != 0 {
            return Err(IoError::last_os_error());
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
        return Err(IoError::from_raw_os_error(rc));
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
        return Err(IoError::last_os_error());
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
        return Err(IoError::last_os_error());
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
        let handler_ptr = (fallback_signal_handler as *const ()).cast::<c_void>();
        // SAFETY: `fallback_signal_handler` is `extern "C"` and strictly
        // async-signal-safe.
        let prev = unsafe { signal(signum, handler_ptr) };
        if prev.addr() == usize::MAX {
            return Err(IoError::last_os_error());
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
        drop(state);
        return Err(err);
    }
    drop(state);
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
