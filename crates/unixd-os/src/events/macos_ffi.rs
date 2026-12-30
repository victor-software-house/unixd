//! Raw macOS `kqueue(2)` / `kevent64(2)` and `signal(3)` FFI wrappers.

use std::{
    ffi::{c_int, c_long, c_uint, c_void},
    io::{self, Error as IoError, ErrorKind},
    os::fd::{FromRawFd, OwnedFd, RawFd},
    ptr,
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

pub(super) const EVFILT_READ: i16 = -1;
pub(super) const EVFILT_WRITE: i16 = -2;
pub(super) const EVFILT_VNODE: i16 = -4;
pub(super) const EVFILT_PROC: i16 = -5;
pub(super) const EVFILT_SIGNAL: i16 = -6;
pub(super) const EVFILT_VM: i16 = -12;
pub(super) const EVFILT_MEMORYSTATUS: i16 = -14;

pub(super) const EV_ADD: u16 = 0x0001;
pub(super) const EV_DELETE: u16 = 0x0002;
pub(super) const EV_ENABLE: u16 = 0x0004;
pub(super) const EV_ONESHOT: u16 = 0x0010;
pub(super) const EV_CLEAR: u16 = 0x0020;
pub(super) const EV_ERROR: u16 = 0x4000;
pub(super) const EV_EOF: u16 = 0x8000;

const NOTE_DELETE: u32 = 0x0000_0001;
const NOTE_WRITE: u32 = 0x0000_0002;
const NOTE_EXTEND: u32 = 0x0000_0004;
const NOTE_ATTRIB: u32 = 0x0000_0008;
const NOTE_LINK: u32 = 0x0000_0010;
const NOTE_RENAME: u32 = 0x0000_0020;
const NOTE_REVOKE: u32 = 0x0000_0040;
pub(super) const VNODE_FLAGS: u32 =
    NOTE_DELETE | NOTE_WRITE | NOTE_EXTEND | NOTE_ATTRIB | NOTE_LINK | NOTE_RENAME | NOTE_REVOKE;

pub(super) const NOTE_EXIT: u32 = 0x8000_0000;
pub(super) const NOTE_VM_PRESSURE: u32 = 0x8000_0000;
pub(super) const NOTE_MEMORYSTATUS_PRESSURE_WARN: u32 = 0x0000_0010;
pub(super) const NOTE_MEMORYSTATUS_PRESSURE_CRITICAL: u32 = 0x0000_0020;

pub(super) const O_EVTONLY_BITS: u32 = 0x0000_8000;

pub(super) const SIGINT_NUM: c_int = 2;
pub(super) const SIGTERM_NUM: c_int = 15;
const SIG_IGN_ADDR: usize = 1;
pub(super) const BIT_INT: u8 = 0b01;
pub(super) const BIT_TERM: u8 = 0b10;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Kevent64 {
    pub(super) ident: u64,
    pub(super) filter: i16,
    pub(super) flags: u16,
    pub(super) fflags: u32,
    pub(super) data: i64,
    pub(super) udata: u64,
    pub(super) ext: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: c_long,
}

#[expect(
    unsafe_code,
    reason = "C FFI declarations for macOS kqueue, kevent64, and signal syscalls"
)]
unsafe extern "C" {
    fn kqueue() -> c_int;
    fn kevent64(
        kq: c_int,
        changelist: *const Kevent64,
        nchanges: c_int,
        eventlist: *mut Kevent64,
        nevents: c_int,
        flags: c_uint,
        timeout: *const Timespec,
    ) -> c_int;
    fn signal(signum: c_int, handler: *const c_void) -> *const c_void;
}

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

pub(super) const fn kevent_entry(
    ident: u64,
    filter: i16,
    flags: u16,
    filter_flags: u32,
    udata: u64,
) -> Kevent64 {
    Kevent64 {
        ident,
        filter,
        flags,
        fflags: filter_flags,
        data: 0,
        udata,
        ext: [0, 0],
    }
}

#[expect(
    unsafe_code,
    reason = "creating a macOS kqueue(2) descriptor requires libSystem's kqueue() syscall"
)]
pub(super) fn create_kqueue() -> io::Result<OwnedFd> {
    // SAFETY: `kqueue()` takes no arguments and returns a new fd or `-1`.
    let raw = unsafe { kqueue() };
    if raw < 0 {
        return Err(IoError::last_os_error());
    }
    // SAFETY: `kqueue()` returned a freshly allocated, exclusively owned fd.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[expect(
    unsafe_code,
    reason = "registering kqueue filters requires libSystem's kevent64() syscall"
)]
pub(super) fn submit_changes(kq: RawFd, changes: &[Kevent64]) -> io::Result<()> {
    let Ok(nchanges) = c_int::try_from(changes.len()) else {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            "changelist too large",
        ));
    };
    // SAFETY: `changes` points to `nchanges` initialized `Kevent64` entries and
    // `eventlist` is null with `nevents = 0`.
    let rc = unsafe {
        kevent64(
            kq,
            changes.as_ptr(),
            nchanges,
            ptr::null_mut(),
            0,
            0,
            ptr::null(),
        )
    };
    if rc < 0 {
        return Err(IoError::last_os_error());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "waiting for kqueue events requires libSystem's kevent64() syscall"
)]
pub(super) fn wait_kevents(
    kq: RawFd,
    event_buf: &mut [Kevent64],
    timeout: Option<Duration>,
) -> io::Result<usize> {
    let Ok(nevents) = c_int::try_from(event_buf.len()) else {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            "event buffer too large",
        ));
    };
    let ts = timeout.map(|dur| Timespec {
        tv_sec: i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: c_long::from(dur.subsec_nanos()),
    });
    let ts_ptr = ts.as_ref().map_or(ptr::null(), ptr::from_ref);
    // SAFETY: `event_buf` has `nevents` writable `Kevent64` slots and `ts_ptr`
    // is either null or points to a live `Timespec` on the stack.
    let rc = unsafe {
        kevent64(
            kq,
            ptr::null(),
            0,
            event_buf.as_mut_ptr(),
            nevents,
            0,
            ts_ptr,
        )
    };
    if rc < 0 {
        let err = IoError::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(err);
    }
    Ok(usize::try_from(rc).unwrap_or(0))
}

/// Empty handler installed on macOS while `EVFILT_SIGNAL` watches `SIGINT` or
/// `SIGTERM`. Unlike `SIG_IGN`, a caught handler is reset to `SIG_DFL` by the
/// kernel across `execve`, so spawned children never inherit ignored signals,
/// while `EVFILT_SIGNAL` still delivers every signal to `kqueue`.
extern "C" fn noop_signal_handler(_sig: c_int) {}

#[expect(
    unsafe_code,
    clippy::as_conversions,
    reason = "EVFILT_SIGNAL installs a no-op POSIX signal handler so default termination does not precede kqueue delivery and execve resets children to SIG_DFL"
)]
fn install_one_ignore(signum: c_int, slot: &mut SignalSlot) -> io::Result<()> {
    if slot.count == 0 {
        let handler = (noop_signal_handler as *const ()).cast::<c_void>();
        // SAFETY: `noop_signal_handler` is `extern "C"`, async-signal-safe, and
        // reset on `execve`.
        let prev = unsafe { signal(signum, handler) };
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
fn uninstall_one_ignore(signum: c_int, slot: &mut SignalSlot) {
    if slot.count == 0 {
        return;
    }
    slot.count -= 1;
    if slot.count == 0 {
        // Discard any signal still queued for `noop_signal_handler` before
        // restoring the previous disposition (for example `SIG_DFL`).
        let sig_ign = ptr::without_provenance::<c_void>(SIG_IGN_ADDR);
        // SAFETY: `SIG_IGN` (1) is a valid POSIX signal disposition constant.
        let _ = unsafe { signal(signum, sig_ign) };
        let prev = ptr::without_provenance::<c_void>(slot.previous);
        // SAFETY: `prev` is the exact opaque handler pointer returned by
        // `signal()`.
        let _ = unsafe { signal(signum, prev) };
    }
}

pub(super) fn install_global_signal_ignores(added_bits: u8) -> io::Result<()> {
    let lock = GLOBAL_SIGNALS.get_or_init(|| Mutex::new(GlobalSignalState::default()));
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if (added_bits & BIT_INT) != 0 {
        install_one_ignore(SIGINT_NUM, &mut state.int)?;
    }
    if (added_bits & BIT_TERM) != 0
        && let Err(err) = install_one_ignore(SIGTERM_NUM, &mut state.term)
    {
        if (added_bits & BIT_INT) != 0 {
            uninstall_one_ignore(SIGINT_NUM, &mut state.int);
        }
        drop(state);
        return Err(err);
    }
    drop(state);
    Ok(())
}

pub(super) fn uninstall_global_signal_ignores(bits: u8) {
    let Some(lock) = GLOBAL_SIGNALS.get() else {
        return;
    };
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if (bits & BIT_INT) != 0 {
        uninstall_one_ignore(SIGINT_NUM, &mut state.int);
    }
    if (bits & BIT_TERM) != 0 {
        uninstall_one_ignore(SIGTERM_NUM, &mut state.term);
    }
}
