//! Zero-downtime dual-slot (`slot-a` / `slot-b`) upgrade handoff with atomic
//! symlink `rename(2)`, graceful drain, and slot retirement.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{fs, io, process, thread};

use crate::InstallError;

static SWAP_SEQ: AtomicU64 = AtomicU64::new(0);

/// One of the two alternating service slots used during zero-downtime upgrades.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// Primary slot (`slot-a`).
    A,
    /// Alternate slot (`slot-b`).
    B,
}

impl Slot {
    /// Returns the opposite slot (`A` → `B`, `B` → `A`).
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// Stable slot identifier used in socket filenames and service labels.
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::A => "slot-a",
            Self::B => "slot-b",
        }
    }

    /// Infers which [`Slot`] a socket path or symlink target belongs to.
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        if name.contains("slot-a") {
            Some(Self::A)
        } else if name.contains("slot-b") {
            Some(Self::B)
        } else {
            None
        }
    }
}

/// Timing settings for [`upgrade_handoff`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffOptions {
    /// Maximum time to wait for the outgoing slot to finish in-flight work
    /// before retiring it.
    pub drain_timeout: Duration,
    /// Polling cadence while waiting for [`SlotController::is_drained`].
    pub poll_interval: Duration,
}

impl Default for HandoffOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoffOptions {
    /// Default handoff timings: 30-second drain window polled every 50 ms.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            drain_timeout: Duration::from_secs(30),
            poll_interval: Duration::from_millis(50),
        }
    }

    /// Overrides the maximum wait for the outgoing slot to drain.
    #[must_use]
    pub const fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Overrides the drain status polling interval.
    #[must_use]
    pub const fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }
}

/// Summary returned by [`upgrade_handoff`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffOutcome {
    /// Slot that was active before the swap, if any.
    pub previous_slot: Option<Slot>,
    /// Newly active slot serving connections through `symlink_path`.
    pub active_slot: Slot,
    /// Socket path that `symlink_path` now points to.
    pub active_socket: PathBuf,
    /// Stable client-facing socket symlink path.
    pub symlink_path: PathBuf,
    /// `true` if there was no previous slot or the previous slot reported
    /// drained before `drain_timeout` expired.
    pub drained_cleanly: bool,
}

/// Lifecycle hooks invoked by [`upgrade_handoff`] to bring up the incoming slot
/// and drain/retire the outgoing slot.
pub trait SlotController {
    /// Installs and starts `slot`, returning the path of its ready listening
    /// Unix socket.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError`] if starting the incoming slot fails.
    fn prepare_and_start(&mut self, slot: Slot) -> Result<PathBuf, InstallError>;

    /// Signals `slot` to stop accepting new connections and finish in-flight
    /// requests.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError`] if signaling the outgoing slot fails.
    fn request_drain(&mut self, slot: Slot) -> Result<(), InstallError>;

    /// Returns `true` once `slot` has finished all in-flight work.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError`] if querying drain status fails.
    fn is_drained(&mut self, slot: Slot) -> Result<bool, InstallError>;

    /// Unloads and cleans up `slot` after draining or timing out.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError`] if retiring the outgoing slot fails.
    fn retire(&mut self, slot: Slot) -> Result<(), InstallError>;
}

/// Returns which [`Slot`] the active socket symlink currently targets, or
/// `Ok(None)` if `symlink_path` does not exist yet.
///
/// # Errors
///
/// Returns an OS I/O error if `symlink_path` exists but cannot be read as a
/// symbolic link.
pub fn active_slot(symlink_path: &Path) -> io::Result<Option<Slot>> {
    match fs::read_link(symlink_path) {
        Ok(target) => Ok(Slot::from_path(&target)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Atomically creates or replaces `link_path` so it points to `target` using a
/// sibling temporary symlink and POSIX `rename(2)`.
///
/// Clients connecting to `link_path` concurrently never observe a missing
/// socket path between the old target and the new target.
///
/// # Errors
///
/// Returns an OS I/O error if `link_path` has no parent directory or creating /
/// renaming the temporary symlink fails.
pub fn atomic_swap_symlink(link_path: &Path, target: &Path) -> io::Result<()> {
    let parent = link_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlink path has no parent directory",
        )
    })?;
    let seq = SWAP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_link = parent.join(format!(".unixd-swap-{}-{seq}", process::id()));
    let _ = fs::remove_file(&temp_link);
    symlink(target, &temp_link)?;
    if let Err(error) = fs::rename(&temp_link, link_path) {
        let _ = fs::remove_file(&temp_link);
        return Err(error);
    }
    Ok(())
}

/// Executes a zero-downtime dual-slot upgrade:
///
/// 1. Inspects `symlink_path` to choose the inactive alternate slot (`slot-a`
///    if absent, otherwise the opposite slot).
/// 2. Installs and starts the incoming slot via
///    [`SlotController::prepare_and_start`].
/// 3. Atomically replaces `symlink_path` via [`atomic_swap_symlink`]
///    (`rename(2)`).
/// 4. If a previous slot was active, signals it to drain, polls until drained
///    or `options.drain_timeout` elapses, and retires it.
///
/// # Errors
///
/// Returns [`InstallError`] if inspecting the symlink, starting the incoming
/// slot, swapping the symlink, or draining/retiring the previous slot fails.
pub fn upgrade_handoff(
    symlink_path: &Path,
    controller: &mut impl SlotController,
    options: &HandoffOptions,
) -> Result<HandoffOutcome, InstallError> {
    let previous_slot = active_slot(symlink_path)?;
    let next_slot = previous_slot.map_or(Slot::A, Slot::other);
    let active_socket = controller.prepare_and_start(next_slot)?;
    atomic_swap_symlink(symlink_path, &active_socket)?;

    let mut drained_cleanly = true;
    if let Some(old_slot) = previous_slot {
        controller.request_drain(old_slot)?;
        drained_cleanly = wait_for_drain(controller, old_slot, options)?;
        controller.retire(old_slot)?;
    }

    Ok(HandoffOutcome {
        previous_slot,
        active_slot: next_slot,
        active_socket,
        symlink_path: symlink_path.to_path_buf(),
        drained_cleanly,
    })
}

fn wait_for_drain(
    controller: &mut impl SlotController,
    slot: Slot,
    options: &HandoffOptions,
) -> Result<bool, InstallError> {
    let deadline = Instant::now() + options.drain_timeout;
    let poll_step = options.poll_interval.max(Duration::from_millis(1));
    loop {
        if controller.is_drained(slot)? {
            return Ok(true);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        if remaining.is_zero() {
            return Ok(false);
        }
        thread::sleep(poll_step.min(remaining));
    }
}
