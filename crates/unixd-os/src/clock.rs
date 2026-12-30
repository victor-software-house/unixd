//! Millisecond clocks for production wall time and deterministic tests.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Current time in milliseconds since the Unix epoch.
pub trait Clock: Send + Sync {
    /// Returns milliseconds elapsed since the Unix epoch.
    fn now_ms(&self) -> u64;
}

impl<C: Clock + ?Sized> Clock for &C {
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
}

impl<C: Clock + ?Sized> Clock for Box<C> {
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
}

/// Real system clock backed by [`SystemTime::now`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, duration_to_millis)
    }
}

/// Deterministic, thread-safe test clock advanced explicitly by callers.
#[derive(Debug, Default)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    /// Creates a manual clock starting at `initial_ms` milliseconds since the
    /// Unix epoch.
    #[must_use]
    pub const fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    /// Advances the clock by `duration`, saturating at [`u64::MAX`].
    pub fn advance(&self, duration: Duration) {
        self.advance_ms(duration_to_millis(duration));
    }

    /// Advances the clock by `delta_ms` milliseconds, saturating at
    /// [`u64::MAX`].
    pub fn advance_ms(&self, delta_ms: u64) {
        let _ = self
            .now_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(delta_ms))
            });
    }

    /// Sets the clock to an exact millisecond timestamp.
    pub fn set_ms(&self, timestamp_ms: u64) {
        self.now_ms.store(timestamp_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// Converts a [`Duration`] to milliseconds, saturating at [`u64::MAX`].
#[must_use]
pub fn duration_to_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Converts a millisecond Unix timestamp to a [`SystemTime`].
#[must_use]
pub fn system_time_from_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}
