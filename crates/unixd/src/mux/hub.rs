//! Shared client queue state and thread-safe, deadlock-free [`HubHandle`] for
//! [`super::Mux`].

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher as _};
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use unixd_os::shutdown::Shutdown;

use super::conn::{ClientId, OutboundQueue};

pub(crate) struct SharedState<M> {
    pub(crate) clients: HashMap<ClientId, OutboundQueue<M>>,
    next_id: u64,
    queue_cap: usize,
}

impl<M> SharedState<M> {
    pub(crate) fn new(queue_cap: usize) -> Self {
        Self {
            clients: HashMap::new(),
            next_id: 1,
            queue_cap,
        }
    }

    pub(crate) fn admit(&mut self) -> ClientId {
        let id = ClientId::new(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.clients.insert(id, OutboundQueue::new(self.queue_cap));
        id
    }
}

pub(crate) struct HubInner<M> {
    pub(crate) state: Mutex<SharedState<M>>,
    wake: Mutex<UnixStream>,
    pub(crate) shutdown: Shutdown,
}

/// Thread-safe handle for pushing frames to connected clients and requesting
/// daemon shutdown from any worker or feed thread.
///
/// Never invokes caller closures while holding its internal mutex.
pub struct HubHandle<M> {
    pub(crate) inner: Arc<HubInner<M>>,
}

impl<M> Clone for HubHandle<M> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<M> fmt::Debug for HubHandle<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubHandle")
            .field("clients", &self.client_count())
            .finish_non_exhaustive()
    }
}

impl<M> HubHandle<M> {
    pub(crate) fn new(queue_cap: usize, wake_tx: UnixStream, shutdown: Shutdown) -> Self {
        Self {
            inner: Arc::new(HubInner {
                state: Mutex::new(SharedState::new(queue_cap)),
                wake: Mutex::new(wake_tx),
                shutdown,
            }),
        }
    }

    /// Queues `message` for `id`. Returns `false` if the client is gone or its
    /// outbound queue overflowed.
    pub fn send(&self, id: ClientId, message: M) -> bool {
        let ok = lock(&self.inner.state)
            .clients
            .get_mut(&id)
            .is_some_and(|queue| queue.push(message));
        self.wake();
        ok
    }

    /// Offers a replaceable snapshot tagged with `slot` (such as a file path
    /// or view key) without disconnecting a slow reader: replaces any queued
    /// frame for the same `slot`, or skips once the queue passes half
    /// capacity.
    ///
    /// Computes the slot hash outside the internal lock so no caller `Hash`
    /// impl runs under the mutex.
    pub fn offer_coalesced(&self, id: ClientId, slot: impl Hash, message: M) -> bool {
        let mut hasher = DefaultHasher::new();
        slot.hash(&mut hasher);
        let key = hasher.finish();
        let (alive, wake) = lock(&self.inner.state)
            .clients
            .get_mut(&id)
            .map_or((false, false), |queue| queue.offer_coalesced(key, message));
        if wake {
            self.wake();
        }
        alive
    }

    /// Queues a clone of `message` for every currently admitted client.
    pub fn broadcast(&self, message: &M)
    where
        M: Clone,
    {
        let mut state = lock(&self.inner.state);
        for queue in state.clients.values_mut() {
            let _ = queue.push(message.clone());
        }
        drop(state);
        self.wake();
    }

    /// Queues a clone of `message` for every admitted client accepted by
    /// `predicate`. Evaluates `predicate` outside the internal mutex so
    /// re-entrant calls into `HubHandle` cannot deadlock.
    pub fn send_matching(&self, mut predicate: impl FnMut(ClientId) -> bool, message: &M)
    where
        M: Clone,
    {
        let snapshot: Vec<ClientId> = lock(&self.inner.state).clients.keys().copied().collect();
        let targets: Vec<ClientId> = snapshot.into_iter().filter(|&id| predicate(id)).collect();
        if targets.is_empty() {
            return;
        }
        let mut state = lock(&self.inner.state);
        for id in targets {
            if let Some(queue) = state.clients.get_mut(&id) {
                let _ = queue.push(message.clone());
            }
        }
        drop(state);
        self.wake();
    }

    /// Requests that the `poll` loop close `id` once queued writes finish.
    pub fn close(&self, id: ClientId) {
        if let Some(queue) = lock(&self.inner.state).clients.get_mut(&id) {
            queue.close_requested = true;
        }
        self.wake();
    }

    /// Signals the daemon to drain and exit.
    pub fn shutdown(&self) {
        self.inner.shutdown.request();
        self.wake();
    }

    /// Number of currently admitted clients.
    #[must_use]
    pub fn client_count(&self) -> usize {
        lock(&self.inner.state).clients.len()
    }

    fn wake(&self) {
        let mut wake = lock(&self.inner.wake);
        let _ = wake.write(&[1_u8]);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
