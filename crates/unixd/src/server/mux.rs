//! Single-threaded `rustix::event::poll` multiplexer for persistent
//! bidirectional NDJSON sessions.

use std::fmt;
use std::io::{self, ErrorKind};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use rustix::event::{PollFlags, Timespec};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::conn::{ClientId, Conn, Phase};
use super::hub::{HubHandle, lock};
use super::poll::{drain_wake, duration_to_timespec, poll_drain, poll_once};
use super::startup::{BoundListener, ListenerGuard, ListenerSource, StartupError};
use crate::platform::memory;
use crate::platform::signal::SignalPipe;
use crate::platform::sys::{own_uid, peer_uid};
use crate::wire::{Hello, HelloReply, Protocol};
use crate::{Lifecycle, Limits, Shutdown};

/// Returned by [`SessionHandler::on_connect`] to reject a client during
/// handshake with [`HelloReply::Refused`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refuse;

/// Application callbacks invoked on the [`Mux`] event thread.
///
/// Handlers should stay fast and non-blocking: offload heavy or blocking work
/// to a fixed worker pool and send results back through [`HubHandle`].
pub trait SessionHandler {
    /// Caller metadata carried in [`Hello::meta`].
    type HelloMeta: DeserializeOwned;
    /// Caller metadata returned in [`HelloReply::Welcome`].
    type WelcomeMeta: Serialize;
    /// Messages sent by an admitted client.
    type ClientMsg: DeserializeOwned;
    /// Messages pushed by the daemon to clients.
    type ServerMsg: Serialize + Send + 'static;

    /// Called once a client passes peer-UID and [`Protocol`] checks.
    ///
    /// # Errors
    ///
    /// Return `Err(`[`Refuse`]`)` to send [`HelloReply::Refused`] and close the
    /// connection.
    fn on_connect(
        &mut self,
        hub: &HubHandle<Self::ServerMsg>,
        id: ClientId,
        meta: Self::HelloMeta,
    ) -> Result<Self::WelcomeMeta, Refuse>;

    /// Called for each decoded frame received from an admitted client.
    fn on_message(
        &mut self,
        hub: &HubHandle<Self::ServerMsg>,
        id: ClientId,
        message: Self::ClientMsg,
    );

    /// Called when an admitted client disconnects or is dropped for overflow.
    fn on_disconnect(&mut self, _hub: &HubHandle<Self::ServerMsg>, _id: ClientId) {}

    /// Called when the last admitted client disconnects and the daemon enters
    /// an idle state.
    fn on_idle(&mut self, _hub: &HubHandle<Self::ServerMsg>) {}

    /// Called once shutdown begins, before the drain grace window starts.
    fn on_drain(&mut self, _hub: &HubHandle<Self::ServerMsg>) {}
}

/// Single-threaded `rustix::event::poll` server for persistent bidirectional
/// NDJSON sessions.
pub struct Mux<H: SessionHandler> {
    handler: H,
    protocol: Protocol,
    limits: Limits,
    lifecycle: Lifecycle,
    hub: HubHandle<H::ServerMsg>,
    wake_rx: UnixStream,
    expected_uid: u32,
}

impl<H: SessionHandler> fmt::Debug for Mux<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mux")
            .field("protocol", &self.protocol)
            .field("limits", &self.limits)
            .field("lifecycle", &self.lifecycle)
            .finish_non_exhaustive()
    }
}

impl<H: SessionHandler> Mux<H> {
    /// Creates a new multiplexer. Call [`Mux::hub`] before [`Mux::run`] to
    /// pass a [`HubHandle`] to background worker or feed threads.
    ///
    /// # Errors
    ///
    /// An I/O error if the internal wakeup socket pair cannot be created.
    pub fn new(
        handler: H,
        protocol: Protocol,
        limits: Limits,
        lifecycle: Lifecycle,
        shutdown: Shutdown,
    ) -> io::Result<Self> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        shutdown.register_waker(wake_tx.try_clone()?);
        let hub = HubHandle::new(limits.client_queue, wake_tx, shutdown);
        Ok(Self {
            handler,
            protocol,
            limits,
            lifecycle,
            hub,
            wake_rx,
            expected_uid: own_uid(),
        })
    }

    /// Returns a cloneable [`HubHandle`] for pushing messages or requesting
    /// shutdown from other threads.
    #[must_use]
    pub fn hub(&self) -> HubHandle<H::ServerMsg> {
        self.hub.clone()
    }

    /// Overrides the expected peer UID (for testing peer rejection).
    #[doc(hidden)]
    #[must_use]
    pub const fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = uid;
        self
    }

    /// Acquires the listener from `source` and serves until `SIGINT`,
    /// `SIGTERM`, [`Shutdown::request`], [`HubHandle::shutdown`], or
    /// [`Lifecycle::idle_timeout`] triggers a drain.
    ///
    /// # Errors
    ///
    /// [`StartupError`] if acquiring the listener or installing signal
    /// handlers fails.
    pub fn run(self, source: ListenerSource) -> Result<(), StartupError> {
        let bound = source.bind()?;
        self.run_bound(bound)
    }

    /// Serves an already-acquired [`BoundListener`].
    ///
    /// # Errors
    ///
    /// [`StartupError`] if installing signal handlers fails.
    pub fn run_bound(mut self, bound: BoundListener) -> Result<(), StartupError> {
        let (listener, _guard): (UnixListener, ListenerGuard) = bound.into_parts();
        let mut signals = SignalPipe::install()?;
        let mut conns: Vec<Conn> = Vec::new();
        let mut idle_since: Option<Instant> = Some(Instant::now());

        loop {
            drain_wake(&mut self.wake_rx);
            if signals.drain() || self.hub.inner.shutdown.is_requested() {
                break;
            }
            self.pump_outbound(&mut conns, &mut idle_since);
            if self.hub.inner.shutdown.is_requested() {
                break;
            }
            if let Some(since) = idle_since
                && !self.lifecycle.idle_timeout.is_zero()
                && since.elapsed() >= self.lifecycle.idle_timeout
            {
                break;
            }
            let timeout = self.next_timeout(&conns, idle_since);
            let (listener_ready, signal_ready, events) = poll_once(
                Some(&listener),
                &self.wake_rx,
                &signals,
                &conns,
                timeout.as_ref(),
            );
            if signal_ready && signals.drain() {
                break;
            }
            if listener_ready {
                self.accept_all(&listener, &mut conns, &mut idle_since);
            }
            self.process_events(&mut conns, &events);
            self.expire_transients(&mut conns);
            self.pump_outbound(&mut conns, &mut idle_since);
        }

        drop(listener);
        self.handler.on_drain(&self.hub);
        self.drain_connections(&mut conns);
        Ok(())
    }

    fn accept_all(
        &self,
        listener: &UnixListener,
        conns: &mut Vec<Conn>,
        idle_since: &mut Option<Instant>,
    ) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if peer_uid(&stream).ok() != Some(self.expected_uid) {
                        drop(stream);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_ok() {
                        conns.push(Conn::new(stream, self.limits));
                        *idle_since = None;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn process_events(&mut self, conns: &mut [Conn], events: &[PollFlags]) {
        for (index, &revents) in events.iter().enumerate() {
            let Some(conn) = conns.get_mut(index) else {
                break;
            };
            if revents.contains(PollFlags::OUT) && conn.buffer.flush_nonblocking(&mut conn.stream) {
                conn.closed = true;
            }
            if !conn.closed && revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                let outcome = conn.buffer.read_nonblocking(&mut conn.stream);
                if outcome.oversize {
                    conn.closed = true;
                } else {
                    for line in outcome.lines {
                        self.handle_line(conn, &line);
                        if conn.closed {
                            break;
                        }
                    }
                    if outcome.closed {
                        conn.closed = true;
                    }
                }
            }
            if revents.intersects(PollFlags::ERR | PollFlags::NVAL) {
                conn.closed = true;
            }
        }
    }

    fn handle_line(&mut self, conn: &mut Conn, line: &[u8]) {
        match conn.phase {
            Phase::Handshake { accepted_at: _ } => self.handle_handshake(conn, line),
            Phase::Refused { refused_at: _ } => {
                conn.closed = true;
            }
            Phase::Admitted { id } => {
                let Ok(message) = serde_json::from_slice::<H::ClientMsg>(line) else {
                    conn.closed = true;
                    return;
                };
                self.handler.on_message(&self.hub, id, message);
            }
        }
    }

    fn handle_handshake(&mut self, conn: &mut Conn, line: &[u8]) {
        let Ok(hello) = serde_json::from_slice::<Hello<H::HelloMeta>>(line) else {
            conn.closed = true;
            return;
        };
        if hello.protocol != self.protocol {
            self.send_refused(conn);
            return;
        }
        let id = lock(&self.hub.inner.state).admit();
        if let Ok(welcome) = self.handler.on_connect(&self.hub, id, hello.meta) {
            let reply = HelloReply::Welcome(welcome);
            if !conn.buffer.queue_json(&reply) {
                lock(&self.hub.inner.state).clients.remove(&id);
                conn.closed = true;
                return;
            }
            conn.phase = Phase::Admitted { id };
        } else {
            lock(&self.hub.inner.state).clients.remove(&id);
            self.send_refused(conn);
        }
    }

    fn send_refused(&self, conn: &mut Conn) {
        let reply: HelloReply<()> = HelloReply::Refused {
            protocol: self.protocol,
        };
        let _ = conn.buffer.queue_json(&reply);
        let _ = conn.buffer.flush_nonblocking(&mut conn.stream);
        conn.phase = Phase::Refused {
            refused_at: Instant::now(),
        };
    }

    fn expire_transients(&self, conns: &mut [Conn]) {
        let cap = self.limits.handshake_timeout;
        if cap.is_zero() {
            return;
        }
        for conn in conns {
            match conn.phase {
                Phase::Handshake { accepted_at } if accepted_at.elapsed() >= cap => {
                    conn.closed = true;
                }
                Phase::Refused { refused_at }
                    if !conn.buffer.has_pending_write() || refused_at.elapsed() >= cap =>
                {
                    conn.closed = true;
                }
                Phase::Handshake { accepted_at: _ }
                | Phase::Refused { refused_at: _ }
                | Phase::Admitted { id: _ } => {}
            }
        }
    }

    fn pump_outbound(&mut self, conns: &mut Vec<Conn>, idle_since: &mut Option<Instant>) {
        loop {
            let more = self.stage_outbound(conns);
            let disconnected = self.flush_and_prune(conns);
            for id in disconnected {
                self.handler.on_disconnect(&self.hub, id);
            }
            if conns.is_empty() && idle_since.is_none() {
                *idle_since = Some(Instant::now());
                self.handler.on_idle(&self.hub);
                if self.lifecycle.reclaim_on_idle {
                    memory::reclaim();
                }
            }
            let any_room = conns
                .iter()
                .any(|conn| conn.buffer.pending_write_len() < self.limits.retained_buffer_bytes);
            if !more || !any_room {
                break;
            }
        }
    }

    fn stage_outbound(&self, conns: &mut [Conn]) -> bool {
        let mut state = lock(&self.hub.inner.state);
        let mut more = false;
        for conn in conns {
            let Phase::Admitted { id } = conn.phase else {
                continue;
            };
            let Some(queue) = state.clients.get_mut(&id) else {
                conn.closed = true;
                continue;
            };
            if queue.overflowed {
                conn.closed = true;
                continue;
            }
            while conn.buffer.pending_write_len() < self.limits.retained_buffer_bytes
                && let Some(message) = queue.pop_front()
            {
                if !conn.buffer.queue_json(&message) {
                    conn.closed = true;
                    break;
                }
            }
            if !queue.is_empty() {
                more = true;
            } else if queue.close_requested && !conn.buffer.has_pending_write() {
                conn.closed = true;
            }
        }
        more
    }

    fn flush_and_prune(&self, conns: &mut Vec<Conn>) -> Vec<ClientId> {
        let mut disconnected = Vec::new();
        let mut index = 0;
        while index < conns.len() {
            let conn = &mut conns[index];
            if conn.buffer.has_pending_write() && conn.buffer.flush_nonblocking(&mut conn.stream) {
                conn.closed = true;
            }
            if matches!(conn.phase, Phase::Refused { refused_at: _ })
                && !conn.buffer.has_pending_write()
            {
                conn.closed = true;
            }
            if conn.closed {
                let removed = conns.swap_remove(index);
                if let Phase::Admitted { id } = removed.phase {
                    lock(&self.hub.inner.state).clients.remove(&id);
                    disconnected.push(id);
                }
            } else {
                index += 1;
            }
        }
        disconnected
    }

    fn drain_connections(&mut self, conns: &mut Vec<Conn>) {
        let deadline = Instant::now() + self.lifecycle.drain_timeout;
        let mut dummy_idle = None;
        while !conns.is_empty() {
            self.pump_outbound(conns, &mut dummy_idle);
            if conns.is_empty() {
                break;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            let timeout = duration_to_timespec(left);
            let events = poll_drain(&self.wake_rx, conns, Some(&timeout));
            self.process_events(conns, &events);
        }
        let remaining: Vec<ClientId> = conns
            .drain(..)
            .filter_map(|conn| match conn.phase {
                Phase::Admitted { id } => Some(id),
                Phase::Handshake { accepted_at: _ } | Phase::Refused { refused_at: _ } => None,
            })
            .collect();
        for id in remaining {
            lock(&self.hub.inner.state).clients.remove(&id);
            self.handler.on_disconnect(&self.hub, id);
        }
    }

    fn next_timeout(&self, conns: &[Conn], idle_since: Option<Instant>) -> Option<Timespec> {
        let mut soonest: Option<Duration> = None;
        if let Some(since) = idle_since
            && !self.lifecycle.idle_timeout.is_zero()
        {
            soonest = Some(self.lifecycle.idle_timeout.saturating_sub(since.elapsed()));
        }
        let hs = self.limits.handshake_timeout;
        if !hs.is_zero() {
            for conn in conns {
                let elapsed = match conn.phase {
                    Phase::Handshake { accepted_at } => Some(accepted_at.elapsed()),
                    Phase::Refused { refused_at } => Some(refused_at.elapsed()),
                    Phase::Admitted { id: _ } => None,
                };
                if let Some(elapsed) = elapsed {
                    let left = hs.saturating_sub(elapsed);
                    soonest = Some(soonest.map_or(left, |cur| cur.min(left)));
                }
            }
        }
        soonest.map(duration_to_timespec)
    }
}
