//! Service-manager unit installation for `launchd` (macOS) and
//! `systemd --user` (Linux).

#[cfg(target_os = "linux")]
#[path = "service/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "service/macos.rs"]
mod platform;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, error, fmt, fs, io};

use crate::platform::sys::MAX_SOCKET_PATH;
use crate::wire::Protocol;

/// A daemon's service-manager identity: its short name and [`Protocol`].
///
/// The label, unit file names, and socket file name all carry the protocol
/// version so two protocol eras never share one socket.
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

    /// `<name>-v<protocol>`: the `launchd` label, the `systemd` unit stem, and
    /// the socket file stem.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}-{}", self.name, self.protocol)
    }

    /// Where the service manager listens: under
    /// `~/Library/Application Support/<name>/` on macOS, and under
    /// `$XDG_RUNTIME_DIR/<name>/` on Linux.
    ///
    /// # Errors
    ///
    /// [`InstallError::NoBaseDirectory`] when `HOME` or `XDG_RUNTIME_DIR` is
    /// unset or relative.
    pub fn socket_path(&self) -> Result<PathBuf, InstallError> {
        Ok(platform::socket_dir(&self.name)?.join(format!("{}.sock", self.label())))
    }
}

/// Optional settings for [`install`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallOptions {
    /// Optional stdout log file path (`StandardOutPath` on macOS; ignored on
    /// Linux where `systemd` uses the journal).
    pub stdout_log: Option<PathBuf>,
    /// Optional stderr log file path (`StandardErrorPath` on macOS; ignored on
    /// Linux where `systemd` uses the journal).
    pub stderr_log: Option<PathBuf>,
}

/// Why [`install`] or [`uninstall`] failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum InstallError {
    /// A required base directory environment variable is unset or relative.
    NoBaseDirectory(&'static str),
    /// A path or argument is not valid UTF-8, which a `LaunchAgent` plist
    /// cannot represent.
    NotUnicode(OsString),
    /// The socket path exceeds the platform `sun_path` limit.
    SocketPathTooLong {
        /// Path that exceeded the limit.
        path: PathBuf,
        /// Maximum usable bytes allowed by the platform.
        limit: usize,
    },
    /// `launchd` did not hand the socket to the user within 5 seconds.
    SocketNotReady(PathBuf),
    /// `launchctl` or `systemctl` returned a non-zero exit status.
    Command {
        /// Executed command description.
        command: String,
        /// Trimmed standard error.
        stderr: String,
    },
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
            Self::SocketPathTooLong { path, limit } => write!(
                f,
                "the socket path {} is longer than {limit} bytes",
                path.display()
            ),
            Self::SocketNotReady(path) => {
                write!(f, "launchd did not create {}", path.display())
            }
            Self::Command { command, stderr } => write!(f, "{command} failed: {stderr}"),
            Self::Io(error) => write!(f, "unit file error: {error}"),
        }
    }
}

impl error::Error for InstallError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::NoBaseDirectory(_)
            | Self::NotUnicode(_)
            | Self::SocketPathTooLong { path: _, limit: _ }
            | Self::SocketNotReady(_)
            | Self::Command {
                command: _,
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

/// Installs `service` so the platform service manager listens on its socket
/// and starts `program` with `args` on the first connection.
///
/// # Errors
///
/// [`InstallError::SocketPathTooLong`] before writing any file, or another
/// [`InstallError`] when unit creation or activation fails.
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

/// Stops `service` and removes its units, its socket, and the socket's
/// directory if empty. Succeeds when the service is already uninstalled.
///
/// # Errors
///
/// [`InstallError`] if unloading or removing files fails.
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

pub(crate) fn absolute_env(variable: &'static str) -> Result<PathBuf, InstallError> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(InstallError::NoBaseDirectory(variable))
}

pub(crate) fn run(command: &mut Command) -> Result<(), InstallError> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Command {
        command: format!("{command:?}"),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
