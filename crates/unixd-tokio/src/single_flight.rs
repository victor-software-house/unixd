//! Lock-safe async single-flight deduplication on Tokio.
//!
//! Unlike naive implementations, [`AsyncSingleFlight::run`] and
//! [`AsyncSingleFlight::trigger`] never evaluate caller closures or construct
//! futures while holding the internal mutex, and remove the flight key via
//! [`DropGuard`] even if the spawned task panics or is aborted.

use std::{
    collections::HashMap,
    error::Error,
    fmt,
    hash::Hash,
    mem::DropGuard,
    sync::{Arc, Mutex, PoisonError},
};

use tokio::sync::watch;

/// Why a shared [`AsyncSingleFlight::run`] failed. Every caller joining the
/// flight receives the same error.
#[derive(Debug)]
pub enum AsyncFlightError<E> {
    /// The work returned this error.
    Failed(Arc<E>),
    /// The spawned work task panicked or was cancelled.
    Panicked,
}

impl<E> Clone for AsyncFlightError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Failed(error) => Self::Failed(Arc::clone(error)),
            Self::Panicked => Self::Panicked,
        }
    }
}

impl<E: fmt::Display> fmt::Display for AsyncFlightError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::Panicked => f.write_str("the shared async work panicked"),
        }
    }
}

impl<E: Error + 'static> Error for AsyncFlightError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::Panicked => None,
        }
    }
}

type WatchTx<T, E> = watch::Sender<Option<Result<T, AsyncFlightError<E>>>>;
type WatchRx<T, E> = watch::Receiver<Option<Result<T, AsyncFlightError<E>>>>;

/// Deduplicates concurrent async calls with the same key on Tokio.
///
/// The work runs inside its own spawned task so dropping the leader caller
/// never cancels the flight for waiting followers.
pub struct AsyncSingleFlight<K, T, E> {
    flights: Arc<Mutex<HashMap<K, WatchRx<T, E>>>>,
}

impl<K, T, E> Clone for AsyncSingleFlight<K, T, E> {
    fn clone(&self) -> Self {
        Self {
            flights: Arc::clone(&self.flights),
        }
    }
}

impl<K, T, E> Default for AsyncSingleFlight<K, T, E> {
    fn default() -> Self {
        Self {
            flights: Arc::default(),
        }
    }
}

impl<K, T, E> fmt::Debug for AsyncSingleFlight<K, T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncSingleFlight")
            .field(
                "in_flight",
                &self
                    .flights
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .finish_non_exhaustive()
    }
}

impl<K, T, E> AsyncSingleFlight<K, T, E>
where
    K: Eq + Hash + Clone + Send + 'static,
    T: Clone + Send + Sync + 'static,
    E: Send + Sync + 'static,
{
    /// Creates an empty async single-flight group.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Joins an active flight for `key` or spawns `work` once and shares the
    /// outcome with every concurrent caller.
    ///
    /// `work` is invoked only after the internal map lock has been released,
    /// so re-entrant lookups on other keys cannot deadlock.
    ///
    /// # Errors
    ///
    /// [`AsyncFlightError::Failed`] with the shared error returned by `work`,
    /// or [`AsyncFlightError::Panicked`] if the spawned task panicked.
    pub async fn run<W, F>(&self, key: K, work: W) -> Result<T, AsyncFlightError<E>>
    where
        W: FnOnce() -> F,
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let (mut rx, leader_tx) = {
            let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
            flights.get(&key).cloned().map_or_else(
                || {
                    let (tx, rx) = watch::channel(None);
                    flights.insert(key.clone(), rx.clone());
                    (rx, Some(tx))
                },
                |existing| (existing, None),
            )
        };

        if let Some(tx) = leader_tx {
            self.spawn_flight(key, tx, work);
        }

        loop {
            if let Some(outcome) = rx.borrow().as_ref() {
                return outcome.clone();
            }
            if rx.changed().await.is_err() {
                return Err(AsyncFlightError::Panicked);
            }
        }
    }

    /// Starts `work` in the background if `key` has no active flight, returning
    /// `true` when spawned and `false` when coalesced with an existing flight.
    ///
    /// Callers waiting through [`AsyncSingleFlight::run`] on the same key join
    /// the triggered flight and receive its shared result.
    pub fn trigger<W, F>(&self, key: K, work: W) -> bool
    where
        W: FnOnce() -> F,
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let leader_tx = {
            let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
            if flights.contains_key(&key) {
                drop(flights);
                None
            } else {
                let (tx, rx) = watch::channel(None);
                flights.insert(key.clone(), rx);
                drop(flights);
                Some(tx)
            }
        };

        leader_tx.is_some_and(|tx| {
            self.spawn_flight(key, tx, work);
            true
        })
    }

    fn spawn_flight<W, F>(&self, key: K, tx: WatchTx<T, E>, work: W)
    where
        W: FnOnce() -> F,
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let map = Arc::clone(&self.flights);
        let remove_guard = DropGuard::new((Arc::clone(&map), key), |(m, k)| {
            m.lock().unwrap_or_else(PoisonError::into_inner).remove(&k);
        });
        let fut = work();
        drop(tokio::spawn(async move {
            let guard = remove_guard;
            let task = tokio::spawn(fut);
            let outcome = match task.await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(AsyncFlightError::Failed(Arc::new(error))),
                Err(_) => Err(AsyncFlightError::Panicked),
            };
            let (m, k) = DropGuard::dismiss(guard);
            m.lock().unwrap_or_else(PoisonError::into_inner).remove(&k);
            let _ = tx.send(Some(outcome));
        }));
    }
}
