//! Stateless stdio-to-UDS MCP bridge translating newline-delimited JSON-RPC
//! frames on `stdin`/`stdout` into Streamable HTTP/1.1 + SSE requests over a
//! shared tool daemon's private `0600` Unix socket.

mod forward;

use std::{
    error::Error,
    fmt,
    io::{self, BufRead, Write},
    mem::DropGuard,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::Builder as ThreadBuilder,
    time::{Duration, Instant},
};

use forward::{close_session_best_effort, forward_one};
use memchr::memchr;

use crate::{http::HttpError, limits::HttpLimits};

/// Default maximum in-flight JSON-RPC requests bridged concurrently per stdio
/// session.
pub const DEFAULT_BRIDGE_MAX_IN_FLIGHT: usize = 16;

/// Configuration for [`stdio_bridge`] and [`run_stdio_bridge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeConfig {
    /// Private `0600` Unix socket path of the shared tool MCP daemon.
    pub socket_path: PathBuf,
    /// HTTP caps and timeouts (including [`HttpLimits::drain_timeout`],
    /// defaulting to `10 s` on `stdin` EOF).
    pub limits: HttpLimits,
    /// Connect timeout per request to `socket_path` (defaults to `5 s`).
    pub connect_timeout: Duration,
    /// Maximum concurrent in-flight JSON-RPC requests (`1` preserves strict
    /// serial order; defaults to `16`).
    pub max_in_flight: usize,
}

impl BridgeConfig {
    /// Defaults targeting `socket_path` with [`HttpLimits::default`], `5 s`
    /// connect timeout, and `16` max in-flight requests.
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            limits: HttpLimits::default(),
            connect_timeout: Duration::from_secs(5),
            max_in_flight: DEFAULT_BRIDGE_MAX_IN_FLIGHT,
        }
    }

    /// Overrides [`HttpLimits`] (including `drain_timeout`).
    #[must_use]
    pub const fn with_limits(mut self, limits: HttpLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Overrides the socket connect timeout (`Duration::ZERO` disables).
    #[must_use]
    pub const fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Overrides the maximum concurrent in-flight bridged requests (clamped to
    /// at least `1`).
    #[must_use]
    pub const fn with_max_in_flight(mut self, max: usize) -> Self {
        self.max_in_flight = if max == 0 { 1 } else { max };
        self
    }
}

/// Why bridging stdio MCP frames to the tool daemon failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum BridgeError {
    /// Input JSON-RPC line exceeded [`HttpLimits::max_body_bytes`].
    LineTooLarge,
    /// Connected socket peer UID was not trusted.
    UntrustedDaemon,
    /// Tool daemon rejected the request with a non-2xx HTTP status.
    DaemonStatus {
        /// HTTP status code returned by the tool daemon.
        status: u16,
        /// Short plain-text reason returned by the daemon.
        detail: String,
    },
    /// HTTP or SSE framing error communicating with the daemon.
    Http(HttpError),
    /// Underlying OS I/O error reading `stdin`, writing `stdout`, or connecting
    /// to the daemon socket.
    Io(io::Error),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLarge => f.write_str("stdio MCP line exceeds configured byte limit"),
            Self::UntrustedDaemon => f.write_str("tool daemon socket peer is not trusted"),
            Self::DaemonStatus { status, detail } => {
                write!(f, "tool daemon returned HTTP {status}: {detail}")
            }
            Self::Http(error) => write!(f, "MCP HTTP transport failed: {error}"),
            Self::Io(error) => write!(f, "stdio bridge I/O failed: {error}"),
        }
    }
}

impl Error for BridgeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::LineTooLarge
            | Self::UntrustedDaemon
            | Self::DaemonStatus {
                status: _,
                detail: _,
            } => None,
        }
    }
}

impl From<io::Error> for BridgeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<HttpError> for BridgeError {
    fn from(error: HttpError) -> Self {
        Self::Http(error)
    }
}

/// Runs the stateless stdio-to-UDS MCP bridge over process `stdin` and
/// `stdout`.
///
/// On `stdin` EOF, waits for pending in-flight responses to flush to `stdout`
/// up to [`HttpLimits::drain_timeout`], sends a best-effort `DELETE` to free
/// the client's MCP session, and returns `Ok(())` without stopping the shared
/// daemon.
///
/// # Errors
///
/// Returns [`BridgeError`] if reading `stdin`, connecting to the daemon, or
/// writing `stdout` fails.
pub fn stdio_bridge(config: &BridgeConfig) -> Result<(), BridgeError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_bridge(config, stdin.lock(), stdout)
}

/// Runs the stateless stdio-to-UDS MCP bridge over caller-supplied `reader` and
/// `writer`.
///
/// Multiple concurrent callers can bridge independent stdio sessions to the
/// same shared tool daemon PID. On `reader` EOF, pending in-flight daemon
/// responses flush to `writer` bounded by [`HttpLimits::drain_timeout`], and a
/// best-effort `DELETE` frees the session before returning `Ok(())`.
///
/// # Errors
///
/// Returns [`BridgeError`] on oversized input line, untrusted daemon peer,
/// non-2xx daemon reply, HTTP framing error, or I/O failure.
pub fn run_stdio_bridge<R, W>(
    config: &BridgeConfig,
    mut reader: R,
    writer: W,
) -> Result<(), BridgeError>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let shared = Arc::new(BridgeShared {
        config: config.clone(),
        writer: Mutex::new(writer),
        session_id: RwLock::new(None),
        init_payload: RwLock::new(None),
        reinit_mu: Mutex::new(()),
        closing: AtomicBool::new(false),
        in_flight: AtomicUsize::new(0),
        state_mu: Mutex::new(()),
        state_cv: Condvar::new(),
        first_error: Mutex::new(None),
    });

    let mut line = Vec::with_capacity(4096);
    #[cfg(feature = "tracing")]
    tracing::debug!("unixd_mcp.stdio_bridge.started");
    loop {
        line.clear();
        let read = read_bounded_line(&mut reader, &mut line, config.limits.max_body_bytes)?;
        if read == 0 {
            break;
        }
        let trimmed = trim_ascii_whitespace(&line);
        if trimmed.is_empty() {
            continue;
        }

        // Execute the first request (typically `initialize`) synchronously so
        // `Mcp-Session-Id` is captured before pipelining subsequent requests.
        let has_session = shared
            .session_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if !has_session || config.max_in_flight <= 1 {
            if let Err(error) = forward_one(&shared, trimmed) {
                shared.wait_drained(config.limits.drain_timeout);
                close_session_best_effort(&shared);
                return Err(error);
            }
            continue;
        }

        shared.acquire_slot();
        let state = Arc::clone(&shared);
        let payload = trimmed.to_vec();
        if ThreadBuilder::new()
            .name("unixd-mcp-brg".to_owned())
            .spawn(move || {
                let _release = DropGuard::new(Arc::clone(&state), |s| s.release_slot());
                if let Err(error) = forward_one(&state, &payload) {
                    let mut slot = state
                        .first_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(error);
                    }
                }
            })
            .is_err()
        {
            shared.release_slot();
            if let Err(error) = forward_one(&shared, trimmed) {
                shared.wait_drained(config.limits.drain_timeout);
                close_session_best_effort(&shared);
                return Err(error);
            }
        }
    }

    shared.wait_drained(config.limits.drain_timeout);
    close_session_best_effort(&shared);
    let first_error = shared
        .first_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(())
}

pub(super) struct BridgeShared<W: Write + Send + 'static> {
    pub(super) config: BridgeConfig,
    writer: Mutex<W>,
    pub(super) session_id: RwLock<Option<String>>,
    pub(super) init_payload: RwLock<Option<Vec<u8>>>,
    pub(super) reinit_mu: Mutex<()>,
    pub(super) closing: AtomicBool,
    in_flight: AtomicUsize,
    state_mu: Mutex<()>,
    state_cv: Condvar,
    first_error: Mutex<Option<BridgeError>>,
}

impl<W: Write + Send + 'static> BridgeShared<W> {
    fn acquire_slot(&self) {
        let cap = self.config.max_in_flight.max(1);
        let mut guard = self.state_mu.lock().unwrap_or_else(PoisonError::into_inner);
        while self.in_flight.load(Ordering::Acquire) >= cap {
            guard = self
                .state_cv
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        drop(guard);
    }

    fn release_slot(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        let _guard = self.state_mu.lock().unwrap_or_else(PoisonError::into_inner);
        self.state_cv.notify_all();
    }

    fn wait_drained(&self, timeout: Duration) {
        if timeout.is_zero() || self.in_flight.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.state_mu.lock().unwrap_or_else(PoisonError::into_inner);
        while self.in_flight.load(Ordering::Acquire) > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self
                .state_cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        drop(guard);
    }

    pub(super) fn write_json_line(&self, line: &[u8]) -> Result<(), BridgeError> {
        let trimmed = trim_ascii_whitespace(line);
        if trimmed.is_empty() {
            return Ok(());
        }
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        writer.write_all(trimmed)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        drop(writer);
        Ok(())
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, BridgeError> {
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let (consume, done) =
            memchr(b'\n', available).map_or((available.len(), false), |pos| (pos + 1, true));
        if max_bytes > 0 && total.saturating_add(consume) > max_bytes {
            return Err(BridgeError::LineTooLarge);
        }
        if let Some(chunk) = available.get(..consume) {
            out.extend_from_slice(chunk);
        }
        reader.consume(consume);
        total = total.saturating_add(consume);
        if done {
            break;
        }
    }
    Ok(total)
}

fn trim_ascii_whitespace(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}
