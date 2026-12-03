//! Process hardening: disabling core dumps, raising `RLIMIT_NOFILE`, and
//! detaching a daemon into its own session.

use std::{env, io};

use rustix::io::Errno;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit, setsid};

/// Disables core dumps (`RLIMIT_CORE = 0`) and, on Linux, marks the process
/// non-dumpable (`PR_SET_DUMPABLE = 0`) so same-UID processes cannot attach a
/// debugger or inspect secrets in memory.
///
/// # Errors
///
/// Returns an OS I/O error if the kernel refuses the resource limit or prctl
/// change.
pub fn harden_process() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};

    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )?;
    #[cfg(target_os = "linux")]
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    Ok(())
}

/// Raises the soft open-file-descriptor limit (`RLIMIT_NOFILE`) and returns
/// the resulting soft limit.
///
/// On macOS the default soft limit is 256 and the kernel rejects
/// `RLIM_INFINITY`, so this queries `kern.maxfilesperproc` and clamps the
/// target to the smaller of the hard limit and `kern.maxfilesperproc`.
///
/// # Errors
///
/// Returns an OS I/O error if `setrlimit` fails.
pub fn raise_nofile_limit() -> io::Result<u64> {
    let limits = getrlimit(Resource::Nofile);
    let current = limits.current.unwrap_or(0);
    let target = desired_nofile_limit(current, limits.maximum);
    if target > current {
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(target),
                maximum: limits.maximum,
            },
        )?;
        Ok(target)
    } else {
        Ok(current)
    }
}

#[cfg(target_os = "macos")]
fn desired_nofile_limit(current: u64, maximum: Option<u64>) -> u64 {
    const FALLBACK_MAXFILESPERPROC: u64 = 10_240;
    let kernel_cap = macos_maxfilesperproc().unwrap_or(FALLBACK_MAXFILESPERPROC);
    maximum
        .map_or(kernel_cap, |hard| hard.min(kernel_cap))
        .max(current)
}

#[cfg(not(target_os = "macos"))]
fn desired_nofile_limit(current: u64, maximum: Option<u64>) -> u64 {
    maximum.unwrap_or(current).max(current)
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes kern.maxfilesperproc only via sysctlbyname(3)"
)]
fn macos_maxfilesperproc() -> Option<u64> {
    use std::ffi::{c_char, c_int, c_void};
    use std::mem::size_of;
    use std::ptr;

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }

    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY: `c"kern.maxfilesperproc"` is NUL-terminated static storage,
    // `value` has `len` writable bytes, and `newp` is null for a read-only
    // sysctl query.
    let rc = unsafe {
        sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut value).cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0)
        .then(|| u64::try_from(value).ok())
        .flatten()
}

/// Moves the daemon into its own session (`setsid`) so closing the launching
/// terminal sends no `SIGHUP`, and changes working directory to `/` so
/// deleting the launching directory never strands the process.
///
/// # Errors
///
/// Returns an OS I/O error if `setsid` (other than `EPERM` when already a
/// session leader) or `chdir("/")` fails.
pub fn detach_session() -> io::Result<()> {
    match setsid() {
        Ok(_) | Err(Errno::PERM) => {}
        Err(error) => return Err(error.into()),
    }
    env::set_current_dir("/")
}
