//! Per-connection state and bounded outbound queues for [`super::Mux`].

use std::collections::VecDeque;
use std::fmt;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use crate::Limits;
use crate::frame::FrameBuffer;

/// Unique identifier for an admitted client within one daemon run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(u64);

impl ClientId {
    pub(crate) const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Raw numeric identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "client-{}", self.0)
    }
}

/// Lifecycle phase of a multiplexed client socket.
#[derive(Debug)]
pub(crate) enum Phase {
    /// Accepted, awaiting its initial `Hello` frame.
    Handshake { accepted_at: Instant },
    /// Handshake was refused; flushing the `Refused` frame before closing.
    Refused { refused_at: Instant },
    /// Handshake succeeded; exchanging typed messages.
    Admitted { id: ClientId },
}

/// One client socket managed by the `poll` loop.
#[derive(Debug)]
pub(crate) struct Conn {
    pub(crate) stream: UnixStream,
    pub(crate) buffer: FrameBuffer,
    pub(crate) phase: Phase,
    pub(crate) closed: bool,
}

impl Conn {
    pub(crate) fn new(stream: UnixStream, limits: Limits) -> Self {
        Self {
            stream,
            buffer: FrameBuffer::new(limits.max_frame_bytes, limits.retained_buffer_bytes),
            phase: Phase::Handshake {
                accepted_at: Instant::now(),
            },
            closed: false,
        }
    }
}

/// Bounded per-client outbound message queue stored in shared hub state.
#[derive(Debug)]
pub(crate) struct OutboundQueue<M> {
    items: VecDeque<M>,
    cap: usize,
    pub(crate) overflowed: bool,
    pub(crate) close_requested: bool,
}

impl<M> OutboundQueue<M> {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            items: VecDeque::new(),
            cap: cap.max(1),
            overflowed: false,
            close_requested: false,
        }
    }

    pub(crate) fn push(&mut self, message: M) -> bool {
        if self.overflowed || self.close_requested {
            return false;
        }
        if self.items.len() >= self.cap {
            self.overflowed = true;
            self.items.clear();
            return false;
        }
        self.items.push_back(message);
        true
    }

    /// Replaces an existing queued frame matching `matches`, or drops this
    /// intermediate snapshot if the queue is already at least half full,
    /// without marking the client overflowed.
    ///
    /// Returns `(client_alive, wake_needed)`.
    pub(crate) fn offer_coalesced(
        &mut self,
        mut matches: impl FnMut(&M) -> bool,
        message: M,
    ) -> (bool, bool) {
        if self.overflowed || self.close_requested {
            return (false, false);
        }
        if let Some(slot) = self.items.iter_mut().find(|existing| matches(existing)) {
            *slot = message;
            return (true, true);
        }
        if self.items.len() >= (self.cap / 2).max(1) {
            return (true, false);
        }
        self.items.push_back(message);
        (true, true)
    }

    pub(crate) fn pop_front(&mut self) -> Option<M> {
        self.items.pop_front()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}
