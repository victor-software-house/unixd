//! Service-manager unit installation for `launchd` (macOS) and
//! `systemd --user` (Linux), named socket activation (`launch_activate_socket`
//! and `LISTEN_FDNAMES`), bundled macOS `SMAppService` agents, and
//! zero-downtime dual-slot upgrade handoff.
//!
//! `unixd-service` requires no async runtime and isolates `plist` /
//! `SMAppService` (macOS) and `indoc` (Linux) from runtime socket code.
//!
//! ## Quick start
//!
//! ```no_run
//! use std::path::Path;
//!
//! use unixd_protocol::Protocol;
//! use unixd_service::{InstallOptions, Service};
//!
//! let service = Service::new("demo", Protocol::new(1));
//! let options = InstallOptions::new().env("PATH", "/usr/local/bin:/usr/bin");
//! unixd_service::install(&service, Path::new("/usr/local/bin/demo"), &[], &options)?;
//! # Ok::<(), unixd_service::InstallError>(())
//! ```
//!
//! ## Cargo features
#![doc = document_features::document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod handoff;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
#[cfg_attr(docsrs, doc(cfg(target_os = "macos")))]
pub mod sm_app_service;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{env, error, fmt, fs, io};

pub use handoff::{
    HandoffOptions, HandoffOutcome, Slot, SlotController, active_slot, atomic_swap_symlink,
    upgrade_handoff,
};
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "macos")]
#[cfg_attr(docsrs, doc(cfg(target_os = "macos")))]
pub use sm_app_service::{
    ServiceStatus, bundled_agent_status, legacy_plist_status, register_bundled_agent,
    unregister_bundled_agent,
};
pub use unixd_os::activation::{ActivatedSocket, ActivationError, DEFAULT_SOCKET_NAME};
use unixd_os::activation::{activate_named_socket, activate_named_sockets};
use unixd_os::hardening::raise_nofile_limit;
use unixd_os::private::PathError;
use unixd_os::runtime::MAX_SOCKET_PATH;
use unixd_os::socket::verify_activated_socket;
#[doc(no_inline)]
pub use unixd_protocol::Protocol;

/// A daemon's service-manager identity: its short name and [`Protocol`].
///
/// The label, unit file names, and socket file name all carry the protocol
/// version so two incompatible protocol eras never share one socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    name: String,
    protocol: Protocol,
}

impl Service {
    /// Creates a service named `name` speaking `protocol`.
    pub fn new(name: impl Into<String>, protocol: Protocol) -> Self {
        Self {
            name: name.into(),
            protocol,
        }
    }

    /// Returns the service's base name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the service's protocol version.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Returns `<name>-v<protocol>`, used as the `launchd` label, the
    /// `systemd` unit stem, and the socket file stem.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}-{}", self.name, self.protocol)
    }

    /// Returns a derived [`Service`] scoped to `slot` (`<name>-slot-a` or
    /// `<name>-slot-b`) for dual-slot zero-downtime upgrades.
    #[must_use]
    pub fn for_slot(&self, slot: Slot) -> Self {
        Self::new(format!("{}-{}", self.name, slot.suffix()), self.protocol)
    }

    /// Directory holding the service manager's listening socket:
    /// `~/Library/Application Support/<name>` on macOS and
    /// `$XDG_RUNTIME_DIR/<name>` on Linux.
    ///
    /// # Errors
    ///
    /// [`InstallError::NoBaseDirectory`] when `HOME` or `XDG_RUNTIME_DIR` is
    /// unset or relative.
    pub fn socket_dir(&self) -> Result<PathBuf, InstallError> {
        platform::socket_dir(&self.name)
    }

    /// Full path where the service manager listens.
    ///
    /// # Errors
    ///
    /// [`InstallError::NoBaseDirectory`] when the base directory variable is
    /// unset or relative.
    pub fn socket_path(&self) -> Result<PathBuf, InstallError> {
        Ok(self.socket_dir()?.join(format!("{}.sock", self.label())))
    }
}

/// macOS `launchd` `ProcessType` quality-of-service class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProcessType {
    /// Interactive quality of service (`Interactive` — default so macOS does
    /// not throttle user-facing local daemons).
    #[default]
    Interactive,
    /// Standard quality of service (`Standard`).
    Standard,
    /// Background low-priority quality of service (`Background`).
    Background,
}

impl ProcessType {
    /// Returns the `launchd.plist(5)` `ProcessType` string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "Interactive",
            Self::Standard => "Standard",
            Self::Background => "Background",
        }
    }
}

/// Optional settings for [`install`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOptions {
    /// Optional stdout log file path (`StandardOutPath` on macOS).
    pub stdout_log: Option<PathBuf>,
    /// Optional stderr log file path (`StandardErrorPath` on macOS).
    pub stderr_log: Option<PathBuf>,
    /// Optional working directory (`WorkingDirectory` on macOS and Linux).
    pub working_dir: Option<PathBuf>,
    /// Explicit environment variables injected into the service unit
    /// (`EnvironmentVariables` on macOS, `Environment=` on Linux).
    pub env: BTreeMap<String, String>,
    /// macOS `launchd` `ProcessType` quality-of-service key (defaults to
    /// `Some(ProcessType::Interactive)`).
    pub process_type: Option<ProcessType>,
    /// Whether to emit `EnablePressuredExit = true` and
    /// `EnableTransactions = true` on macOS (defaults to `true`).
    pub pressured_exit: bool,
    /// Optional `AssociatedBundleIdentifiers` entries for macOS Login Items
    /// attribution.
    pub associated_bundle_identifiers: Vec<String>,
    /// Logical name of the primary listening socket (`Sockets` key on macOS,
    /// `FileDescriptorName=` on Linux; defaults to [`DEFAULT_SOCKET_NAME`]).
    pub socket_name: String,
    /// Additional named sockets installed beside the primary socket (for
    /// example an `mcp` socket alongside `rpc`).
    pub extra_sockets: BTreeMap<String, PathBuf>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl InstallOptions {
    /// Creates default install options with macOS `ProcessType = Interactive`,
    /// `EnablePressuredExit = true`, `EnableTransactions = true`, and primary
    /// socket name [`DEFAULT_SOCKET_NAME`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            stdout_log: None,
            stderr_log: None,
            working_dir: None,
            env: BTreeMap::new(),
            process_type: Some(ProcessType::Interactive),
            pressured_exit: true,
            associated_bundle_identifiers: Vec::new(),
            socket_name: DEFAULT_SOCKET_NAME.to_owned(),
            extra_sockets: BTreeMap::new(),
        }
    }

    /// Sets the stdout log file path.
    #[must_use]
    pub fn with_stdout_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.stdout_log = Some(path.into());
        self
    }

    /// Sets the stderr log file path.
    #[must_use]
    pub fn with_stderr_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.stderr_log = Some(path.into());
        self
    }

    /// Sets the working directory for the service.
    #[must_use]
    pub fn with_working_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(path.into());
        self
    }

    /// Overrides the macOS `launchd` `ProcessType` quality-of-service class.
    #[must_use]
    pub const fn with_process_type(mut self, process_type: ProcessType) -> Self {
        self.process_type = Some(process_type);
        self
    }

    /// Omits `ProcessType` from the macOS plist so `launchd` uses its own
    /// default.
    #[must_use]
    pub const fn without_process_type(mut self) -> Self {
        self.process_type = None;
        self
    }

    /// Disables `EnablePressuredExit` and `EnableTransactions` on macOS.
    #[must_use]
    pub const fn without_pressured_exit(mut self) -> Self {
        self.pressured_exit = false;
        self
    }

    /// Appends a bundle identifier to `AssociatedBundleIdentifiers` on macOS.
    #[must_use]
    pub fn with_associated_bundle_id(mut self, bundle_id: impl Into<String>) -> Self {
        self.associated_bundle_identifiers.push(bundle_id.into());
        self
    }

    /// Overrides the logical name of the primary socket.
    #[must_use]
    pub fn with_socket_name(mut self, name: impl Into<String>) -> Self {
        self.socket_name = name.into();
        self
    }

    /// Adds an additional named socket beside the primary socket.
    #[must_use]
    pub fn with_extra_socket(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        self.extra_sockets.insert(name.into(), path.into());
        self
    }

    /// Adds one environment variable to the installed service unit.
    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Adds multiple environment variables to the installed service unit.
    #[must_use]
    pub fn envs<K, V>(mut self, vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        for (key, value) in vars {
            self.env.insert(key.into(), value.into());
        }
        self
    }
}

/// Why [`install`], [`uninstall`], or [`upgrade_handoff`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum InstallError {
    /// A required base directory environment variable is unset or relative.
    NoBaseDirectory(&'static str),
    /// A path or argument is not valid UTF-8.
    NotUnicode(OsString),
    /// A unit field value contained a disallowed character or duplicate name.
    InvalidUnitValue(String),
    /// The socket path exceeds the platform `sun_path` limit.
    SocketPathTooLong {
        /// Path that exceeded the limit.
        path: PathBuf,
        /// Platform byte limit.
        limit: usize,
    },
    /// The socket directory is a symlink or owned by another user.
    UnsafePath,
    /// `launchd` did not create the user-owned socket within 5 seconds.
    SocketNotReady(PathBuf),
    /// The agent is disabled in macOS System Settings → Login Items and
    /// requires operator approval before it can run.
    ApprovalRequired {
        /// Service label that requires approval.
        label: String,
    },
    /// `launchctl` or `systemctl` exited non-zero.
    Command {
        /// Executed program and arguments.
        argv: Vec<String>,
        /// Exit code or signal description.
        status: String,
        /// Trimmed stderr output.
        stderr: String,
    },
    /// Writing or encoding a macOS property list failed.
    Plist(Box<dyn error::Error + Send + Sync>),
    /// Writing or removing a unit file failed.
    Io(io::Error),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBaseDirectory(var) => {
                write!(f, "{var} is unset or not an absolute path")
            }
            Self::NotUnicode(word) => write!(f, "{} is not UTF-8", word.display()),
            Self::InvalidUnitValue(field) => {
                write!(
                    f,
                    "unit field `{field}` contains an invalid or disallowed value"
                )
            }
            Self::SocketPathTooLong { path, limit } => {
                write!(f, "socket path {} exceeds {limit} bytes", path.display())
            }
            Self::UnsafePath => f.write_str("socket directory is not private to the current user"),
            Self::SocketNotReady(path) => {
                write!(f, "service manager did not create {}", path.display())
            }
            Self::ApprovalRequired { label } => {
                write!(
                    f,
                    "service `{label}` is disabled in macOS Login Items and requires approval in System Settings"
                )
            }
            Self::Command {
                argv,
                status,
                stderr,
            } => {
                if stderr.is_empty() {
                    write!(f, "`{}` failed ({status})", argv.join(" "))
                } else {
                    write!(f, "`{}` failed ({status}): {stderr}", argv.join(" "))
                }
            }
            Self::Plist(error) => write!(f, "failed to encode launchd plist: {error}"),
            Self::Io(error) => write!(f, "unit file I/O failed: {error}"),
        }
    }
}

impl error::Error for InstallError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Plist(error) => Some(error.as_ref()),
            Self::NoBaseDirectory(_)
            | Self::NotUnicode(_)
            | Self::InvalidUnitValue(_)
            | Self::SocketPathTooLong { path: _, limit: _ }
            | Self::UnsafePath
            | Self::SocketNotReady(_)
            | Self::ApprovalRequired { label: _ }
            | Self::Command {
                argv: _,
                status: _,
                stderr: _,
            } => None,
        }
    }
}

impl From<io::Error> for InstallError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<PathError> for InstallError {
    fn from(error: PathError) -> Self {
        match error {
            PathError::Io(io_error) => Self::Io(io_error),
            PathError::UnsafePath | _ => Self::UnsafePath,
        }
    }
}

/// Installs `service` so `launchd` or `systemd --user` owns the named socket(s)
/// and starts `program` with `args` and `options` on the first connection.
///
/// # Errors
///
/// [`InstallError::SocketPathTooLong`] before writing any file,
/// [`InstallError::ApprovalRequired`] on macOS if disabled in Login Items, or
/// another [`InstallError`] if unit creation or activation fails.
pub fn install(
    service: &Service,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let socket = service.socket_path()?;
    check_socket_length(&socket)?;
    for extra_path in options.extra_sockets.values() {
        check_socket_length(extra_path)?;
    }
    platform::install(service, &socket, program, args, options)
}

fn check_socket_length(path: &Path) -> Result<(), InstallError> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(InstallError::SocketPathTooLong {
            path: path.to_path_buf(),
            limit: MAX_SOCKET_PATH,
        });
    }
    Ok(())
}

/// Stops `service` and removes its unit files, socket, and empty socket
/// directory. Succeeds if already uninstalled.
///
/// # Errors
///
/// [`InstallError`] if unloading or deleting files fails.
pub fn uninstall(service: &Service) -> Result<(), InstallError> {
    platform::uninstall(service)?;
    if let Some(dir) = service.socket_path()?.parent() {
        match fs::remove_dir(dir) {
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                return Err(error.into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Adopts named listening Unix sockets from `launchd`
/// (`launch_activate_socket`) or `systemd --user` (`LISTEN_PID` / `LISTEN_FDS`
/// / `LISTEN_FDNAMES`) without touching standard input, moves working directory
/// to `/`, and raises `RLIMIT_NOFILE`.
///
/// # Errors
///
/// Returns [`ActivationError`] if the process was not socket-activated, a
/// requested socket name is missing, or a socket fails private permission
/// checks.
pub fn adopt_named_listeners(names: &[&str]) -> Result<Vec<ActivatedSocket>, ActivationError> {
    env::set_current_dir("/")?;
    let _ = raise_nofile_limit();
    activate_named_sockets(names)
}

/// Adopts the primary activated Unix socket, trying named activation under
/// [`DEFAULT_SOCKET_NAME`] (`launch_activate_socket` / `LISTEN_FDNAMES`) first
/// and falling back to standard input (`fd 0`) for legacy `inetdCompatibility`
/// / `StandardInput=socket` units. Changes working directory to `/`, raises
/// `RLIMIT_NOFILE`, sets the listener non-blocking, and verifies `0600` /
/// `0700` user ownership.
///
/// Prefer [`adopt_named_listeners`] when adopting custom or multiple named
/// sockets.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if the adopted socket is not a private user-owned
/// Unix socket, or [`PathError::Io`] on OS failure.
pub fn adopt_activated_listener() -> Result<UnixListener, PathError> {
    env::set_current_dir("/")?;
    let _ = raise_nofile_limit();
    match activate_named_socket(DEFAULT_SOCKET_NAME) {
        Ok(listener) => return Ok(listener),
        Err(ActivationError::NotActivated | ActivationError::SocketNotFound(_)) => {}
        Err(ActivationError::UnsafePath) => return Err(PathError::UnsafePath),
        Err(ActivationError::Io(io_error)) => return Err(PathError::Io(io_error)),
        Err(other) => return Err(PathError::Io(io::Error::other(other.to_string()))),
    }
    let owned = io::stdin().as_fd().try_clone_to_owned()?;
    let listener = UnixListener::from(owned);
    verify_activated_socket(&listener)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Renders the primary Linux systemd `.socket` and `.service` unit text for
/// inspection or testing without touching `systemctl`.
///
/// # Errors
///
/// [`InstallError::NotUnicode`] or [`InstallError::InvalidUnitValue`].
#[cfg(target_os = "linux")]
#[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
pub fn render_systemd_units(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(String, String), InstallError> {
    linux::render_units(service, socket, program, args, options)
}

/// Renders all Linux systemd `.socket` units (primary plus `extra_sockets`) and
/// the `.service` unit text for inspection or testing without touching
/// `systemctl`.
///
/// Returns `(socket_units, service_unit)` where each socket unit entry is
/// `(filename, unit_contents)`.
///
/// # Errors
///
/// [`InstallError::NotUnicode`] or [`InstallError::InvalidUnitValue`].
#[cfg(target_os = "linux")]
#[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
pub fn render_systemd_unit_set(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(Vec<(String, String)>, String), InstallError> {
    linux::render_unit_set(service, socket, program, args, options)
}

/// Renders the macOS `LaunchAgent` XML plist for inspection or testing without
/// invoking `launchctl`.
///
/// # Errors
///
/// [`InstallError::NotUnicode`], [`InstallError::InvalidUnitValue`], or
/// [`InstallError::Plist`].
#[cfg(target_os = "macos")]
#[cfg_attr(docsrs, doc(cfg(target_os = "macos")))]
pub fn render_launchd_plist(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<String, InstallError> {
    macos::render_plist_xml(service, socket, program, args, options)
}

pub(crate) fn check_socket_name(name: &str) -> Result<(), InstallError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(InstallError::InvalidUnitValue("SocketName".to_owned()));
    }
    Ok(())
}

pub(crate) fn absolute_env(variable: &'static str) -> Result<PathBuf, InstallError> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(InstallError::NoBaseDirectory(variable))
}

pub(crate) fn run(command: &mut Command) -> Result<(), InstallError> {
    let argv = command_argv(command);
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Command {
        argv,
        status: format_status(output.status),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

fn command_argv(command: &Command) -> Vec<String> {
    let mut out = vec![command.get_program().to_string_lossy().into_owned()];
    for arg in command.get_args() {
        out.push(arg.to_string_lossy().into_owned());
    }
    out
}

fn format_status(status: ExitStatus) -> String {
    status.code().map_or_else(
        || {
            status
                .signal()
                .map_or_else(|| status.to_string(), |signal| format!("signal {signal}"))
        },
        |code| format!("exit code {code}"),
    )
}
