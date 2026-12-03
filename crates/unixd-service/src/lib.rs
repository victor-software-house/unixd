//! Service-manager unit installation for `launchd` (macOS) and
//! `systemd --user` (Linux), plus verified stdin socket activation.
//!
//! `unixd-service` requires no async runtime and isolates `plist` (macOS) and
//! `indoc` (Linux) from runtime socket code.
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

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{env, error, fmt, fs, io};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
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

    /// Returns `<name>-v<protocol>`, used as the `launchd` label, the
    /// `systemd` unit stem, and the socket file stem.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}-{}", self.name, self.protocol)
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

/// Optional settings for [`install`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
}

impl InstallOptions {
    /// Creates default install options with no log files, working directory,
    /// or extra environment variables.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

/// Why [`install`] or [`uninstall`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum InstallError {
    /// A required base directory environment variable is unset or relative.
    NoBaseDirectory(&'static str),
    /// A path or argument is not valid UTF-8.
    NotUnicode(OsString),
    /// A unit field value contained a newline, carriage return, or NUL byte
    /// that could inject extra directives into a service unit.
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
                    "unit field `{field}` contains a disallowed control character"
                )
            }
            Self::SocketPathTooLong { path, limit } => {
                write!(f, "socket path {} exceeds {limit} bytes", path.display())
            }
            Self::UnsafePath => f.write_str("socket directory is not private to the current user"),
            Self::SocketNotReady(path) => {
                write!(f, "service manager did not create {}", path.display())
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

/// Installs `service` so `launchd` or `systemd --user` owns the socket and
/// starts `program` with `args` and `options` on the first connection.
///
/// # Errors
///
/// [`InstallError::SocketPathTooLong`] before writing any file, or another
/// [`InstallError`] if unit creation or activation fails.
pub fn install(
    service: &Service,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let socket = service.socket_path()?;
    if socket.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(InstallError::SocketPathTooLong {
            path: socket,
            limit: MAX_SOCKET_PATH,
        });
    }
    platform::install(service, &socket, program, args, options)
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

/// Adopts the listening Unix socket passed on standard input by `launchd` or
/// `systemd --user`, changes working directory to `/`, raises `RLIMIT_NOFILE`,
/// sets the listener non-blocking, and verifies that the socket is `0600` or
/// stricter inside a `0700` user-owned directory.
///
/// # Errors
///
/// [`PathError::UnsafePath`] if stdin is not a private user-owned Unix socket,
/// or [`PathError::Io`] on OS failure.
pub fn adopt_activated_listener() -> Result<UnixListener, PathError> {
    env::set_current_dir("/")?;
    let _ = raise_nofile_limit();
    let owned = io::stdin().as_fd().try_clone_to_owned()?;
    let listener = UnixListener::from(owned);
    verify_activated_socket(&listener)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Renders the platform service definition text for inspection or testing
/// without touching the service manager.
///
/// On Linux returns `(socket_unit, service_unit)`.
///
/// # Errors
///
/// [`InstallError::NotUnicode`] if an argument is not UTF-8.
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

/// Renders the macOS `LaunchAgent` XML plist for inspection or testing without
/// invoking `launchctl`.
///
/// # Errors
///
/// [`InstallError::NotUnicode`] or [`InstallError::Plist`].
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
