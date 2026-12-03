//! Blocking session connector with peer-UID verification, `Hello`/`HelloReply`
//! protocol handshake, safe older-daemon replacement, and `start.lock`
//! auto-start.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{io, thread};

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::error::{ConnectError, encode_frame, map_frame_err};
use crate::Limits;
use crate::frame::{read_blocking_exact, remaining, write_blocking};
use crate::platform::lock::{StartLock, wait_for_release, wait_for_socket_closed};
use crate::platform::sys::{connect_with_timeout, peer_uid, trusted_listener};
use crate::server::{DAEMON_LOCK_NAME, READY_LINE, START_LOCK_NAME};
use crate::wire::{Hello, HelloReply, Protocol};

/// Configuration for spawning a managed daemon when no daemon answers on the
/// socket or after an older-protocol daemon stops.
#[derive(Clone, Debug)]
pub struct AutoStart {
    /// Executable path to launch (for example `std::env::current_exe()`).
    pub program: PathBuf,
    /// Arguments passed to `program` (for example `["daemon"]`).
    pub args: Vec<OsString>,
    /// Environment variables removed from the spawned daemon so terminal or
    /// caller-specific variables do not leak into it.
    pub env_remove: Vec<OsString>,
    /// Maximum wait for the spawned daemon to print its `ready` line.
    pub ready_timeout: Duration,
    /// Optional runtime directory holding `start.lock` and `daemon.lock`.
    /// Defaults to the parent directory of the socket path.
    pub runtime_dir: Option<PathBuf>,
}

impl AutoStart {
    /// Creates an auto-start configuration with a 5-second readiness timeout.
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            env_remove: Vec::new(),
            ready_timeout: Duration::from_secs(5),
            runtime_dir: None,
        }
    }

    /// Adds environment variable names to strip from the spawned daemon.
    #[must_use]
    pub fn remove_env(mut self, names: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.env_remove.extend(names.into_iter().map(Into::into));
        self
    }

    /// Overrides the readiness wait timeout.
    #[must_use]
    pub const fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    /// Overrides the directory holding `start.lock` and `daemon.lock`.
    #[must_use]
    pub fn with_runtime_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(dir.into());
        self
    }

    pub(crate) fn spawn_and_wait(&self) -> Result<(), ConnectError> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in &self.env_remove {
            command.env_remove(name);
        }
        let mut child = command.spawn().map_err(ConnectError::Spawn)?;
        let Some(stdout) = child.stdout.take() else {
            return Err(ConnectError::NotReady);
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let ready = loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break false,
                    Ok(_) if line.trim() == READY_LINE => break true,
                    Ok(_) => {}
                }
            };
            let _ = tx.send(ready);
        });
        match rx.recv_timeout(self.ready_timeout) {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(ConnectError::NotReady),
        }
    }

    pub(crate) fn resolve_dir(&self, socket_path: &Path) -> Option<PathBuf> {
        self.runtime_dir
            .clone()
            .or_else(|| socket_path.parent().map(Path::to_path_buf))
    }
}

/// Result of attempting to connect and complete a [`Hello`] handshake.
#[derive(Debug)]
pub enum ConnectOutcome<W> {
    /// Connected and welcomed by a matching-protocol daemon.
    Welcomed {
        /// Connected session stream for sending and receiving NDJSON frames.
        client: SessionClient,
        /// Welcome payload returned by [`crate::SessionHandler::on_connect`].
        welcome: W,
    },
    /// A newer-protocol daemon is running; this client must stay quiet and
    /// not stop it.
    DaemonNewer {
        /// Protocol version spoken by the running daemon.
        daemon_protocol: Protocol,
    },
    /// An older-protocol daemon refused this client and no replacement
    /// shutdown callback or auto-start stopped it.
    DaemonOlder {
        /// Protocol version spoken by the running daemon.
        daemon_protocol: Protocol,
    },
    /// The daemon speaks the same protocol but its handler returned
    /// [`crate::Refuse`].
    Refused,
}

/// Connects to a persistent [`crate::Mux`] daemon socket, validating peer
/// identity, performing the [`Hello`]/[`HelloReply`] handshake, and optionally
/// auto-starting a managed daemon.
#[derive(Clone, Debug)]
pub struct Connector {
    socket: PathBuf,
    protocol: Protocol,
    limits: Limits,
    deadline: Duration,
    auto_start: Option<AutoStart>,
}

impl Connector {
    /// Creates a connector for `socket` speaking `protocol`, with default
    /// [`Limits`] and a 5-second handshake deadline.
    pub fn new(socket: impl Into<PathBuf>, protocol: Protocol) -> Self {
        Self {
            socket: socket.into(),
            protocol,
            limits: Limits::default(),
            deadline: Duration::from_secs(5),
            auto_start: None,
        }
    }

    /// Sets the handshake and connect deadline.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sets framing limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Enables hardened self-spawn behind `start.lock` when no daemon listens.
    #[must_use]
    pub fn with_auto_start(mut self, auto_start: AutoStart) -> Self {
        self.auto_start = Some(auto_start);
        self
    }

    /// Connects and completes the [`Hello`] handshake.
    ///
    /// When an older-protocol daemon refuses the handshake and `stop_older`
    /// returns `true` after requesting it to shut down (for example by sending
    /// a shutdown frame over the stream or signaling it), `connect` waits for
    /// `daemon.lock` release and spawns the new daemon through [`AutoStart`].
    ///
    /// # Errors
    ///
    /// [`ConnectError`] on transport, timeout, peer-UID, serialization, or
    /// auto-start failures.
    pub fn connect<M, W>(
        &self,
        meta: &M,
        mut stop_older: impl FnMut(&mut SessionClient, Protocol) -> bool,
    ) -> Result<ConnectOutcome<W>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        if let Some(outcome) = self.try_join(meta, &mut stop_older)? {
            return Ok(outcome);
        }
        let Some(auto) = &self.auto_start else {
            return Err(ConnectError::Unavailable);
        };
        let dir = auto
            .resolve_dir(&self.socket)
            .ok_or(ConnectError::Unavailable)?;
        let _start_lock = StartLock::acquire(dir.join(START_LOCK_NAME))?;
        if let Some(outcome) = self.try_join(meta, &mut stop_older)? {
            return Ok(outcome);
        }
        auto.spawn_and_wait()?;
        match self.try_join_once(meta)? {
            Some(outcome) => Ok(outcome),
            None => Err(ConnectError::Unavailable),
        }
    }

    fn try_join<M, W>(
        &self,
        meta: &M,
        stop_older: &mut impl FnMut(&mut SessionClient, Protocol) -> bool,
    ) -> Result<Option<ConnectOutcome<W>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let Some(outcome) = self.try_join_raw(meta)? else {
            return Ok(None);
        };
        match outcome {
            RawJoin::Welcomed(client, welcome) => {
                Ok(Some(ConnectOutcome::Welcomed { client, welcome }))
            }
            RawJoin::Refused(mut client, theirs) => match theirs.cmp(&self.protocol) {
                Ordering::Greater => Ok(Some(ConnectOutcome::DaemonNewer {
                    daemon_protocol: theirs,
                })),
                Ordering::Equal => Ok(Some(ConnectOutcome::Refused)),
                Ordering::Less => {
                    if self.auto_start.is_none() || !stop_older(&mut client, theirs) {
                        return Ok(Some(ConnectOutcome::DaemonOlder {
                            daemon_protocol: theirs,
                        }));
                    }
                    drop(client);
                    self.wait_for_old_daemon_exit()?;
                    Ok(None)
                }
            },
        }
    }

    fn try_join_once<M, W>(&self, meta: &M) -> Result<Option<ConnectOutcome<W>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let Some(outcome) = self.try_join_raw(meta)? else {
            return Ok(None);
        };
        match outcome {
            RawJoin::Welcomed(client, welcome) => {
                Ok(Some(ConnectOutcome::Welcomed { client, welcome }))
            }
            RawJoin::Refused(_, theirs) => match theirs.cmp(&self.protocol) {
                Ordering::Greater => Ok(Some(ConnectOutcome::DaemonNewer {
                    daemon_protocol: theirs,
                })),
                Ordering::Less => Ok(Some(ConnectOutcome::DaemonOlder {
                    daemon_protocol: theirs,
                })),
                Ordering::Equal => Ok(Some(ConnectOutcome::Refused)),
            },
        }
    }

    fn try_join_raw<M, W>(&self, meta: &M) -> Result<Option<RawJoin<W>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let deadline = Instant::now() + self.deadline;
        let timeout = remaining(Some(deadline)).map_err(map_frame_err)?;
        let stream = match connect_with_timeout(&self.socket, timeout) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(ConnectError::Io(error)),
        };
        let uid = peer_uid(&stream).map_err(ConnectError::Io)?;
        if !trusted_listener(uid) {
            return Err(ConnectError::PeerMismatch);
        }
        let hello = Hello {
            protocol: self.protocol,
            meta,
        };
        let frame = encode_frame(&hello, self.limits.max_frame_bytes)?;
        write_blocking(&stream, Some(deadline), &frame).map_err(map_frame_err)?;
        let line = read_blocking_exact(&stream, Some(deadline), self.limits.max_frame_bytes)
            .map_err(map_frame_err)?;
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        #[expect(
            clippy::map_err_ignore,
            reason = "parser errors can quote peer bytes, which transport errors must not echo"
        )]
        let reply: HelloReply<W> =
            serde_json::from_slice(&line).map_err(|_| ConnectError::InvalidFrame)?;
        let client = SessionClient {
            stream,
            max_frame_bytes: self.limits.max_frame_bytes,
        };
        match reply {
            HelloReply::Welcome(welcome) => Ok(Some(RawJoin::Welcomed(client, welcome))),
            HelloReply::Refused { protocol } => Ok(Some(RawJoin::Refused(client, protocol))),
        }
    }

    fn wait_for_old_daemon_exit(&self) -> Result<(), ConnectError> {
        let deadline = Instant::now() + self.deadline;
        let dir = self
            .auto_start
            .as_ref()
            .and_then(|auto| auto.resolve_dir(&self.socket));
        if let Some(dir) = dir {
            let lock_path = dir.join(DAEMON_LOCK_NAME);
            if lock_path.exists() {
                let released = wait_for_release(&lock_path, deadline)?;
                if !released {
                    return Err(ConnectError::Timeout);
                }
                return Ok(());
            }
        }
        if wait_for_socket_closed(&self.socket, deadline) {
            Ok(())
        } else {
            Err(ConnectError::Timeout)
        }
    }
}

enum RawJoin<W> {
    Welcomed(SessionClient, W),
    Refused(SessionClient, Protocol),
}

/// Connected bidirectional NDJSON session stream returned by [`Connector`].
#[derive(Debug)]
pub struct SessionClient {
    stream: UnixStream,
    max_frame_bytes: usize,
}

impl SessionClient {
    /// Sends one JSON frame with an optional write timeout.
    ///
    /// # Errors
    ///
    /// [`ConnectError`] if encoding, size cap, timeout, or socket write fails.
    pub fn send<T: Serialize>(
        &mut self,
        message: &T,
        timeout: Option<Duration>,
    ) -> Result<(), ConnectError> {
        let frame = encode_frame(message, self.max_frame_bytes)?;
        let deadline = timeout.map(|d| Instant::now() + d);
        write_blocking(&self.stream, deadline, &frame).map_err(map_frame_err)
    }

    /// Reads the next JSON frame with an optional read timeout.
    ///
    /// # Errors
    ///
    /// [`ConnectError::Closed`] on clean EOF, [`ConnectError::Timeout`],
    /// [`ConnectError::FrameTooLarge`], [`ConnectError::InvalidFrame`], or
    /// [`ConnectError::Io`].
    pub fn recv<T: DeserializeOwned>(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<T, ConnectError> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let line = read_blocking_exact(&self.stream, deadline, self.max_frame_bytes)
            .map_err(map_frame_err)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "parser errors can quote peer bytes, which transport errors must not echo"
        )]
        serde_json::from_slice(&line).map_err(|_| ConnectError::InvalidFrame)
    }

    /// Splits into independent cloned reader and writer handles.
    ///
    /// # Errors
    ///
    /// An I/O error if cloning the underlying socket descriptor fails.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            max_frame_bytes: self.max_frame_bytes,
        })
    }

    /// Shuts down both directions of the underlying Unix socket.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}
