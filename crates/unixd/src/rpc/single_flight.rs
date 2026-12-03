//! Zero-Tokio synchronous request deduplication (`Mutex` + `Condvar` +
//! `DropGuard`), without `catch_unwind` control flow.

use std::collections::HashMap;
use std::hash::Hash;
use std::mem::DropGuard;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::{error, fmt};

/// Why a shared [`SingleFlight::run`] failed. Every caller joining the flight
/// receives the same error.
#[derive(Debug)]
pub enum FlightError<E> {
    /// The work returned this error.
    Failed(Arc<E>),
    /// The leader thread exited abnormally (panicked) before producing a
    /// result.
    Panicked,
}

impl<E> Clone for FlightError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Failed(error) => Self::Failed(Arc::clone(error)),
            Self::Panicked => Self::Panicked,
        }
    }
}

impl<E: fmt::Display> fmt::Display for FlightError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(f),
            Self::Panicked => f.write_str("the shared work panicked"),
        }
    }
}

impl<E: error::Error + 'static> error::Error for FlightError<E> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::Panicked => None,
        }
    }
}

struct Slot<T, E> {
    result: Mutex<Option<Result<T, FlightError<E>>>>,
    done: Condvar,
}

impl<T, E> Slot<T, E> {
    const fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
        }
    }

    fn complete(&self, outcome: Result<T, FlightError<E>>) {
        let mut guard = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(outcome);
        self.done.notify_all();
    }

    fn wait(&self) -> Result<T, FlightError<E>>
    where
        T: Clone,
    {
        let mut guard = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(outcome) = guard.as_ref() {
                return outcome.clone();
            }
            guard = self
                .done
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Deduplicates concurrent synchronous calls with the same key.
///
/// The first caller runs `work` without holding the map lock; concurrent
/// callers block on a condition variable and receive a clone of the same
/// outcome. If the leader unwinds, a [`DropGuard`] removes the flight key and
/// wakes every waiting follower with [`FlightError::Panicked`] while letting
/// the panic propagate normally.
pub struct SingleFlight<K, T, E> {
    flights: Mutex<HashMap<K, Arc<Slot<T, E>>>>,
}

impl<K, T, E> Default for SingleFlight<K, T, E> {
    fn default() -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
        }
    }
}

impl<K, T, E> fmt::Debug for SingleFlight<K, T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SingleFlight")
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

impl<K, T, E> SingleFlight<K, T, E>
where
    K: Eq + Hash + Clone,
    T: Clone,
{
    /// Creates an empty single-flight group.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Joins an active flight for `key` or runs `work` once and shares the
    /// outcome with every concurrent waiter.
    ///
    /// # Errors
    ///
    /// [`FlightError::Failed`] with the shared error returned by `work`, or
    /// [`FlightError::Panicked`] if the leader unwound before completing.
    pub fn run(&self, key: &K, work: impl FnOnce() -> Result<T, E>) -> Result<T, FlightError<E>> {
        let (slot, is_leader) = {
            let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
            flights.get(key).cloned().map_or_else(
                || {
                    let created = Arc::new(Slot::new());
                    flights.insert(key.clone(), Arc::clone(&created));
                    (created, true)
                },
                |existing| (existing, false),
            )
        };
        if !is_leader {
            return slot.wait();
        }
        let guard = DropGuard::new((&self.flights, key, Arc::clone(&slot)), |(map, k, s)| {
            map.lock().unwrap_or_else(PoisonError::into_inner).remove(k);
            s.complete(Err(FlightError::Panicked));
        });
        let outcome = work().map_err(|error| FlightError::Failed(Arc::new(error)));
        let (map, k, s) = DropGuard::into_inner(guard);
        map.lock().unwrap_or_else(PoisonError::into_inner).remove(k);
        s.complete(outcome.clone());
        outcome
    }
}
