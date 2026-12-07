//! Per-connection state and bounded slot-keyed outbound queues for
//! [`super::Mux`].

use std::collections::VecDeque;
use std::fmt;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use unixd_os::activity::ActivityTransaction;
use unixd_protocol::{FrameBuffer, FrameCodec, Limits};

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

#[derive(Debug)]
pub(crate) enum Phase {
    Handshake { accepted_at: Instant },
    Refused { refused_at: Instant },
    Admitted { id: ClientId },
}

#[derive(Debug)]
pub(crate) struct Conn<C> {
    pub(crate) stream: UnixStream,
    pub(crate) buffer: FrameBuffer<C>,
    pub(crate) phase: Phase,
    pub(crate) closed: bool,
    pub(crate) want_write: bool,
    _activity: ActivityTransaction,
}

impl<C: FrameCodec> Conn<C> {
    pub(crate) fn new(stream: UnixStream, codec: C, limits: Limits) -> Self {
        Self {
            stream,
            buffer: FrameBuffer::with_codec(
                codec,
                limits.max_frame_bytes,
                limits.retained_buffer_bytes,
            ),
            phase: Phase::Handshake {
                accepted_at: Instant::now(),
            },
            closed: false,
            want_write: false,
            _activity: ActivityTransaction::begin(),
        }
    }
}

#[derive(Debug)]
struct Queued<M> {
    slot: Option<u64>,
    message: M,
}

/// Bounded per-client outbound message queue with lock-free slot-keyed
/// coalescing (no user closures ever run under the queue lock).
#[derive(Debug)]
pub(crate) struct OutboundQueue<M> {
    items: VecDeque<Queued<M>>,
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
        self.items.push_back(Queued {
            slot: None,
            message,
        });
        true
    }

    /// Replaces an existing queued frame tagged with `slot`, or skips once the
    /// queue passes half capacity, without marking the client overflowed.
    ///
    /// Returns `(client_alive, wake_needed)`.
    pub(crate) fn offer_coalesced(&mut self, slot: u64, message: M) -> (bool, bool) {
        if self.overflowed || self.close_requested {
            return (false, false);
        }
        if let Some(existing) = self.items.iter_mut().find(|item| item.slot == Some(slot)) {
            existing.message = message;
            return (true, true);
        }
        if self.items.len() >= (self.cap / 2).max(1) {
            return (true, false);
        }
        self.items.push_back(Queued {
            slot: Some(slot),
            message,
        });
        (true, true)
    }

    pub(crate) fn pop_front(&mut self) -> Option<M> {
        self.items.pop_front().map(|item| item.message)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}
