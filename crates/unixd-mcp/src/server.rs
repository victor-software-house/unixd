//! Local Streamable HTTP/1.1 + Server-Sent Events (SSE) MCP server over
//! private `0600` Unix domain sockets.

mod dispatch;

use std::collections::HashSet;
use std::mem::DropGuard;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, io, thread};

use dispatch::handle_connection;
use serde_json::Value;
use unixd_os::activity::ActivityTransaction;
use unixd_os::events::{Event, EventKind, Interest, Poller, Token};
use unixd_os::identity::{PeerIdentity, PeerPolicy, authorize_peer};
use unixd_os::shutdown::Shutdown;

use crate::http::io_util::{attach_shutdown_poller, compute_idle_wait};
use crate::http::{HttpResponse, SseEvent, write_http_response_timed};
use crate::limits::HttpLimits;

/// HTTP header carrying the MCP session identifier across Streamable HTTP
/// requests.
pub const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";

const LISTENER_TOKEN: Token = Token::new(1);
const SHUTDOWN_TOKEN: Token = Token::new(2);
const PRESSURE_TOKEN: Token = Token::new(3);

/// Reply returned by [`McpHandler::handle_message`] for one JSON-RPC message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum McpReply {
    /// Acknowledge a JSON-RPC notification with HTTP `202 Accepted` and no
    /// response body.
    Accepted,
    /// Return a single JSON-RPC response body with HTTP `200 OK` and
    /// `Content-Type: application/json`.
    Json(Value),
    /// Stream one or more Server-Sent Events with HTTP `200 OK` and
    /// `Content-Type: text/event-stream` (for example progress notifications
    /// followed by the final JSON-RPC response).
    Sse(Vec<SseEvent>),
}

/// Request metadata passed to [`McpHandler::handle_message`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRequestContext {
    /// Active `Mcp-Session-Id` header value, if a session has been established.
    pub session_id: Option<String>,
    /// Verified kernel identity of the connected Unix socket peer.
    pub peer: PeerIdentity,
}

/// Application handler implementing JSON-RPC MCP dispatch behind
/// [`McpUdsServer`].
pub trait McpHandler: Send + Sync + 'static {
    /// Handles one decoded JSON-RPC 2.0 request or notification.
    fn handle_message(&self, message: &Value, context: &McpRequestContext) -> McpReply;

    /// Returns any buffered or initial SSE events when a client opens a `GET`
    /// event stream for `session_id`.
    fn open_event_stream(&self, _session_id: &str) -> Vec<SseEvent> {
        Vec::new()
    }

    /// Invoked when a client explicitly ends `session_id` via HTTP `DELETE`.
    fn on_session_closed(&self, _session_id: &str) {}
}

/// Configuration for [`McpUdsServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Peer authorization policy verified before reading a single byte.
    pub peer_policy: PeerPolicy,
    /// HTTP header/body caps, phase deadlines, idle exit, and drain bounds.
    pub limits: HttpLimits,
    /// Whether macOS `EVFILT_MEMORYSTATUS` pressure notifications trigger
    /// [`unixd_os::memory::reclaim`]. Defaults to `true`.
    pub reclaim_on_pressure: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl McpServerConfig {
    /// Defaults: [`PeerPolicy::SameUid`], [`HttpLimits::default`], and memory
    /// pressure reclamation enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            peer_policy: PeerPolicy::SameUid,
            limits: HttpLimits::default(),
            reclaim_on_pressure: true,
        }
    }

    /// Overrides the Unix socket [`PeerPolicy`].
    #[must_use]
    pub fn with_peer_policy(mut self, policy: PeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    /// Overrides [`HttpLimits`].
    #[must_use]
    pub const fn with_limits(mut self, limits: HttpLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Disables macOS memory-pressure reclamation registration.
    #[must_use]
    pub const fn without_pressure_reclaim(mut self) -> Self {
        self.reclaim_on_pressure = false;
        self
    }
}

/// Zero-Tokio Streamable HTTP/1.1 + SSE MCP server over a private `0600` Unix
/// socket.
pub struct McpUdsServer<H: McpHandler> {
    handler: Arc<H>,
    config: McpServerConfig,
}

impl<H: McpHandler> fmt::Debug for McpUdsServer<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpUdsServer")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

pub(super) struct ServerShared<H: McpHandler> {
    pub(super) handler: Arc<H>,
    pub(super) config: McpServerConfig,
    pub(super) sessions: Mutex<HashSet<String>>,
    in_flight: AtomicUsize,
    drain_mu: Mutex<()>,
    drain_cv: Condvar,
}

impl<H: McpHandler> ServerShared<H> {
    fn enter_request(&self) -> bool {
        let cap = self.config.limits.max_concurrent_connections;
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

    fn leave_request(&self) {
        let prev = self.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _guard = self.drain_mu.lock().unwrap_or_else(PoisonError::into_inner);
            self.drain_cv.notify_all();
        }
    }

    fn wait_drained(&self, timeout: Duration) {
        if timeout.is_zero() || self.in_flight.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.drain_mu.lock().unwrap_or_else(PoisonError::into_inner);
        while self.in_flight.load(Ordering::Acquire) > 0 {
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
    }
}

impl<H: McpHandler> McpUdsServer<H> {
    /// Creates a new Streamable HTTP MCP server wrapping `handler` and
    /// `config`.
    #[must_use]
    pub fn new(handler: H, config: McpServerConfig) -> Self {
        Self {
            handler: Arc::new(handler),
            config,
        }
    }

    /// Serves incoming Streamable HTTP MCP connections on `listener` until
    /// `shutdown` is requested or [`HttpLimits::idle_timeout`] elapses with
    /// zero active requests.
    ///
    /// Every accepted connection checks [`McpServerConfig::peer_policy`] before
    /// reading a single byte and holds an [`ActivityTransaction`] while work is
    /// in flight.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if configuring `listener` or the kernel [`Poller`]
    /// fails.
    pub fn serve(&self, listener: &UnixListener, shutdown: &Shutdown) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        let mut poller = Poller::new()?;
        poller.register(listener.as_fd(), LISTENER_TOKEN, Interest::READ)?;
        let _shutdown_watcher = attach_shutdown_poller(&mut poller, shutdown, SHUTDOWN_TOKEN)?;
        if self.config.reclaim_on_pressure {
            let _ = poller.watch_memory_pressure(PRESSURE_TOKEN);
        }
        #[cfg(feature = "tracing")]
        tracing::debug!("unixd_mcp.uds_server.listening");

        let shared = Arc::new(ServerShared {
            handler: Arc::clone(&self.handler),
            config: self.config.clone(),
            sessions: Mutex::new(HashSet::new()),
            in_flight: AtomicUsize::new(0),
            drain_mu: Mutex::new(()),
            drain_cv: Condvar::new(),
        });

        let mut events: Vec<Event> = Vec::with_capacity(32);
        let mut last_activity = Instant::now();
        let idle = self.config.limits.idle_timeout;

        while !shutdown.is_requested() {
            let wait_for = compute_idle_wait(idle, last_activity, &shared.in_flight);
            if wait_for == Some(Duration::ZERO) {
                break;
            }
            events.clear();
            poller.wait(&mut events, wait_for)?;
            for event in &events {
                if event.token == SHUTDOWN_TOKEN {
                    shared.wait_drained(self.config.limits.drain_timeout);
                    return Ok(());
                }
                if event.token == LISTENER_TOKEN
                    && matches!(event.kind, EventKind::Io(_))
                    && accept_ready(listener, &shared)
                {
                    last_activity = Instant::now();
                }
            }
            if shared.in_flight.load(Ordering::Acquire) > 0 {
                last_activity = Instant::now();
            }
        }

        shared.wait_drained(self.config.limits.drain_timeout);
        Ok(())
    }
}

fn accept_ready<H: McpHandler>(listener: &UnixListener, shared: &Arc<ServerShared<H>>) -> bool {
    let mut accepted_any = false;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                accepted_any = true;
                if authorize_peer(&stream, &shared.config.peer_policy).is_err() {
                    continue;
                }
                if !shared.enter_request() {
                    let mut rejected = stream;
                    let _ = rejected.set_nonblocking(false);
                    let resp = HttpResponse::text(503, "server concurrency limit reached");
                    let _ = write_http_response_timed(
                        &mut rejected,
                        &resp,
                        shared.config.limits.write_timeout,
                    );
                    continue;
                }
                let state = Arc::clone(shared);
                if thread::Builder::new()
                    .name("unixd-mcp-req".to_owned())
                    .spawn(move || {
                        let _activity = ActivityTransaction::begin();
                        let _leave = DropGuard::new(Arc::clone(&state), |s| {
                            s.leave_request();
                        });
                        handle_connection(stream, &state);
                    })
                    .is_err()
                {
                    shared.leave_request();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return accepted_any,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return accepted_any,
        }
    }
}
