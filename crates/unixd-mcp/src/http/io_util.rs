//! Socket deadline, shutdown wakeup, idle-wait, and `EINTR`-safe I/O helpers
//! shared across HTTP servers, the loopback router, token export, and the
//! stdio bridge.

use std::{
    io::{self, ErrorKind, Read, Write},
    net::TcpStream,
    os::{fd::AsFd as _, unix::net::UnixStream},
    sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use unixd_os::{
    events::{Interest, Poller, Token},
    shutdown::{Shutdown, WakeGuard},
};

use super::HttpError;

/// Stream abstraction allowing phase-deadline updates on both Unix and TCP
/// sockets while keeping unit tests over in-memory buffers zero-overhead.
pub(crate) trait DeadlineStream: Read + Write {
    fn set_read_deadline(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_deadline(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl DeadlineStream for UnixStream {
    fn set_read_deadline(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }

    fn set_write_deadline(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_write_timeout(timeout)
    }
}

impl DeadlineStream for TcpStream {
    fn set_read_deadline(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }

    fn set_write_deadline(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_write_timeout(timeout)
    }
}

/// Keeps the registered shutdown wake pipe and [`WakeGuard`] alive for the
/// lifetime of a [`Poller`] serve loop.
pub(crate) struct ShutdownWatcher {
    _wake_rx: UnixStream,
    _guard: WakeGuard,
}

/// Attaches a non-blocking pipe registered with `shutdown` to `poller` under
/// `token`.
pub(crate) fn attach_shutdown_poller(
    poller: &mut Poller,
    shutdown: &Shutdown,
    token: Token,
) -> io::Result<ShutdownWatcher> {
    let (wake_rx, wake_tx) = UnixStream::pair()?;
    wake_rx.set_nonblocking(true)?;
    wake_tx.set_nonblocking(true)?;
    let guard = shutdown.register_pipe(wake_tx);
    poller.register(wake_rx.as_fd(), token, Interest::READ)?;
    Ok(ShutdownWatcher {
        _wake_rx: wake_rx,
        _guard: guard,
    })
}

/// Tracks in-flight requests, supports bounded drain on shutdown, and wakes a
/// [`Poller`] serve loop whenever the active count drops from `1` to `0` so
/// [`compute_idle_wait`] arms `idle_timeout` promptly instead of blocking.
pub(crate) struct ActiveRequests {
    in_flight: AtomicUsize,
    drain_mu: Mutex<()>,
    drain_cv: Condvar,
    wake_tx: UnixStream,
}

impl ActiveRequests {
    /// Tries to admit one request under `cap` (`0` means unbounded).
    pub(crate) fn enter(&self, cap: usize) -> bool {
        loop {
            let current = self.in_flight.load(Ordering::Acquire);
            if cap > 0 && current >= cap {
                return false;
            }
            if self
                .in_flight
                .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// Releases one in-flight request, waking both the [`Poller`] loop and any
    /// caller blocked in [`Self::wait_drained`] when the last request finishes.
    pub(crate) fn leave(&self) {
        let prev = self.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let mut writer = &self.wake_tx;
            while let Err(error) = writer.write(&[1_u8]) {
                if error.kind() != ErrorKind::Interrupted {
                    break;
                }
            }
            let _guard = self.drain_mu.lock().unwrap_or_else(PoisonError::into_inner);
            self.drain_cv.notify_all();
        }
    }

    /// Returns the number of requests currently in flight.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Waits up to `timeout` for all in-flight requests to complete.
    pub(crate) fn wait_drained(&self, timeout: Duration) {
        if timeout.is_zero() || self.in_flight() == 0 {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.drain_mu.lock().unwrap_or_else(PoisonError::into_inner);
        while self.in_flight() > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self
                .drain_cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        drop(guard);
    }
}

/// Keeps the registered drain-wakeup pipe alive for the lifetime of a
/// [`Poller`] serve loop.
pub(crate) struct DrainWatcher {
    wake_rx: UnixStream,
}

impl DrainWatcher {
    /// Drains pending wakeup bytes so the next [`Poller::wait`] blocks until a
    /// future `1 -> 0` transition signals idle readiness.
    pub(crate) fn drain(&mut self) {
        let mut buf = [0_u8; 64];
        loop {
            match self.wake_rx.read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }
}

/// Creates a shared [`ActiveRequests`] tracker and registers its non-blocking
/// drain-wakeup pipe with `poller` under `token`.
pub(crate) fn attach_active_requests(
    poller: &mut Poller,
    token: Token,
) -> io::Result<(ActiveRequests, DrainWatcher)> {
    let (wake_rx, wake_tx) = UnixStream::pair()?;
    wake_rx.set_nonblocking(true)?;
    wake_tx.set_nonblocking(true)?;
    poller.register(wake_rx.as_fd(), token, Interest::READ)?;
    Ok((
        ActiveRequests {
            in_flight: AtomicUsize::new(0),
            drain_mu: Mutex::new(()),
            drain_cv: Condvar::new(),
            wake_tx,
        },
        DrainWatcher { wake_rx },
    ))
}

/// Computes how long a serve loop should wait before idle shutdown fires when
/// zero connections are in flight.
pub(crate) fn compute_idle_wait(
    idle: Duration,
    last_activity: Instant,
    active: &ActiveRequests,
) -> Option<Duration> {
    if idle.is_zero() || active.in_flight() > 0 {
        return None;
    }
    let elapsed = last_activity.elapsed();
    Some(idle.saturating_sub(elapsed))
}

/// Converts a zero duration into `None` (disabled timeout) and positive
/// durations into `Some(duration)`.
pub(crate) fn non_zero_timeout(duration: Duration) -> Option<Duration> {
    (!duration.is_zero()).then_some(duration)
}

/// Writes `buf` completely to `stream`, refreshing the write timeout before
/// each write call so a slow peer cannot stretch the total deadline across
/// partial writes, and retrying `EINTR`.
pub(crate) fn write_all_with_deadline<S: DeadlineStream>(
    stream: &mut S,
    mut buf: &[u8],
    timeout: Duration,
) -> Result<(), HttpError> {
    let deadline = non_zero_timeout(timeout).map(|span| Instant::now() + span);
    while !buf.is_empty() {
        if let Some(limit) = deadline {
            let remaining = limit
                .checked_duration_since(Instant::now())
                .ok_or(HttpError::Timeout)?;
            if remaining.is_zero() {
                return Err(HttpError::Timeout);
            }
            stream
                .set_write_deadline(Some(remaining))
                .map_err(HttpError::from_io)?;
        }
        match stream.write(buf) {
            Ok(0) => return Err(HttpError::Closed),
            Ok(written) => buf = buf.get(written..).unwrap_or_default(),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
    Ok(())
}

/// Flushes `stream` while retrying `EINTR`.
pub(crate) fn flush_retry<W: Write>(writer: &mut W) -> Result<(), HttpError> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
}

/// Reads at least one chunk into `buf`, retrying `EINTR`.
pub(crate) fn read_some_retry<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, HttpError> {
    loop {
        match reader.read(buf) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
}

/// Applies the remaining read deadline before a socket read, returning
/// [`HttpError::Timeout`] if `deadline` already elapsed.
pub(crate) fn refresh_read_deadline<S: DeadlineStream>(
    stream: &S,
    deadline: Option<Instant>,
) -> Result<(), HttpError> {
    if let Some(limit) = deadline {
        let remaining = limit
            .checked_duration_since(Instant::now())
            .ok_or(HttpError::Timeout)?;
        if remaining.is_zero() {
            return Err(HttpError::Timeout);
        }
        stream
            .set_read_deadline(Some(remaining))
            .map_err(HttpError::from_io)?;
    }
    Ok(())
}
