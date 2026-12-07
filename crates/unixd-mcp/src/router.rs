//! Shared local loopback Streamable HTTP MCP router proxying `/mcp/<tool>`
//! to `<runtime-dir>/<tool>/<tool>-mcp.sock`.

mod proxy;
pub mod validate;

use std::mem::DropGuard;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{error, fmt, fs, io, thread};

use proxy::handle_client;
use serde::{Deserialize, Serialize};
use unixd_os::activity::ActivityTransaction;
use unixd_os::events::{Event, EventKind, Interest, Poller, Token};
use unixd_os::private::{PathError, ensure_private_dir};
use unixd_os::shutdown::Shutdown;
pub use validate::{
    LISTEN_ENV_VAR, ToolName, decode_mcp_tool_path, extract_bearer_token, is_valid_tool_name,
    listen_addr_from_env, parse_listen_addr, validate_host_header, validate_origin_header,
};

use crate::http::io_util::{attach_shutdown_poller, compute_idle_wait};
use crate::http::{HttpResponse, write_http_response_timed};
use crate::limits::HttpLimits;
use crate::token::file::write_private_file_atomic;
use crate::token::{TokenError, TokenStorage, TokenStore};

/// Default discovery JSON filename written inside the router's runtime dir.
pub const DEFAULT_DISCOVERY_FILENAME: &str = "router.json";
/// Default socket filename suffix appended to `<tool>` (`<tool>-mcp.sock`).
pub const DEFAULT_SOCKET_SUFFIX: &str = "-mcp.sock";

const LISTENER_TOKEN: Token = Token::new(1);
const SHUTDOWN_TOKEN: Token = Token::new(2);

/// Authentication mode for [`McpRouter`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BearerAuth {
    /// Require `Authorization: Bearer <token>` provisioned from `TokenStorage`
    /// and verified in constant time (fail closed if provisioning fails).
    Required(TokenStorage),
    /// Disable bearer authentication (explicit opt-out for local unit tests).
    Disabled,
}

/// Security and routing policy for [`McpRouter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterPolicy {
    /// Root runtime directory containing `<tool>/<tool>-mcp.sock`.
    pub runtime_dir: PathBuf,
    /// Loopback TCP bind address (defaults to `127.0.0.1:0`).
    pub listen: SocketAddr,
    /// Allowed `Origin` header values (empty by default, rejecting all browser
    /// origins).
    pub allowed_origins: Vec<String>,
    /// Optional explicit allowlist of routed tool names (`None` permits any
    /// valid tool socket under `runtime_dir`; `Some(list)` rejects unlisted
    /// tools with HTTP `403`).
    pub allowed_tools: Option<Vec<ToolName>>,
    /// Bearer token authentication mode (enabled by default).
    pub bearer_auth: BearerAuth,
    /// Optional `0600` JSON discovery file recording only `{"listen": ...}`
    /// (never contains bearer tokens).
    pub discovery_file: Option<PathBuf>,
    /// Header/body caps, phase deadlines, idle exit, and drain bounds.
    pub limits: HttpLimits,
    /// Backend socket suffix appended to `<tool>` (defaults to `"-mcp.sock"`).
    pub socket_suffix: String,
    /// Timeout connecting to a backend `<tool>-mcp.sock` (defaults to `5 s`).
    pub backend_connect_timeout: Duration,
}

impl RouterPolicy {
    /// Secure default router policy under `runtime_dir`: ephemeral
    /// `127.0.0.1:0` bind, empty `Origin` allowlist, mandatory constant-time
    /// bearer auth via [`TokenStorage::auto`], and `0600` discovery file
    /// `<runtime_dir>/router.json`.
    #[must_use]
    pub fn new(runtime_dir: impl Into<PathBuf>) -> Self {
        let dir = runtime_dir.into();
        let discovery = dir.join(DEFAULT_DISCOVERY_FILENAME);
        let storage = TokenStorage::auto(&dir);
        Self {
            runtime_dir: dir,
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allowed_origins: Vec::new(),
            allowed_tools: None,
            bearer_auth: BearerAuth::Required(storage),
            discovery_file: Some(discovery),
            limits: HttpLimits::default(),
            socket_suffix: DEFAULT_SOCKET_SUFFIX.to_owned(),
            backend_connect_timeout: Duration::from_secs(5),
        }
    }

    /// Sets the loopback listen address (`McpRouter::bind` rejects non-loopback
    /// addresses).
    #[must_use]
    pub const fn with_listen(mut self, addr: SocketAddr) -> Self {
        self.listen = addr;
        self
    }

    /// Adds an allowed `Origin` value.
    #[must_use]
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        self.allowed_origins.push(origin.into());
        self
    }

    /// Restricts routing to the explicit list of validated [`ToolName`]s.
    #[must_use]
    pub fn with_allowed_tools(mut self, tools: Vec<ToolName>) -> Self {
        self.allowed_tools = Some(tools);
        self
    }

    /// Overrides the bearer token persistence backend.
    #[must_use]
    pub fn with_token_storage(mut self, storage: TokenStorage) -> Self {
        self.bearer_auth = BearerAuth::Required(storage);
        self
    }

    /// Explicit opt-out disabling bearer authentication (for local tests only).
    #[must_use]
    pub fn without_bearer_auth(mut self) -> Self {
        self.bearer_auth = BearerAuth::Disabled;
        self
    }

    /// Disables writing the `router.json` discovery file.
    #[must_use]
    pub fn without_discovery_file(mut self) -> Self {
        self.discovery_file = None;
        self
    }

    /// Overrides [`HttpLimits`].
    #[must_use]
    pub const fn with_limits(mut self, limits: HttpLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// Discovery record persisted at `0600` by [`McpRouter`] (address and port
/// only; never contains any bearer token).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterDiscovery {
    /// Bound loopback socket address (for example `127.0.0.1:49152`).
    pub listen: String,
}

/// Why binding or configuring [`McpRouter`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum RouterError {
    /// `--listen` / `UNIXD_MCP_LISTEN` could not be parsed as `ip:port`.
    InvalidListenAddr(String),
    /// Configured bind IP is not a loopback address (`127.0.0.1` / `::1`).
    NonLoopbackListenAddr(SocketAddr),
    /// Route `<tool>` segment failed validation.
    InvalidToolName(String),
    /// Resolved backend path escaped `<runtime-dir>`.
    PathEscape,
    /// Runtime directory is not private (`0700` user-owned).
    UnsafePath,
    /// Provisioning the mandatory bearer token failed (router fails closed).
    Token(TokenError),
    /// Underlying OS I/O error.
    Io(io::Error),
}

impl fmt::Display for RouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidListenAddr(raw) => write!(f, "invalid router listen address `{raw}`"),
            Self::NonLoopbackListenAddr(addr) => {
                write!(f, "router refuses non-loopback bind address {addr}")
            }
            Self::InvalidToolName(name) => write!(f, "invalid MCP tool name `{name}`"),
            Self::PathEscape => f.write_str("resolved backend socket escapes runtime directory"),
            Self::UnsafePath => f.write_str("router runtime directory is not private"),
            Self::Token(error) => write!(f, "router bearer token provisioning failed: {error}"),
            Self::Io(error) => write!(f, "router I/O failed: {error}"),
        }
    }
}

impl error::Error for RouterError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Token(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidListenAddr(_)
            | Self::NonLoopbackListenAddr(_)
            | Self::InvalidToolName(_)
            | Self::PathEscape
            | Self::UnsafePath => None,
        }
    }
}

impl From<io::Error> for RouterError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<TokenError> for RouterError {
    fn from(error: TokenError) -> Self {
        Self::Token(error)
    }
}

impl From<PathError> for RouterError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::Io(io_error) => Self::Io(io_error),
            PathError::UnsafePath | _ => Self::UnsafePath,
        }
    }
}

/// Shared local loopback Streamable HTTP MCP router.
#[derive(Debug)]
pub struct McpRouter {
    listener: TcpListener,
    local_addr: SocketAddr,
    canonical_root: PathBuf,
    policy: RouterPolicy,
    token_store: Option<Arc<TokenStore>>,
}

pub(super) struct RouterShared {
    pub(super) local_addr: SocketAddr,
    pub(super) canonical_root: PathBuf,
    pub(super) policy: RouterPolicy,
    pub(super) token_store: Option<Arc<TokenStore>>,
    in_flight: AtomicUsize,
    drain_mu: Mutex<()>,
    drain_cv: Condvar,
}

impl RouterShared {
    fn enter(&self) -> bool {
        let cap = self.policy.limits.max_concurrent_connections;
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

    fn leave(&self) {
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

impl McpRouter {
    /// Validates `policy`, provisions the mandatory bearer token (failing
    /// closed on error), binds the loopback TCP listener, and writes any
    /// configured `0600` discovery file (containing only `listen`).
    ///
    /// # Errors
    ///
    /// Returns [`RouterError`] if `policy.listen` is non-loopback, the runtime
    /// directory is unsafe, bearer token provisioning fails, or TCP bind fails.
    pub fn bind(policy: RouterPolicy) -> Result<Self, RouterError> {
        if !policy.listen.ip().is_loopback() {
            return Err(RouterError::NonLoopbackListenAddr(policy.listen));
        }
        ensure_private_dir(&policy.runtime_dir)?;
        let canonical_root = fs::canonicalize(&policy.runtime_dir)?;
        let token_store = match &policy.bearer_auth {
            BearerAuth::Required(storage) => {
                Some(Arc::new(TokenStore::provision_or_load(storage)?))
            }
            BearerAuth::Disabled => None,
        };
        let listener = TcpListener::bind(policy.listen)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        if let Some(discovery_path) = &policy.discovery_file {
            write_discovery_file(discovery_path, local_addr)?;
        }
        #[cfg(feature = "tracing")]
        tracing::debug!(listen = %local_addr, "unixd_mcp.router.bound");
        Ok(Self {
            listener,
            local_addr,
            canonical_root,
            policy,
            token_store,
        })
    }

    /// Returns the actual bound loopback socket address (useful when bound to
    /// ephemeral port `0`).
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the provisioned [`TokenStore`], if bearer authentication is
    /// enabled.
    #[must_use]
    pub fn token_store(&self) -> Option<&TokenStore> {
        self.token_store.as_deref()
    }

    /// Serves loopback Streamable HTTP requests until `shutdown` is requested
    /// or [`HttpLimits::idle_timeout`] elapses with zero active requests.
    ///
    /// Removes the discovery file on exit and drains in-flight requests under
    /// [`HttpLimits::drain_timeout`].
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if configuring the kernel [`Poller`] fails.
    pub fn serve(self, shutdown: &Shutdown) -> io::Result<()> {
        let discovery_cleanup = DropGuard::new(self.policy.discovery_file.clone(), |path_opt| {
            if let Some(path) = path_opt {
                let _ = fs::remove_file(path);
            }
        });

        let mut poller = Poller::new()?;
        poller.register(self.listener.as_fd(), LISTENER_TOKEN, Interest::READ)?;
        let _shutdown_watcher = attach_shutdown_poller(&mut poller, shutdown, SHUTDOWN_TOKEN)?;

        let idle = self.policy.limits.idle_timeout;
        let shared = Arc::new(RouterShared {
            local_addr: self.local_addr,
            canonical_root: self.canonical_root,
            policy: self.policy,
            token_store: self.token_store,
            in_flight: AtomicUsize::new(0),
            drain_mu: Mutex::new(()),
            drain_cv: Condvar::new(),
        });

        let mut events: Vec<Event> = Vec::with_capacity(32);
        let mut last_activity = Instant::now();

        while !shutdown.is_requested() {
            let wait_for = compute_idle_wait(idle, last_activity, &shared.in_flight);
            if wait_for == Some(Duration::ZERO) {
                break;
            }
            events.clear();
            poller.wait(&mut events, wait_for)?;
            for event in &events {
                if event.token == SHUTDOWN_TOKEN {
                    shared.wait_drained(shared.policy.limits.drain_timeout);
                    drop(discovery_cleanup);
                    return Ok(());
                }
                if event.token == LISTENER_TOKEN
                    && matches!(event.kind, EventKind::Io(_))
                    && accept_loop(&self.listener, &shared)
                {
                    last_activity = Instant::now();
                }
            }
            if shared.in_flight.load(Ordering::Acquire) > 0 {
                last_activity = Instant::now();
            }
        }

        shared.wait_drained(shared.policy.limits.drain_timeout);
        drop(discovery_cleanup);
        Ok(())
    }
}

fn write_discovery_file(path: &Path, addr: SocketAddr) -> Result<(), RouterError> {
    let record = RouterDiscovery {
        listen: addr.to_string(),
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|error| RouterError::Io(io::Error::other(error.to_string())))?;
    write_private_file_atomic(path, &bytes)?;
    Ok(())
}

fn accept_loop(listener: &TcpListener, shared: &Arc<RouterShared>) -> bool {
    let mut accepted_any = false;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                accepted_any = true;
                let _ = stream.set_nodelay(true);
                if !shared.enter() {
                    let mut rejected = stream;
                    let _ = rejected.set_nonblocking(false);
                    let resp = HttpResponse::text(503, "router concurrency limit reached");
                    let _ = write_http_response_timed(
                        &mut rejected,
                        &resp,
                        shared.policy.limits.write_timeout,
                    );
                    continue;
                }
                let state = Arc::clone(shared);
                if thread::Builder::new()
                    .name("unixd-mcp-rtr".to_owned())
                    .spawn(move || {
                        let _activity = ActivityTransaction::begin();
                        let _leave = DropGuard::new(Arc::clone(&state), |s| s.leave());
                        handle_client(stream, &state);
                    })
                    .is_err()
                {
                    shared.leave();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return accepted_any,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return accepted_any,
        }
    }
}
