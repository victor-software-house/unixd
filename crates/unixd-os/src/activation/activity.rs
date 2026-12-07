//! Scoped daemon activity transactions (`xpc_transaction_begin` /
//! `xpc_transaction_end` on macOS) so `launchd` `EnablePressuredExit` and
//! `EnableTransactions` only terminate a daemon when completely idle.

use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVE_TRANSACTIONS: AtomicUsize = AtomicUsize::new(0);

/// RAII guard marking active work in flight inside a daemon.
///
/// On macOS, creating an `ActivityTransaction` calls `xpc_transaction_begin()`
/// and dropping it calls `xpc_transaction_end()`, preventing `launchd` from
/// issuing `SIGKILL` under `EnablePressuredExit` while a client session or RPC
/// request is active. On Linux it tracks active transaction count in memory for
/// uniform lifecycle accounting and testing.
#[derive(Debug)]
pub struct ActivityTransaction {
    _private: (),
}

impl ActivityTransaction {
    /// Marks the start of one active unit of daemon work.
    #[must_use]
    pub fn begin() -> Self {
        ACTIVE_TRANSACTIONS.fetch_add(1, Ordering::AcqRel);
        #[cfg(target_os = "macos")]
        macos::begin();
        Self { _private: () }
    }

    /// Returns the number of live [`ActivityTransaction`] guards currently held
    /// in this process.
    #[must_use]
    pub fn active_count() -> usize {
        ACTIVE_TRANSACTIONS.load(Ordering::Acquire)
    }
}

impl Drop for ActivityTransaction {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        macos::end();
        ACTIVE_TRANSACTIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    #[expect(
        unsafe_code,
        reason = "declares libSystem xpc_transaction_begin and xpc_transaction_end C FFI symbols"
    )]
    unsafe extern "C" {
        fn xpc_transaction_begin();
        fn xpc_transaction_end();
    }

    #[expect(
        unsafe_code,
        reason = "macOS launchd EnableTransactions uses libSystem xpc_transaction_begin"
    )]
    pub(super) fn begin() {
        // SAFETY: `xpc_transaction_begin` is thread-safe, takes no arguments,
        // and pairs 1:1 with `xpc_transaction_end` in
        // `ActivityTransaction::drop`.
        unsafe {
            xpc_transaction_begin();
        }
    }

    #[expect(
        unsafe_code,
        reason = "macOS launchd EnableTransactions uses libSystem xpc_transaction_end"
    )]
    pub(super) fn end() {
        // SAFETY: called strictly once per preceding `xpc_transaction_begin`
        // from `ActivityTransaction::drop`.
        unsafe {
            xpc_transaction_end();
        }
    }
}
