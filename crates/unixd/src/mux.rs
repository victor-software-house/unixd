//! Single-threaded `rustix::event::poll` multiplexer for persistent
//! bidirectional sessions.

mod conn;
mod hub;
mod poll;

use std::fmt;
use std::io::{self, ErrorKind};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

pub use conn::ClientId;
use conn::{Conn, Phase};
pub use hub::HubHandle;
use hub::lock;
use poll::{PollScratch, drain_wake, duration_to_timespec};
use rustix::event::{PollFlags, Timespec};
use serde::Serialize;
use serde::de::DeserializeOwned;
use unixd_os::identity::{PeerPolicy, authorize_peer};
use unixd_os::memory;
use unixd_os::shutdown::{Shutdown, WakeGuard};
use unixd_protocol::{
    FrameCodec, Hello, HelloReply, Lifecycle, Limits, NdjsonCodec, Negotiation, Protocol,
    ProtocolRange, Refusal,
};

use crate::signal::SignalPipe;
use crate::startup::{BoundListener, ListenerGuard, ListenerSource, StartupError};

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

    /// Called once a client passes peer-UID and [`ProtocolRange`] checks.
    ///
    /// # Errors
    ///
    /// Return `Err(`[`Refusal`]`)` to send [`HelloReply::Refused`] and close
    /// the connection.
    fn on_connect(
        &mut self,
        hub: &HubHandle<Self::ServerMsg>,
        id: ClientId,
        protocol: Protocol,
        meta: Self::HelloMeta,
    ) -> Result<Self::WelcomeMeta, Refusal>;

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
/// sessions.
pub struct Mux<H: SessionHandler, C = NdjsonCodec> {
    handler: H,
    protocols: ProtocolRange,
    codec: C,
    limits: Limits,
    lifecycle: Lifecycle,
    hub: HubHandle<H::ServerMsg>,
    wake_rx: UnixStream,
    _wake_guard: WakeGuard,
    peer_policy: PeerPolicy,
}

impl<H: SessionHandler, C: fmt::Debug> fmt::Debug for Mux<H, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mux")
            .field("protocols", &self.protocols)
            .field("codec", &self.codec)
            .field("limits", &self.limits)
            .field("lifecycle", &self.lifecycle)
            .finish_non_exhaustive()
    }
}

impl<H: SessionHandler> Mux<H, NdjsonCodec> {
    /// Creates an NDJSON multiplexer accepting `protocols`. Call [`Self::hub`]
    /// before [`Self::run`] to share [`HubHandle`] with worker threads.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if the internal wakeup socket pair cannot be
    /// created.
    pub fn new(
        handler: H,
        protocols: impl Into<ProtocolRange>,
        limits: Limits,
        lifecycle: Lifecycle,
        shutdown: Shutdown,
    ) -> io::Result<Self> {
        Self::with_codec(handler, protocols, NdjsonCodec, limits, lifecycle, shutdown)
    }
}

impl<H: SessionHandler, C: FrameCodec> Mux<H, C> {
    /// Creates a multiplexer using a custom [`FrameCodec`].
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if the internal wakeup socket pair cannot be
    /// created.
    pub fn with_codec(
        handler: H,
        protocols: impl Into<ProtocolRange>,
        codec: C,
        limits: Limits,
        lifecycle: Lifecycle,
        shutdown: Shutdown,
    ) -> io::Result<Self> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        let wake_guard = shutdown.register_pipe(wake_tx.try_clone()?);
        let hub = HubHandle::new(limits.client_queue, wake_tx, shutdown);
        Ok(Self {
            handler,
            protocols: protocols.into(),
            codec,
            limits,
            lifecycle,
            hub,
            wake_rx,
            _wake_guard: wake_guard,
            peer_policy: PeerPolicy::SameUid,
        })
    }

    /// Returns a cloneable [`HubHandle`] for pushing messages or requesting
    /// shutdown from other threads.
    #[must_use]
    pub fn hub(&self) -> HubHandle<H::ServerMsg> {
        self.hub.clone()
    }

    /// Configures the [`PeerPolicy`] evaluated against every accepted peer
    /// before reading any frame.
    #[must_use]
    pub fn with_peer_policy(mut self, policy: PeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    /// Overrides the expected peer UID (for testing peer rejection).
    #[doc(hidden)]
    #[must_use]
    pub fn with_expected_uid(mut self, uid: u32) -> Self {
        self.peer_policy = PeerPolicy::Uid(uid);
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
        let mut conns: Vec<Conn<C>> = Vec::new();
        let mut scratch = PollScratch::new();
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
            let (listener_ready, signal_ready) = scratch.poll_once(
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
            self.process_events(&mut conns, scratch.events());
            self.expire_transients(&mut conns);
            self.pump_outbound(&mut conns, &mut idle_since);
        }

        drop(listener);
        self.handler.on_drain(&self.hub);
        self.drain_connections(&mut conns, &mut scratch);
        Ok(())
    }

    fn accept_all(
        &self,
        listener: &UnixListener,
        conns: &mut Vec<Conn<C>>,
        idle_since: &mut Option<Instant>,
    ) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if authorize_peer(&stream, &self.peer_policy).is_err() {
                        #[cfg(feature = "tracing")]
                        tracing::debug!("unixd.mux.peer_rejected");
                        drop(stream);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_ok() {
                        conns.push(Conn::new(stream, self.codec.clone(), self.limits));
                        *idle_since = None;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn process_events(&mut self, conns: &mut [Conn<C>], events: &[PollFlags]) {
        for (index, &revents) in events.iter().enumerate() {
            let Some(conn) = conns.get_mut(index) else {
                break;
            };
            if revents.contains(PollFlags::OUT)
                && conn.buffer.flush_nonblocking(&mut conn.stream).closed
            {
                conn.closed = true;
            }
            if !conn.closed && revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                let outcome = conn.buffer.read_nonblocking(&mut conn.stream);
                if outcome.oversize {
                    conn.closed = true;
                } else {
                    for frame in outcome.frames {
                        self.handle_frame(conn, &frame);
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

    fn handle_frame(&mut self, conn: &mut Conn<C>, frame: &[u8]) {
        match conn.phase {
            Phase::Handshake { accepted_at: _ } => self.handle_handshake(conn, frame),
            Phase::Refused { refused_at: _ } => {
                conn.closed = true;
            }
            Phase::Admitted { id } => {
                let Ok(message) = serde_json::from_slice::<H::ClientMsg>(frame) else {
                    #[cfg(feature = "tracing")]
                    tracing::debug!(client = id.get(), "unixd.mux.bad_frame");
                    conn.closed = true;
                    return;
                };
                self.handler.on_message(&self.hub, id, message);
            }
        }
    }

    fn handle_handshake(&mut self, conn: &mut Conn<C>, frame: &[u8]) {
        let Ok(hello) = serde_json::from_slice::<Hello<H::HelloMeta>>(frame) else {
            conn.closed = true;
            return;
        };
        let admitted_protocol = match self.protocols.negotiate(hello.protocol) {
            Negotiation::Admitted(protocol) => protocol,
            Negotiation::ClientOlder | Negotiation::ClientNewer => {
                Self::send_refused(conn, Refusal::protocol_mismatch(self.protocols));
                return;
            }
        };
        let id = lock(&self.hub.inner.state).admit();
        match self
            .handler
            .on_connect(&self.hub, id, admitted_protocol, hello.meta)
        {
            Ok(welcome) => {
                let reply = HelloReply::Welcome {
                    protocol: admitted_protocol,
                    meta: welcome,
                };
                if !conn.buffer.queue_json(&reply) {
                    lock(&self.hub.inner.state).clients.remove(&id);
                    conn.closed = true;
                    return;
                }
                conn.phase = Phase::Admitted { id };
            }
            Err(refusal) => {
                lock(&self.hub.inner.state).clients.remove(&id);
                Self::send_refused(conn, refusal);
            }
        }
    }

    fn send_refused(conn: &mut Conn<C>, refusal: Refusal) {
        let reply: HelloReply<()> = HelloReply::Refused(refusal);
        let _ = conn.buffer.queue_json(&reply);
        let _ = conn.buffer.flush_nonblocking(&mut conn.stream);
        conn.phase = Phase::Refused {
            refused_at: Instant::now(),
        };
    }

    fn expire_transients(&self, conns: &mut [Conn<C>]) {
        let cap = self.limits.handshake_timeout;
        if cap.is_zero() {
            return;
        }
        for conn in conns {
            let expired = match conn.phase {
                Phase::Handshake { accepted_at } => accepted_at.elapsed() >= cap,
                Phase::Refused { refused_at } => {
                    !conn.buffer.has_pending_write() || refused_at.elapsed() >= cap
                }
                Phase::Admitted { id: _ } => false,
            };
            if expired {
                conn.closed = true;
            }
        }
    }

    /// Stages queued frames into connection buffers and flushes them. Loops
    /// strictly while forward progress occurs (`staged > 0` and
    /// `wrote_bytes > 0`) so a stalled client beside an idle client never
    /// livelocks.
    fn pump_outbound(&mut self, conns: &mut Vec<Conn<C>>, idle_since: &mut Option<Instant>) {
        loop {
            let (staged_any, more_queued) = self.stage_outbound(conns);
            let (wrote_bytes, disconnected) = self.flush_and_prune(conns);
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
            if !more_queued || !staged_any || wrote_bytes == 0 {
                break;
            }
        }
    }

    fn stage_outbound(&self, conns: &mut [Conn<C>]) -> (bool, bool) {
        let mut state = lock(&self.hub.inner.state);
        let mut staged_any = false;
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
                #[cfg(feature = "tracing")]
                tracing::debug!(client = id.get(), "unixd.mux.client_overflow");
                conn.closed = true;
                continue;
            }
            while conn.buffer.pending_write_len() < self.limits.retained_buffer_bytes
                && let Some(message) = queue.pop_front()
            {
                staged_any = true;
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
        (staged_any, more)
    }

    fn flush_and_prune(&self, conns: &mut Vec<Conn<C>>) -> (usize, Vec<ClientId>) {
        let mut total_wrote: usize = 0;
        let mut disconnected = Vec::new();
        let mut index = 0;
        while index < conns.len() {
            let conn = &mut conns[index];
            if conn.buffer.has_pending_write() {
                let flushed = conn.buffer.flush_nonblocking(&mut conn.stream);
                total_wrote = total_wrote.saturating_add(flushed.wrote_bytes);
                if flushed.closed {
                    conn.closed = true;
                }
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
        (total_wrote, disconnected)
    }

    fn drain_connections(&mut self, conns: &mut Vec<Conn<C>>, scratch: &mut PollScratch) {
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
            scratch.poll_drain(&self.wake_rx, conns, Some(&timeout));
            self.process_events(conns, scratch.events());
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

    fn next_timeout(&self, conns: &[Conn<C>], idle_since: Option<Instant>) -> Option<Timespec> {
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
