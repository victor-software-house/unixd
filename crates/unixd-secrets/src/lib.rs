//! In-memory zeroized secret store with epoch fencing, idle and max-age
//! expiry, deterministic [`Clock`] support, and process core-dump hardening.
//!
//! `unixd-secrets` requires no async runtime. Its optional background sweeper
//! parks indefinitely on a condition variable when empty (zero idle wakeups).
//!
//! ## Quick start
//!
//! ```
//! use std::time::Duration;
//!
//! use unixd_secrets::{SecretBox, SecretLimits, SecretStore};
//!
//! let store: SecretStore<String> = SecretStore::new(SecretLimits {
//!     sweep_every: Duration::ZERO,
//!     ..SecretLimits::default()
//! })?;
//! let epoch = store.epoch();
//! assert!(store.put_if_current(
//!     "API_KEY",
//!     SecretBox::new(Box::new("secret-value".to_owned())),
//!     epoch,
//! ));
//! assert_eq!(store.get("API_KEY", String::len), Some(12));
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! ## Cargo features
// Inner attribute cannot follow a `use` import.
// ast-grep-ignore: no-stuttering-call
#![doc = document_features::document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod keystore;

use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

pub use keystore::{CredentialsDir, DEFAULT_MAX_SECRET_BYTES, Keystore, KeystoreError};
#[doc(no_inline)]
pub use secrecy::ExposeSecret;
#[doc(no_inline)]
pub use secrecy::SecretBox;
#[doc(no_inline)]
pub use secrecy::zeroize::Zeroize;
#[doc(no_inline)]
pub use unixd_os::clock::{Clock, ManualClock, SystemClock};
use unixd_os::{clock::duration_to_millis, hardening::harden_process};

/// Monotonic invalidation epoch returned by [`SecretStore::epoch`] and passed
/// to [`SecretStore::put_if_current`] to prevent stale foreground writes from
/// resurrecting cleared or expired secrets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Epoch(u64);

impl Epoch {
    /// Returns the raw numeric epoch value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Expiry settings for [`SecretStore`].
///
/// Setting any duration to [`Duration::ZERO`] disables that bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct SecretLimits {
    /// Drop a secret nobody read for this long. 10 minutes.
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "unixd_os::duration::deserialize")
    )]
    pub idle: Duration,
    /// Drop a secret this long after it was stored, regardless of reads. 2
    /// hours.
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "unixd_os::duration::deserialize")
    )]
    pub max_age: Duration,
    /// How often the background sweeper checks for expired secrets while
    /// non-empty. 1 minute; `0s` disables the sweeper thread (lazy expiry on
    /// `get` still applies).
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "unixd_os::duration::deserialize")
    )]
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

/// Secrets held in memory only, zeroed on expiry, removal, clear, or drop.
pub struct SecretStore<S: Zeroize, C: Clock = SystemClock> {
    limits: SecretLimits,
    inner: Arc<StoreInner<S, C>>,
    sweeper: Mutex<Option<thread::JoinHandle<()>>>,
}

struct StoreInner<S: Zeroize, C: Clock> {
    clock: C,
    state: Mutex<StoreState<S>>,
    changed: Condvar,
}

struct StoreState<S: Zeroize> {
    secrets: HashMap<String, Held<S>>,
    epoch: u64,
    full_clear_epoch: u64,
    key_clear_epochs: HashMap<String, u64>,
    stopped: bool,
}

/// Upper bound on tracked per-key clear epochs before compacting into
/// `full_clear_epoch` so long-running daemons never retain unbounded key names.
const MAX_KEY_CLEAR_EPOCHS: usize = 4_096;

impl<S: Zeroize> StoreState<S> {
    fn bump_epoch(&mut self) -> Epoch {
        self.epoch = self.epoch.saturating_add(1);
        Epoch(self.epoch)
    }

    fn record_key_clear(&mut self, key: String, epoch: Epoch) {
        if self.key_clear_epochs.len() >= MAX_KEY_CLEAR_EPOCHS
            && !self.key_clear_epochs.contains_key(&key)
        {
            self.full_clear_epoch = self.full_clear_epoch.max(epoch.0);
            self.key_clear_epochs.clear();
            return;
        }
        self.key_clear_epochs.insert(key, epoch.0);
    }

    fn cleared_since(&self, key: &str, expected: Epoch) -> bool {
        self.full_clear_epoch > expected.0
            || self
                .key_clear_epochs
                .get(key)
                .is_some_and(|&cleared| cleared > expected.0)
    }

    fn expire_at(&mut self, now_ms: u64) -> usize {
        let expired: Vec<String> = self
            .secrets
            .iter()
            .filter(|(_, held)| held.expired(now_ms))
            .map(|(key, _)| key.clone())
            .collect();
        let count = expired.len();
        if count > 0 {
            let epoch = self.bump_epoch();
            for key in expired {
                self.secrets.remove(&key);
                self.record_key_clear(key, epoch);
            }
        }
        count
    }
}

struct Held<S: Zeroize> {
    secret: Arc<SecretBox<S>>,
    stored_ms: u64,
    read_ms: u64,
    idle_ms: u64,
    max_age_ms: u64,
}

impl<S: Zeroize> Held<S> {
    fn expired(&self, now_ms: u64) -> bool {
        let past = |since: u64, bound: u64| bound > 0 && now_ms.saturating_sub(since) >= bound;
        past(self.read_ms, self.idle_ms) || past(self.stored_ms, self.max_age_ms)
    }
}

impl<S: Zeroize, C: Clock> fmt::Debug for SecretStore<S, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("SecretStore")
            .field("secrets", &state.secrets.len())
            .field("epoch", &Epoch(state.epoch))
            .finish_non_exhaustive()
    }
}

impl<S: Zeroize + Send + Sync + 'static> SecretStore<S, SystemClock> {
    /// Hardens the process (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`)
    /// and creates an empty secret store backed by [`SystemClock`].
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if process hardening fails.
    pub fn new(limits: SecretLimits) -> io::Result<Self> {
        Self::with_clock(limits, SystemClock)
    }
}

impl<S: Zeroize + Send + Sync + 'static, C: Clock + 'static> SecretStore<S, C> {
    /// Hardens the process and creates an empty secret store using `clock`.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if process hardening fails.
    pub fn with_clock(limits: SecretLimits, clock: C) -> io::Result<Self> {
        harden_process()?;
        let inner = Arc::new(StoreInner {
            clock,
            state: Mutex::new(StoreState {
                secrets: HashMap::new(),
                epoch: 0,
                full_clear_epoch: 0,
                key_clear_epochs: HashMap::new(),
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

impl<S: Zeroize, C: Clock> SecretStore<S, C> {
    /// Returns the store's current invalidation [`Epoch`].
    #[must_use]
    pub fn epoch(&self) -> Epoch {
        Epoch(self.lock().epoch)
    }

    /// Stores `secret` under `key` with default limits, replacing and zeroing
    /// any previous entry.
    pub fn put(&self, key: impl Into<String>, secret: SecretBox<S>) {
        self.put_with(key, secret, self.limits.idle, self.limits.max_age);
    }

    /// Stores `secret` under `key` with explicit idle and max-age bounds.
    pub fn put_with(
        &self,
        key: impl Into<String>,
        secret: SecretBox<S>,
        idle: Duration,
        max_age: Duration,
    ) {
        let now_ms = self.inner.clock.now_ms();
        let mut state = self.lock();
        let was_empty = state.secrets.is_empty();
        state.secrets.insert(
            key.into(),
            Held {
                secret: Arc::new(secret),
                stored_ms: now_ms,
                read_ms: now_ms,
                idle_ms: duration_to_millis(idle),
                max_age_ms: duration_to_millis(max_age),
            },
        );
        drop(state);
        if was_empty {
            self.inner.changed.notify_one();
        }
    }

    /// Stores `secret` under `key` only if neither `key` nor the entire store
    /// was cleared or expired after `expected_epoch`.
    ///
    /// Returns `true` when stored and `false` when rejected (zeroing `secret`
    /// on drop). May also return `false` after internal tombstone compaction
    /// (over 4,096 distinct cleared keys); re-read [`Self::epoch`] and retry.
    pub fn put_if_current(
        &self,
        key: impl Into<String>,
        secret: SecretBox<S>,
        expected_epoch: Epoch,
    ) -> bool {
        self.put_if_current_with(
            key,
            secret,
            expected_epoch,
            self.limits.idle,
            self.limits.max_age,
        )
    }

    /// [`Self::put_if_current`] with custom idle and max-age lifetimes.
    pub fn put_if_current_with(
        &self,
        key: impl Into<String>,
        secret: SecretBox<S>,
        expected_epoch: Epoch,
        idle: Duration,
        max_age: Duration,
    ) -> bool {
        let key = key.into();
        let now_ms = self.inner.clock.now_ms();
        let mut state = self.lock();
        if state.cleared_since(&key, expected_epoch) {
            return false;
        }
        let was_empty = state.secrets.is_empty();
        state.secrets.insert(
            key,
            Held {
                secret: Arc::new(secret),
                stored_ms: now_ms,
                read_ms: now_ms,
                idle_ms: duration_to_millis(idle),
                max_age_ms: duration_to_millis(max_age),
            },
        );
        drop(state);
        if was_empty {
            self.inner.changed.notify_one();
        }
        true
    }

    /// Runs `read` on the secret under `key` and returns its result, or `None`
    /// if absent or expired. Releases the internal lock before calling `read`.
    pub fn get<R>(&self, key: &str, read: impl FnOnce(&S) -> R) -> Option<R> {
        let now_ms = self.inner.clock.now_ms();
        let secret = {
            let mut state = self.lock();
            if state.secrets.get(key)?.expired(now_ms) {
                let epoch = state.bump_epoch();
                state.secrets.remove(key);
                state.record_key_clear(key.to_owned(), epoch);
                drop(state);
                return None;
            }
            let held = state.secrets.get_mut(key)?;
            held.read_ms = now_ms;
            let secret = Arc::clone(&held.secret);
            drop(state);
            secret
        };
        Some(read(secret.expose_secret()))
    }

    /// Removes and zeroes the secret under `key`, advancing the invalidation
    /// epoch.
    pub fn remove(&self, key: &str) -> Epoch {
        let mut state = self.lock();
        let epoch = state.bump_epoch();
        state.secrets.remove(key);
        state.record_key_clear(key.to_owned(), epoch);
        epoch
    }

    /// Removes and zeroes every key in `keys` atomically under one new epoch.
    pub fn remove_many<I, K>(&self, keys: I) -> Epoch
    where
        I: IntoIterator<Item = K>,
        K: AsRef<str>,
    {
        let mut state = self.lock();
        let epoch = state.bump_epoch();
        for key in keys {
            let name = key.as_ref();
            state.secrets.remove(name);
            state.record_key_clear(name.to_owned(), epoch);
        }
        epoch
    }

    /// Removes and zeroes every secret and advances the full-clear epoch.
    pub fn clear(&self) -> Epoch {
        let mut state = self.lock();
        let epoch = state.bump_epoch();
        state.secrets.clear();
        state.full_clear_epoch = epoch.0;
        state.key_clear_epochs.clear();
        epoch
    }

    /// Sweeps expired secrets against the store's clock and returns how many
    /// entries were removed.
    pub fn sweep(&self) -> usize {
        let now_ms = self.inner.clock.now_ms();
        self.lock().expire_at(now_ms)
    }

    /// Number of currently stored secrets.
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

impl<S: Zeroize, C: Clock> Drop for SecretStore<S, C> {
    fn drop(&mut self) {
        {
            let mut state = self.lock();
            state.stopped = true;
            state.secrets.clear();
        }
        self.inner.changed.notify_all();
        let handle = self
            .sweeper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn sweep_loop<S: Zeroize, C: Clock>(inner: &StoreInner<S, C>, every: Duration) {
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
        let now_ms = inner.clock.now_ms();
        let _ = state.expire_at(now_ms);
    }
}
