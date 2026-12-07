//! Blocking session connector with peer-UID verification, `ProtocolRange`
//! handshake, hardened `AutoStart`, and 64 KiB buffered [`SessionClient`].

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use unixd_os::identity::{peer_uid, trusted_listener};
use unixd_os::lock::{StartLock, wait_for_release, wait_for_socket_closed};
use unixd_os::process::{SpawnSpec, spawn_and_wait_ready};
use unixd_os::socket::connect_with_timeout;
use unixd_protocol::stream::remaining;
use unixd_protocol::{
    FrameCodec, FrameStream, FrameWriter, Hello, HelloReply, Limits, NdjsonCodec, Protocol, Refusal,
};

use super::error::{ConnectError, map_frame_err};

const DAEMON_LOCK_NAME: &str = "daemon.lock";
const START_LOCK_NAME: &str = "start.lock";

/// Configuration for spawning a managed daemon behind `start.lock` when no
/// daemon listens or after an older-protocol daemon exits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoStart {
    /// Hardened process spawn specification (`program`, `args`, `cwd`,
    /// `env_policy`, `env_set`, `detach`, `ready_line`, `ready_timeout`).
    pub spec: SpawnSpec,
    /// Optional runtime directory containing `start.lock` and `daemon.lock`.
    /// Defaults to the parent directory of the socket path.
    pub runtime_dir: Option<PathBuf>,
}

impl AutoStart {
    /// Creates an auto-start configuration from `program` and `args` with
    /// hardened defaults (`cwd = "/"`, `detach = true`, 5-second timeout).
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            spec: SpawnSpec::new(program, args),
            runtime_dir: None,
        }
    }

    /// Creates an auto-start configuration from a pre-built [`SpawnSpec`].
    #[must_use]
    pub const fn from_spec(spec: SpawnSpec) -> Self {
        Self {
            spec,
            runtime_dir: None,
        }
    }

    /// Strips the named environment variables from the spawned daemon.
    #[must_use]
    pub fn remove_env(mut self, names: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.spec = self.spec.remove_env(names);
        self
    }

    /// Sets an environment variable on the spawned daemon.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.spec = self.spec.env(key, value);
        self
    }

    /// Overrides the readiness wait timeout.
    #[must_use]
    pub const fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.spec.ready_timeout = timeout;
        self
    }

    /// Overrides the directory containing `start.lock` and `daemon.lock`.
    #[must_use]
    pub fn with_runtime_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(dir.into());
        self
    }

    pub(crate) fn spawn_and_wait(&self, deadline: Option<Instant>) -> Result<(), ConnectError> {
        spawn_and_wait_ready(&self.spec, deadline)?;
        Ok(())
    }

    pub(crate) fn resolve_dir(&self, socket_path: &Path) -> Option<PathBuf> {
        self.runtime_dir
            .clone()
            .or_else(|| socket_path.parent().map(Path::to_path_buf))
    }
}

/// Result of attempting to connect and complete a [`Hello`] handshake.
#[derive(Debug)]
pub enum ConnectOutcome<W, C = NdjsonCodec> {
    /// Connected and welcomed at `protocol`.
    Welcomed {
        /// Negotiated protocol version.
        protocol: Protocol,
        /// 64 KiB buffered session stream retaining any pipelined server
        /// frames.
        client: SessionClient<C>,
        /// Welcome metadata returned by the daemon handler.
        welcome: W,
    },
    /// A newer-protocol daemon is running (`min > client_protocol`); stay
    /// quiet and do not stop it.
    DaemonNewer {
        /// Minimum protocol spoken by the running daemon.
        min: Protocol,
        /// Maximum protocol spoken by the running daemon.
        max: Protocol,
    },
    /// An older-protocol daemon refused this client (`max < client_protocol`)
    /// and no replacement stopped it.
    DaemonOlder {
        /// Minimum protocol spoken by the running daemon.
        min: Protocol,
        /// Maximum protocol spoken by the running daemon.
        max: Protocol,
    },
    /// The daemon speaks a compatible protocol but its application handler
    /// rejected this client.
    Rejected {
        /// Machine-readable rejection code.
        code: String,
        /// Human-readable reason.
        message: String,
    },
}

/// Connects to a persistent session daemon socket, validating peer UID,
/// performing the [`Hello`]/[`HelloReply`] handshake, and optionally
/// auto-starting a managed daemon.
#[derive(Clone, Debug)]
pub struct Connector<C = NdjsonCodec> {
    socket: PathBuf,
    protocol: Protocol,
    codec: C,
    limits: Limits,
    deadline: Duration,
    auto_start: Option<AutoStart>,
}

impl Connector<NdjsonCodec> {
    /// Creates an NDJSON connector for `socket` speaking `protocol`, with
    /// default [`Limits`] and a 5-second connect/handshake deadline.
    pub fn new(socket: impl Into<PathBuf>, protocol: Protocol) -> Self {
        Self::with_codec(socket, protocol, NdjsonCodec)
    }
}

impl<C: FrameCodec> Connector<C> {
    /// Creates a connector using a custom [`FrameCodec`].
    pub fn with_codec(socket: impl Into<PathBuf>, protocol: Protocol, codec: C) -> Self {
        Self {
            socket: socket.into(),
            protocol,
            codec,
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
    /// When an older-protocol daemon rejects the handshake and `stop_older`
    /// returns `true` after requesting shutdown, `connect` waits for
    /// `daemon.lock` release and starts the replacement daemon through
    /// [`AutoStart`].
    ///
    /// # Errors
    ///
    /// [`ConnectError`] on transport, timeout, peer-UID, encoding, or
    /// auto-start failures.
    pub fn connect<M, W>(
        &self,
        meta: &M,
        mut stop_older: impl FnMut(&mut SessionClient<C>, Protocol) -> bool,
    ) -> Result<ConnectOutcome<W, C>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let deadline = Instant::now() + self.deadline;
        if let Some(outcome) = self.try_join(meta, deadline, &mut stop_older)? {
            return Ok(outcome);
        }
        let Some(auto) = &self.auto_start else {
            return Err(ConnectError::Unavailable);
        };
        let dir = auto
            .resolve_dir(&self.socket)
            .ok_or(ConnectError::Unavailable)?;
        let _start_lock = StartLock::acquire(dir.join(START_LOCK_NAME))?;
        let lock_deadline = Instant::now() + self.deadline;
        if let Some(outcome) = self.try_join(meta, lock_deadline, &mut stop_older)? {
            return Ok(outcome);
        }
        let spawn_deadline = Instant::now() + auto.spec.ready_timeout.max(self.deadline);
        #[cfg(feature = "tracing")]
        tracing::debug!("unixd.client.autostart");
        auto.spawn_and_wait(Some(spawn_deadline))?;
        self.try_join_once(meta, spawn_deadline)?
            .ok_or(ConnectError::Unavailable)
    }

    fn try_join<M, W>(
        &self,
        meta: &M,
        deadline: Instant,
        stop_older: &mut impl FnMut(&mut SessionClient<C>, Protocol) -> bool,
    ) -> Result<Option<ConnectOutcome<W, C>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let Some(outcome) = self.try_join_raw(meta, deadline)? else {
            return Ok(None);
        };
        match outcome {
            RawJoin::Welcomed {
                protocol,
                client,
                welcome,
            } => Ok(Some(ConnectOutcome::Welcomed {
                protocol,
                client,
                welcome,
            })),
            RawJoin::Rejected { code, message } => {
                Ok(Some(ConnectOutcome::Rejected { code, message }))
            }
            RawJoin::ProtocolMismatch {
                mut client,
                min,
                max,
            } => {
                if min > self.protocol {
                    return Ok(Some(ConnectOutcome::DaemonNewer { min, max }));
                }
                if max < self.protocol {
                    if self.auto_start.is_none() || !stop_older(&mut client, max) {
                        return Ok(Some(ConnectOutcome::DaemonOlder { min, max }));
                    }
                    drop(client);
                    self.wait_for_old_daemon_exit(deadline)?;
                    return Ok(None);
                }
                Ok(Some(ConnectOutcome::DaemonNewer { min, max }))
            }
        }
    }

    fn try_join_once<M, W>(
        &self,
        meta: &M,
        deadline: Instant,
    ) -> Result<Option<ConnectOutcome<W, C>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
        let Some(outcome) = self.try_join_raw(meta, deadline)? else {
            return Ok(None);
        };
        match outcome {
            RawJoin::Welcomed {
                protocol,
                client,
                welcome,
            } => Ok(Some(ConnectOutcome::Welcomed {
                protocol,
                client,
                welcome,
            })),
            RawJoin::Rejected { code, message } => {
                Ok(Some(ConnectOutcome::Rejected { code, message }))
            }
            RawJoin::ProtocolMismatch {
                client: _,
                min,
                max,
            } if max < self.protocol => Ok(Some(ConnectOutcome::DaemonOlder { min, max })),
            RawJoin::ProtocolMismatch {
                client: _,
                min,
                max,
            } => Ok(Some(ConnectOutcome::DaemonNewer { min, max })),
        }
    }

    fn try_join_raw<M, W>(
        &self,
        meta: &M,
        deadline: Instant,
    ) -> Result<Option<RawJoin<W, C>>, ConnectError>
    where
        M: Serialize,
        W: DeserializeOwned,
    {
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
        let mut framed = FrameStream::with_codec(
            stream,
            self.codec.clone(),
            self.limits.max_frame_bytes,
            self.limits.retained_buffer_bytes,
        );
        let hello = Hello {
            protocol: self.protocol,
            meta,
        };
        framed
            .write_json(&hello, Some(deadline))
            .map_err(map_frame_err)?;
        let reply: HelloReply<W> = framed.read_json(Some(deadline)).map_err(map_frame_err)?;
        framed.clear_timeouts();
        let client = SessionClient { stream: framed };
        match reply {
            HelloReply::Welcome {
                protocol,
                meta: welcome,
            } => Ok(Some(RawJoin::Welcomed {
                protocol,
                client,
                welcome,
            })),
            HelloReply::Refused(Refusal::ProtocolMismatch { min, max }) => {
                Ok(Some(RawJoin::ProtocolMismatch { client, min, max }))
            }
            HelloReply::Refused(Refusal::Rejected { code, message }) => {
                Ok(Some(RawJoin::Rejected { code, message }))
            }
        }
    }

    fn wait_for_old_daemon_exit(&self, deadline: Instant) -> Result<(), ConnectError> {
        let dir = self
            .auto_start
            .as_ref()
            .and_then(|auto| auto.resolve_dir(&self.socket));
        if let Some(dir) = dir {
            let lock_path = dir.join(DAEMON_LOCK_NAME);
            if lock_path.exists() {
                if !wait_for_release(&lock_path, deadline)? {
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

enum RawJoin<W, C> {
    Welcomed {
        protocol: Protocol,
        client: SessionClient<C>,
        welcome: W,
    },
    ProtocolMismatch {
        client: SessionClient<C>,
        min: Protocol,
        max: Protocol,
    },
    Rejected {
        code: String,
        message: String,
    },
}

/// 64 KiB buffered bidirectional session stream returned by [`Connector`].
#[derive(Debug)]
pub struct SessionClient<C = NdjsonCodec> {
    stream: FrameStream<C>,
}

impl<C: FrameCodec> SessionClient<C> {
    /// Sends one JSON frame with an optional write timeout.
    ///
    /// # Errors
    ///
    /// [`ConnectError`] on encoding, cap, timeout, or write failure.
    pub fn send<T: Serialize>(
        &mut self,
        message: &T,
        timeout: Option<Duration>,
    ) -> Result<(), ConnectError> {
        let deadline = timeout.map(|d| Instant::now() + d);
        self.stream
            .write_json(message, deadline)
            .map_err(map_frame_err)
    }

    /// Reads the next JSON frame with an optional read timeout.
    ///
    /// # Errors
    ///
    /// [`ConnectError::Closed`], [`ConnectError::Timeout`],
    /// [`ConnectError::FrameTooLarge`], [`ConnectError::InvalidFrame`], or
    /// [`ConnectError::Io`].
    pub fn recv<T: DeserializeOwned>(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<T, ConnectError> {
        let deadline = timeout.map(|d| Instant::now() + d);
        self.stream.read_json(deadline).map_err(map_frame_err)
    }

    /// Clones the write half into an independent [`FrameWriter`] while keeping
    /// buffered unread bytes intact on this reader.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if cloning the descriptor fails.
    pub fn clone_writer(&self) -> io::Result<FrameWriter<C>> {
        self.stream.clone_writer()
    }

    /// Shuts down both directions of the underlying socket.
    pub fn shutdown(&self) {
        self.stream.shutdown_both();
    }
}
