//! Zero-Tokio native kernel event loop (`kqueue(2)` on macOS, `epoll(7)` on
//! Linux).
//!
//! [`Poller`] multiplexes persistent file-descriptor readiness (including early
//! peer hangup via `EV_EOF` / `EPOLLRDHUP`), kernel signals (`EVFILT_SIGNAL` /
//! `signalfd(2)`), atomic-rename file watching (`O_EVTONLY` + `EVFILT_VNODE` /
//! `inotify(7)`), process exit notifications (`EVFILT_PROC` / `pidfd_open(2)`),
//! and macOS memory-pressure reclamation (`EVFILT_MEMORYSTATUS`) on one thread
//! with zero async runtime.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod backend;
#[cfg(target_os = "linux")]
#[path = "linux_ffi.rs"]
mod linux_ffi;
#[cfg(target_os = "macos")]
#[path = "macos_ffi.rs"]
mod macos_ffi;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;

use std::collections::HashMap;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fmt, io, mem, ops};

use crate::memory;

/// Caller-chosen opaque identifier attached to registered event sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(u64);

impl Token {
    /// Creates a [`Token`] wrapping `raw`.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw numeric identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Readiness interests registered on a file descriptor in [`Poller`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interest(u8);

impl Interest {
    /// Interest in readable readiness (and peer hangup / error).
    pub const READ: Self = Self(0b01);
    /// Interest in writable readiness (and peer hangup / error).
    pub const WRITE: Self = Self(0b10);
    /// Interest in both readable and writable readiness.
    pub const READ_WRITE: Self = Self(0b11);

    /// Whether readable interest is requested.
    #[must_use]
    pub const fn contains_read(self) -> bool {
        (self.0 & Self::READ.0) != 0
    }

    /// Whether writable interest is requested.
    #[must_use]
    pub const fn contains_write(self) -> bool {
        (self.0 & Self::WRITE.0) != 0
    }
}

impl ops::BitOr for Interest {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl ops::BitOrAssign for Interest {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Readiness flags reported for a file descriptor by [`Poller::wait`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "socket readiness reports four independent kernel flags"
)]
pub struct Readiness {
    /// Descriptor is readable without blocking.
    pub readable: bool,
    /// Descriptor is writable without blocking.
    pub writable: bool,
    /// Peer closed or half-closed the connection (`EV_EOF` / `EPOLLRDHUP` /
    /// `EPOLLHUP`).
    pub hangup: bool,
    /// Descriptor reported an error condition (`EV_ERROR` / `EPOLLERR`).
    pub error: bool,
}

/// Termination signals supported by [`Poller::watch_signals`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KernelSignal {
    /// `SIGINT` (interrupt).
    Int,
    /// `SIGTERM` (termination).
    Term,
}

/// Memory-pressure severity reported by macOS `EVFILT_MEMORYSTATUS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryPressureLevel {
    /// System memory pressure reached the warning threshold.
    Warn,
    /// System memory pressure reached the critical threshold.
    Critical,
}

/// Payload carried by each [`Event`] returned from [`Poller::wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    /// File-descriptor readiness update.
    Io(Readiness),
    /// Watched POSIX signal arrived.
    Signal(KernelSignal),
    /// Watched file was modified or atomically replaced after its debounce
    /// window.
    FileChanged,
    /// Watched process terminated.
    ProcessExited {
        /// Numeric PID of the exited process.
        pid: u32,
    },
    /// OS memory-pressure warning or critical notification.
    MemoryPressure(MemoryPressureLevel),
}

/// Single notification produced by [`Poller::wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Event {
    /// Token supplied when registering the source (`Token(0)` for signals).
    pub token: Token,
    /// Event payload.
    pub kind: EventKind,
}

/// Configuration for [`Poller::watch_file`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchOptions {
    /// Coalesce bursts of writes and atomic renames within this duration into
    /// one [`EventKind::FileChanged`] event. Defaults to `50 ms`;
    /// [`Duration::ZERO`] disables debouncing.
    pub debounce: Duration,
}

impl WatchOptions {
    /// Returns a copy with `debounce` overridden.
    #[must_use]
    pub const fn with_debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(50),
        }
    }
}

/// Handle returned by [`Poller::watch_file`] to cancel a file watch later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchId(u64);

impl WatchId {
    /// Returns the raw numeric watch identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

pub(super) enum RawEvent {
    Io {
        token: Token,
        readiness: Readiness,
    },
    Signal(KernelSignal),
    FileTouched(WatchId),
    ProcessExited {
        token: Token,
        pid: u32,
    },
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "constructed by macOS EVFILT_MEMORYSTATUS backend")
    )]
    MemoryPressure {
        token: Token,
        level: MemoryPressureLevel,
    },
}

#[derive(Debug)]
struct DebounceState {
    token: Token,
    debounce: Duration,
    due_at: Option<Instant>,
}

type PressureCallback = Box<dyn FnMut(MemoryPressureLevel) + Send>;

/// Persistent native kernel event loop (`kqueue(2)` on macOS, `epoll(7)` on
/// Linux).
pub struct Poller {
    backend: backend::Backend,
    next_watch_id: u64,
    debounces: HashMap<WatchId, DebounceState>,
    raw_scratch: Vec<RawEvent>,
    pressure_token: Option<Token>,
    pressure_callback: Option<PressureCallback>,
}

impl fmt::Debug for Poller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Poller")
            .field("watches", &self.debounces.len())
            .field(
                "watching_memory_pressure",
                &self.is_watching_memory_pressure(),
            )
            .field("has_pressure_callback", &self.pressure_callback.is_some())
            .finish_non_exhaustive()
    }
}

impl Poller {
    /// Creates a new close-on-exec kernel event poller.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if `kqueue(2)` or `epoll_create1(2)` fails.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            backend: backend::Backend::new()?,
            next_watch_id: 1,
            debounces: HashMap::new(),
            raw_scratch: Vec::with_capacity(64),
            pressure_token: None,
            pressure_callback: None,
        })
    }

    /// Registers `fd` for persistent readiness notifications tagged with
    /// `token`.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if kernel registration fails.
    pub fn register(
        &mut self,
        fd: BorrowedFd<'_>,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        self.backend.register(fd, token, interest)
    }

    /// Updates the readiness `interest` or `token` for an already-registered
    /// file descriptor.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if modifying kernel registration fails.
    pub fn reregister(
        &mut self,
        fd: BorrowedFd<'_>,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        self.backend.reregister(fd, token, interest)
    }

    /// Removes `fd` from the poller's interest set.
    ///
    /// Call before closing `fd` so the kernel releases its registration
    /// immediately.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if removal fails for a reason other than the
    /// descriptor already being unregistered.
    pub fn deregister(&mut self, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.backend.deregister(fd)
    }

    /// Watches the specified POSIX termination signals (`SIGINT`, `SIGTERM`)
    /// through `EVFILT_SIGNAL` on macOS or `signalfd(2)` on Linux.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if signal registration fails.
    pub fn watch_signals(&mut self, signals: &[KernelSignal]) -> io::Result<()> {
        self.backend.watch_signals(signals)
    }

    /// Watches `path` and its parent directory for modifications and atomic
    /// renames (`O_EVTONLY` + `EVFILT_VNODE` on macOS, `inotify(7)` on Linux).
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if the path has no file name, the parent
    /// directory cannot be opened, or kernel watch setup fails.
    pub fn watch_file(
        &mut self,
        path: impl AsRef<Path>,
        token: Token,
        options: WatchOptions,
    ) -> io::Result<WatchId> {
        let id = WatchId(self.next_watch_id);
        self.next_watch_id = self.next_watch_id.saturating_add(1);
        self.backend.watch_file(id, path.as_ref())?;
        self.debounces.insert(
            id,
            DebounceState {
                token,
                debounce: options.debounce,
                due_at: None,
            },
        );
        Ok(id)
    }

    /// Stops watching a file previously registered via [`Self::watch_file`].
    pub fn unwatch_file(&mut self, id: WatchId) {
        self.debounces.remove(&id);
        self.backend.unwatch_file(id);
    }

    /// Watches `pid` for process termination (`EVFILT_PROC` `NOTE_EXIT` on
    /// macOS, `pidfd_open(2)` on Linux).
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if `pid` cannot be watched (for example if the
    /// process already exited or `pid` is invalid).
    pub fn watch_process(&mut self, pid: u32, token: Token) -> io::Result<()> {
        self.backend.watch_process(pid, token)
    }

    /// Stops watching `pid` for process exit.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if deregistering the kernel process watch fails.
    pub fn unwatch_process(&mut self, pid: u32) -> io::Result<()> {
        self.backend.unwatch_process(pid)
    }

    /// Registers kernel memory-pressure notifications (`EVFILT_MEMORYSTATUS` on
    /// macOS) tagged with `token`.
    ///
    /// Returns `Ok(true)` when kernel memory-pressure monitoring is active and
    /// `Ok(false)` on platforms without `EVFILT_MEMORYSTATUS` (such as Linux).
    /// When pressure fires, [`Self::wait`] invokes [`memory::reclaim`] and any
    /// callback installed via [`Self::on_memory_pressure`] before emitting
    /// [`EventKind::MemoryPressure`].
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if registering the kernel filter fails.
    pub fn watch_memory_pressure(&mut self, token: Token) -> io::Result<bool> {
        let registered = self.backend.watch_memory_pressure(token)?;
        if registered {
            self.pressure_token = Some(token);
        }
        Ok(registered)
    }

    /// Whether kernel memory-pressure notifications are currently registered.
    #[must_use]
    pub const fn is_watching_memory_pressure(&self) -> bool {
        self.pressure_token.is_some()
    }

    /// Installs an optional callback invoked alongside [`memory::reclaim`]
    /// whenever a memory-pressure event arrives.
    pub fn on_memory_pressure(
        &mut self,
        callback: impl FnMut(MemoryPressureLevel) + Send + 'static,
    ) {
        self.pressure_callback = Some(Box::new(callback));
    }

    /// Waits for kernel events up to `timeout` (`None` waits indefinitely),
    /// clearing and populating `events` with every ready notification.
    ///
    /// Returns the number of events written into `events`.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if the underlying `kevent64` or `epoll_wait`
    /// call fails for a reason other than `EINTR`.
    pub fn wait(
        &mut self,
        events: &mut Vec<Event>,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        events.clear();
        let deadline = timeout.map(|dur| Instant::now() + dur);

        loop {
            let now = Instant::now();
            self.flush_due_debounces(now, events);
            if !events.is_empty() {
                return Ok(events.len());
            }

            let caller_remaining = match deadline {
                Some(limit) => {
                    let Some(left) = limit.checked_duration_since(now) else {
                        return Ok(0);
                    };
                    Some(left)
                }
                None => None,
            };

            let wait_for = self.effective_wait(now, caller_remaining);
            self.raw_scratch.clear();
            self.backend.wait(&mut self.raw_scratch, wait_for)?;

            let after = Instant::now();
            self.process_raw_events(after, events);
            self.flush_due_debounces(after, events);

            if !events.is_empty() {
                return Ok(events.len());
            }
            if let Some(limit) = deadline
                && after >= limit
            {
                return Ok(0);
            }
            if timeout == Some(Duration::ZERO) {
                return Ok(0);
            }
        }
    }

    fn effective_wait(&self, now: Instant, caller_remaining: Option<Duration>) -> Option<Duration> {
        let earliest_debounce = self
            .debounces
            .values()
            .filter_map(|state| state.due_at)
            .min()
            .map(|due| due.saturating_duration_since(now));

        match (caller_remaining, earliest_debounce) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn process_raw_events(&mut self, now: Instant, out: &mut Vec<Event>) {
        let mut raw = Vec::new();
        mem::swap(&mut raw, &mut self.raw_scratch);
        let mut emitted_watches: Vec<WatchId> = Vec::new();

        for item in raw.drain(..) {
            match item {
                RawEvent::Io { token, readiness } => {
                    out.push(Event {
                        token,
                        kind: EventKind::Io(readiness),
                    });
                }
                RawEvent::Signal(signal) => {
                    out.push(Event {
                        token: Token::new(0),
                        kind: EventKind::Signal(signal),
                    });
                }
                RawEvent::FileTouched(id) => {
                    if let Some(state) = self.debounces.get_mut(&id) {
                        if state.debounce.is_zero() {
                            if !emitted_watches.contains(&id) {
                                emitted_watches.push(id);
                                out.push(Event {
                                    token: state.token,
                                    kind: EventKind::FileChanged,
                                });
                            }
                        } else {
                            state.due_at = Some(now + state.debounce);
                        }
                    }
                }
                RawEvent::ProcessExited { token, pid } => {
                    out.push(Event {
                        token,
                        kind: EventKind::ProcessExited { pid },
                    });
                }
                RawEvent::MemoryPressure { token, level } => {
                    self.dispatch_memory_pressure(token, level, out);
                }
            }
        }

        self.raw_scratch = raw;
    }

    fn flush_due_debounces(&mut self, now: Instant, out: &mut Vec<Event>) {
        for state in self.debounces.values_mut() {
            if let Some(due) = state.due_at
                && now >= due
            {
                state.due_at = None;
                out.push(Event {
                    token: state.token,
                    kind: EventKind::FileChanged,
                });
            }
        }
    }

    pub(super) fn dispatch_memory_pressure(
        &mut self,
        token: Token,
        level: MemoryPressureLevel,
        out: &mut Vec<Event>,
    ) {
        memory::reclaim();
        if let Some(callback) = self.pressure_callback.as_mut() {
            callback(level);
        }
        out.push(Event {
            token,
            kind: EventKind::MemoryPressure(level),
        });
    }
}
