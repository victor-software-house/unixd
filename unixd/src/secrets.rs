//! In-memory zeroized secret store with process core-dump hardening and zero
//! Tokio dependency.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, io, thread};

use secrecy::zeroize::Zeroize;
use secrecy::{ExposeSecret as _, SecretBox};
use serde::Deserialize;

use crate::limits::deserialize_duration;
use crate::platform::sys::harden_process;

/// Expiry settings for [`SecretStore`].
///
/// Embeds in a consumer's config with friendly durations (`10m`, `2h`, `0s`).
/// Setting a duration to `0s` disables that bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretLimits {
    /// Drop a secret nobody read for this long. 10 minutes.
    #[serde(deserialize_with = "deserialize_duration")]
    pub idle: Duration,
    /// Drop a secret this long after it was stored, regardless of reads. 2
    /// hours.
    #[serde(deserialize_with = "deserialize_duration")]
    pub max_age: Duration,
    /// How often the sweeper checks for expired secrets while non-empty. 1
    /// minute; `0s` disables background sweeping (lazy expiry on `get` still
    /// applies).
    #[serde(deserialize_with = "deserialize_duration")]
    pub sweep_every: Duration,
}

impl Default for SecretLimits {
    fn default() -> Self {
        Self {
            idle: Duration::from_mins(10),
            max_age: Duration::from_hours(2),
            sweep_every: Duration::from_mins(1),
        }
    }
}

/// Secrets held in memory only, zeroed on expiry, removal, or drop.
///
/// Parks its background sweep thread indefinitely on a condition variable when
/// empty (zero idle wakeups).
pub struct SecretStore<S: Zeroize> {
    limits: SecretLimits,
    inner: Arc<StoreInner<S>>,
    sweeper: Mutex<Option<thread::JoinHandle<()>>>,
}

struct StoreInner<S: Zeroize> {
    state: Mutex<StoreState<S>>,
    changed: Condvar,
}

struct StoreState<S: Zeroize> {
    secrets: HashMap<String, Held<S>>,
    stopped: bool,
}

struct Held<S: Zeroize> {
    secret: Arc<SecretBox<S>>,
    stored: Instant,
    read: Instant,
    idle: Duration,
    max_age: Duration,
}

impl<S: Zeroize> Held<S> {
    fn expired(&self, now: Instant) -> bool {
        let past = |since: Instant, bound: Duration| {
            !bound.is_zero() && now.saturating_duration_since(since) >= bound
        };
        past(self.read, self.idle) || past(self.stored, self.max_age)
    }
}

impl<S: Zeroize> fmt::Debug for SecretStore<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStore")
            .field("secrets", &self.lock().secrets.len())
            .finish_non_exhaustive()
    }
}

impl<S: Zeroize + Send + Sync + 'static> SecretStore<S> {
    /// Hardens the process (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`)
    /// and creates an empty secret store.
    ///
    /// # Errors
    ///
    /// An I/O error when the process cannot be hardened.
    pub fn new(limits: SecretLimits) -> io::Result<Self> {
        harden_process()?;
        let inner = Arc::new(StoreInner {
            state: Mutex::new(StoreState {
                secrets: HashMap::new(),
                stopped: false,
            }),
            changed: Condvar::new(),
        });
        let handle = (!limits.sweep_every.is_zero()).then(|| {
            let sweep_inner = Arc::clone(&inner);
            let every = limits.sweep_every;
            thread::spawn(move || sweep_loop(&sweep_inner, every))
        });
        Ok(Self {
            limits,
            inner,
            sweeper: Mutex::new(handle),
        })
    }
}

impl<S: Zeroize> SecretStore<S> {
    /// Stores `secret` under `key` with the store's default limits, replacing
    /// and zeroing any previous value.
    pub fn put(&self, key: impl Into<String>, secret: SecretBox<S>) {
        self.put_with(key, secret, self.limits.idle, self.limits.max_age);
    }

    /// Stores `secret` under `key` with custom idle and maximum lifetimes.
    /// `Duration::ZERO` disables a bound.
    pub fn put_with(
        &self,
        key: impl Into<String>,
        secret: SecretBox<S>,
        idle: Duration,
        max_age: Duration,
    ) {
        let now = Instant::now();
        let mut state = self.lock();
        let was_empty = state.secrets.is_empty();
        state.secrets.insert(
            key.into(),
            Held {
                secret: Arc::new(secret),
                stored: now,
                read: now,
                idle,
                max_age,
            },
        );
        if was_empty {
            self.inner.changed.notify_one();
        }
    }

    /// Runs `read` on the secret under `key` and returns its result, or `None`
    /// if absent or expired. Releases the map lock before calling `read`.
    pub fn get<R>(&self, key: &str, read: impl FnOnce(&S) -> R) -> Option<R> {
        self.get_at(key, Instant::now(), read)
    }

    /// Reads `key` against an explicit timestamp (useful for deterministic
    /// expiry tests without sleeping).
    pub fn get_at<R>(&self, key: &str, now: Instant, read: impl FnOnce(&S) -> R) -> Option<R> {
        let mut state = self.lock();
        if state.secrets.get(key)?.expired(now) {
            state.secrets.remove(key);
            return None;
        }
        let held = state.secrets.get_mut(key)?;
        held.read = now;
        let secret = Arc::clone(&held.secret);
        drop(state);
        Some(read(secret.expose_secret()))
    }

    /// Removes and zeroes the secret under `key`.
    pub fn remove(&self, key: &str) {
        self.lock().secrets.remove(key);
    }

    /// Removes and zeroes every secret.
    pub fn clear(&self) {
        self.lock().secrets.clear();
    }

    /// Sweeps expired entries against `now`.
    pub fn sweep_at(&self, now: Instant) {
        self.lock().secrets.retain(|_, held| !held.expired(now));
    }

    /// Number of currently held secrets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().secrets.len()
    }

    /// Returns `true` when no secrets are held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> MutexGuard<'_, StoreState<S>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<S: Zeroize> Drop for SecretStore<S> {
    fn drop(&mut self) {
        {
            let mut state = self.lock();
            state.stopped = true;
            state.secrets.clear();
        }
        self.inner.changed.notify_all();
        if let Some(handle) = self
            .sweeper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn sweep_loop<S: Zeroize>(inner: &StoreInner<S>, every: Duration) {
    let mut state = inner.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if state.stopped {
            return;
        }
        if state.secrets.is_empty() {
            state = inner
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let (next, _) = inner
            .changed
            .wait_timeout(state, every)
            .unwrap_or_else(PoisonError::into_inner);
        state = next;
        if state.stopped {
            return;
        }
        let now = Instant::now();
        state.secrets.retain(|_, held| !held.expired(now));
    }
}
