//! Socket deadline, shutdown wakeup, idle-wait, and `EINTR`-safe I/O helpers
//! shared across HTTP servers, the loopback router, token export, and the
//! stdio bridge.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use unixd_os::events::{Interest, Poller, Token};
use unixd_os::shutdown::{Shutdown, WakeGuard};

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

/// Computes how long a serve loop should wait before idle shutdown fires when
/// zero connections are in flight.
pub(crate) fn compute_idle_wait(
    idle: Duration,
    last_activity: Instant,
    in_flight: &AtomicUsize,
) -> Option<Duration> {
    if idle.is_zero() || in_flight.load(Ordering::Acquire) > 0 {
        return None;
    }
    let elapsed = last_activity.elapsed();
    if elapsed >= idle {
        Some(Duration::ZERO)
    } else {
        Some(idle - elapsed)
    }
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
            Ok(written) => buf = &buf[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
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
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(HttpError::from_io(error)),
        }
    }
}

/// Reads at least one chunk into `buf`, retrying `EINTR`.
pub(crate) fn read_some_retry<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, HttpError> {
    loop {
        match reader.read(buf) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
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
