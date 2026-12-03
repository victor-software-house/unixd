//! Hardened daemon child launch: explicit environment policy, optional
//! `setsid`, `ETXTBSY` retries, `poll`-bounded readiness pipe, bounded stderr
//! capture on early exit, and child reaping with zero leaked threads or
//! zombies.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{error, fmt, thread};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;

/// Maximum stderr bytes retained for diagnostic errors when a spawned daemon
/// fails before signaling readiness.
const MAX_STDERR_BYTES: usize = 8 * 1024;

/// Maximum stdout bytes buffered while waiting for the readiness line.
const MAX_STDOUT_BYTES: usize = 4 * 1024;

/// Maximum `ETXTBSY` launch retries when a binary was just replaced on disk.
const ETXTBSY_ATTEMPTS: usize = 50;

/// Delay between `ETXTBSY` retries.
const ETXTBSY_DELAY: Duration = Duration::from_millis(20);

/// How the spawned daemon inherits environment variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EnvPolicy {
    /// Inherit the parent's environment as-is (before applying `env_set`).
    #[default]
    Inherit,
    /// Inherit the parent's environment minus the listed variable names.
    InheritRemoving(Vec<OsString>),
    /// Clear the environment completely and pass only `env_set`.
    Clear,
}

/// Process launch specification for a self-starting daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnSpec {
    /// Executable path to spawn.
    pub program: PathBuf,
    /// Command-line arguments (never invoked through a shell).
    pub args: Vec<OsString>,
    /// Working directory for the spawned daemon (defaults to `/`).
    pub cwd: PathBuf,
    /// Environment inheritance policy.
    pub env_policy: EnvPolicy,
    /// Explicit environment variables applied after `env_policy`.
    pub env_set: BTreeMap<OsString, OsString>,
    /// Detach into a new session (`setsid`) in `pre_exec` so terminal signals
    /// do not terminate the daemon. Set to `false` only when the spawned
    /// command should stay in the caller's session.
    pub detach: bool,
    /// Trimmed line expected on stdout once the daemon's socket is bound.
    pub ready_line: String,
    /// Maximum wait for `ready_line` on stdout.
    pub ready_timeout: Duration,
}

impl SpawnSpec {
    /// Creates a hardened daemon spawn specification with `cwd = "/"`,
    /// `detach = true`, `ready_line = "ready"`, and a 5-second timeout.
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: PathBuf::from("/"),
            env_policy: EnvPolicy::Inherit,
            env_set: BTreeMap::new(),
            detach: true,
            ready_line: "ready".to_owned(),
            ready_timeout: Duration::from_secs(5),
        }
    }

    /// Strips the named environment variables from the inherited environment.
    #[must_use]
    pub fn remove_env(mut self, names: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        let extra: Vec<OsString> = names.into_iter().map(Into::into).collect();
        match &mut self.env_policy {
            EnvPolicy::Inherit => self.env_policy = EnvPolicy::InheritRemoving(extra),
            EnvPolicy::InheritRemoving(existing) => existing.extend(extra),
            EnvPolicy::Clear => {}
        }
        self
    }

    /// Sets an environment variable on the spawned daemon.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env_set.insert(key.into(), value.into());
        self
    }

    /// Overrides the readiness timeout.
    #[must_use]
    pub const fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    /// Formats `argv` for diagnostic error messages.
    fn argv_display(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.args.len() + 1);
        out.push(self.program.display().to_string());
        for arg in &self.args {
            out.push(arg.to_string_lossy().into_owned());
        }
        out
    }
}

/// Why launching a managed daemon failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum SpawnError {
    /// `spawn` itself failed (for example missing binary or permission denied).
    Launch {
        /// Program and arguments that failed to launch.
        argv: Vec<String>,
        /// Underlying OS spawn error.
        source: io::Error,
    },
    /// The child exited before writing the readiness line.
    ExitedEarly {
        /// Program and arguments.
        argv: Vec<String>,
        /// Exit code or terminating signal description.
        status: String,
        /// Captured trimmed stderr output (bounded).
        stderr: String,
    },
    /// The child did not write the readiness line within the deadline and was
    /// terminated and reaped.
    TimedOut {
        /// Program and arguments.
        argv: Vec<String>,
        /// Captured trimmed stderr output (bounded).
        stderr: String,
    },
    /// Pipe configuration or OS polling failed.
    Io(io::Error),
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Launch { argv, source } => {
                write!(f, "failed to launch `{}`: {source}", argv.join(" "))
            }
            Self::ExitedEarly {
                argv,
                status,
                stderr,
            } => {
                if stderr.is_empty() {
                    write!(f, "`{}` exited before ready ({status})", argv.join(" "))
                } else {
                    write!(
                        f,
                        "`{}` exited before ready ({status}): {stderr}",
                        argv.join(" ")
                    )
                }
            }
            Self::TimedOut { argv, stderr } => {
                if stderr.is_empty() {
                    write!(f, "`{}` did not become ready in time", argv.join(" "))
                } else {
                    write!(
                        f,
                        "`{}` did not become ready in time: {stderr}",
                        argv.join(" ")
                    )
                }
            }
            Self::Io(error) => write!(f, "child readiness I/O failed: {error}"),
        }
    }
}

impl error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Launch { argv: _, source } => Some(source),
            Self::Io(error) => Some(error),
            Self::ExitedEarly {
                argv: _,
                status: _,
                stderr: _,
            }
            | Self::TimedOut { argv: _, stderr: _ } => None,
        }
    }
}

impl From<io::Error> for SpawnError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Spawns the daemon described by `spec` and polls its stdout and stderr pipes
/// until `spec.ready_line` arrives or `deadline` / `spec.ready_timeout`
/// expires.
///
/// Never spawns a background reader thread and reaps the child if it exits
/// early or times out.
///
/// # Errors
///
/// [`SpawnError::Launch`], [`SpawnError::ExitedEarly`],
/// [`SpawnError::TimedOut`], or [`SpawnError::Io`].
pub fn spawn_and_wait_ready(
    spec: &SpawnSpec,
    outer_deadline: Option<Instant>,
) -> Result<(), SpawnError> {
    let mut child = spawn_with_retries(spec)?;
    let spec_deadline = Instant::now() + spec.ready_timeout;
    let deadline = outer_deadline.map_or(spec_deadline, |outer| outer.min(spec_deadline));
    let Some(mut stdout) = child.stdout.take() else {
        terminate_and_reap(&mut child);
        return Err(SpawnError::Io(io::Error::other(
            "missing child stdout pipe",
        )));
    };
    let Some(mut stderr) = child.stderr.take() else {
        terminate_and_reap(&mut child);
        return Err(SpawnError::Io(io::Error::other(
            "missing child stderr pipe",
        )));
    };
    set_nonblocking(&stdout)?;
    set_nonblocking(&stderr)?;

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut out_closed = false;
    let mut err_closed = false;
    while !out_closed {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            drain_nonblocking(&mut stderr, &mut err_buf, MAX_STDERR_BYTES);
            terminate_and_reap(&mut child);
            return Err(SpawnError::TimedOut {
                argv: spec.argv_display(),
                stderr: trim_utf8(&err_buf),
            });
        };
        let ts = duration_to_timespec(left);
        let (out_revents, err_revents) = {
            let mut fds = [
                PollFd::new(&stdout, PollFlags::IN),
                PollFd::new(
                    &stderr,
                    if err_closed {
                        PollFlags::empty()
                    } else {
                        PollFlags::IN
                    },
                ),
            ];
            match poll(&mut fds, Some(&ts)) {
                Ok(_) | Err(Errno::INTR) => (fds[0].revents(), fds[1].revents()),
                Err(errno) => {
                    terminate_and_reap(&mut child);
                    return Err(SpawnError::Io(errno.into()));
                }
            }
        };
        if !err_closed && err_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            err_closed = drain_nonblocking(&mut stderr, &mut err_buf, MAX_STDERR_BYTES);
        }
        if out_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            out_closed = drain_nonblocking(&mut stdout, &mut out_buf, MAX_STDOUT_BYTES);
            if has_ready_line(&out_buf, &spec.ready_line) {
                return Ok(());
            }
        }
    }

    drain_nonblocking(&mut stderr, &mut err_buf, MAX_STDERR_BYTES);
    let status = child
        .wait()
        .map_or_else(|_| "unknown exit status".to_owned(), format_status);
    Err(SpawnError::ExitedEarly {
        argv: spec.argv_display(),
        status,
        stderr: trim_utf8(&err_buf),
    })
}

fn spawn_with_retries(spec: &SpawnSpec) -> Result<Child, SpawnError> {
    let mut attempts = 0;
    loop {
        let mut cmd = build_command(spec);
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == ErrorKind::ExecutableFileBusy && attempts < ETXTBSY_ATTEMPTS =>
            {
                attempts += 1;
                thread::sleep(ETXTBSY_DELAY);
            }
            Err(source) => {
                return Err(SpawnError::Launch {
                    argv: spec.argv_display(),
                    source,
                });
            }
        }
    }
}

fn build_command(spec: &SpawnSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match &spec.env_policy {
        EnvPolicy::Inherit => {}
        EnvPolicy::InheritRemoving(names) => {
            for name in names {
                cmd.env_remove(name);
            }
        }
        EnvPolicy::Clear => {
            cmd.env_clear();
        }
    }
    for (key, value) in &spec.env_set {
        cmd.env(key, value);
    }
    if spec.detach {
        attach_setsid(&mut cmd);
    }
    cmd
}

#[expect(
    unsafe_code,
    reason = "CommandExt::pre_exec is the only way to call async-signal-safe setsid between fork and exec"
)]
fn attach_setsid(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    use rustix::process::setsid;

    // SAFETY: `rustix::process::setsid` calls POSIX `setsid(2)`, which POSIX
    // guarantees is async-signal-safe, and does no heap allocation or locking.
    unsafe {
        cmd.pre_exec(|| match setsid() {
            Ok(_) | Err(Errno::PERM) => Ok(()),
            Err(errno) => Err(errno.into()),
        });
    }
}

fn set_nonblocking(fd: &impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

fn drain_nonblocking(reader: &mut impl io::Read, buf: &mut Vec<u8>, cap: usize) -> bool {
    let mut scratch = [0_u8; 1024];
    loop {
        match reader.read(&mut scratch) {
            Ok(0) => return true,
            Ok(read) => {
                let remaining = cap.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&scratch[..read.min(remaining)]);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return false,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
}

fn has_ready_line(buf: &[u8], expected: &str) -> bool {
    let text = String::from_utf8_lossy(buf);
    let Some((completed, _)) = text.rsplit_once('\n') else {
        return false;
    };
    completed.lines().any(|line| line.trim() == expected)
}

fn terminate_and_reap(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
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

fn trim_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}
