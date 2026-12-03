//! Unified shutdown handle shared by sync `poll` servers and async Tokio
//! servers, with RAII waker registration that never leaks closed handles and
//! never runs callbacks while holding a mutex.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt, mem};

type WakeCallback = Box<dyn Fn() + Send + Sync>;

enum Waker {
    Pipe(UnixStream),
    Callback(WakeCallback),
}

impl Waker {
    fn wake(self) {
        match self {
            Self::Pipe(mut stream) => {
                let _ = stream.write(&[1_u8]);
            }
            Self::Callback(cb) => cb(),
        }
    }
}

struct ShutdownInner {
    requested: AtomicBool,
    next_id: AtomicU64,
    wakers: Mutex<BTreeMap<u64, Waker>>,
}

/// RAII registration guard returned by [`Shutdown::register_pipe`] and
/// [`Shutdown::register_callback`]. Dropping it unregisters the waker so
/// stopped servers never leak handles.
pub struct WakeGuard {
    inner: Arc<ShutdownInner>,
    id: Option<u64>,
}

impl fmt::Debug for WakeGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WakeGuard")
            .field("active", &self.id.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let removed = self
                .inner
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            drop(removed);
        }
    }
}

/// Requests a graceful drain from outside or inside a daemon handler.
///
/// Cheaply cloneable and shared across sync (`poll`) and async (`tokio`)
/// servers alike.
#[derive(Clone)]
pub struct Shutdown {
    inner: Arc<ShutdownInner>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Shutdown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shutdown")
            .field("requested", &self.is_requested())
            .finish()
    }
}

impl Shutdown {
    /// Creates an untriggered shutdown handle.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ShutdownInner {
                requested: AtomicBool::new(false),
                next_id: AtomicU64::new(1),
                wakers: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    /// Signals every attached server to begin draining immediately.
    ///
    /// Drains registered wakers out of the internal map before firing them so
    /// no user callback ever runs under the mutex.
    pub fn request(&self) {
        self.inner.requested.store(true, Ordering::Release);
        let pending = {
            let mut wakers = self
                .inner
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            mem::take(&mut *wakers)
        };
        for (_, waker) in pending {
            waker.wake();
        }
    }

    /// Returns whether shutdown has been requested.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.inner.requested.load(Ordering::Acquire)
    }

    /// Registers a non-blocking wake stream that receives one byte as soon as
    /// [`Self::request`] fires (or immediately if already requested).
    ///
    /// Drop the returned [`WakeGuard`] when the server exits to release the
    /// handle.
    #[must_use]
    pub fn register_pipe(&self, waker: UnixStream) -> WakeGuard {
        self.register(Waker::Pipe(waker))
    }

    /// Registers a wake callback invoked once when [`Self::request`] fires (or
    /// immediately if already requested).
    ///
    /// Drop the returned [`WakeGuard`] when the server exits to unregister it.
    #[must_use]
    pub fn register_callback(&self, cb: impl Fn() + Send + Sync + 'static) -> WakeGuard {
        self.register(Waker::Callback(Box::new(cb)))
    }

    fn register(&self, waker: Waker) -> WakeGuard {
        if self.is_requested() {
            waker.wake();
            return WakeGuard {
                inner: Arc::clone(&self.inner),
                id: None,
            };
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let fire_now = {
            let mut wakers = self
                .inner
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.is_requested() {
                Some(waker)
            } else {
                wakers.insert(id, waker);
                None
            }
        };
        fire_now.map_or_else(
            || WakeGuard {
                inner: Arc::clone(&self.inner),
                id: Some(id),
            },
            |waker| {
                waker.wake();
                WakeGuard {
                    inner: Arc::clone(&self.inner),
                    id: None,
                }
            },
        )
    }
}
