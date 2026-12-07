## MODIFIED Requirements

### Requirement: Secrets stay in memory

`unixd-secrets::SecretStore` SHALL keep secrets in memory only in `secrecy::SecretBox`, harden the process via `unixd_os::hardening::harden_process`, support an injected `Clock`, and re-export `SecretBox` and `Zeroize` with `#[doc(no_inline)]`. It SHALL sweep expired entries lazily and via a condition-variable thread with zero wakeups while empty.

#### Scenario: No core dump

- **WHEN** a process creates a store with no Tokio runtime
- **THEN** `getrlimit(RLIMIT_CORE)` reads 0 for both limits, on Linux the process is not dumpable, and the store parks with zero wakeups while empty

#### Scenario: Deterministic clock drives idle and max-age expiry without sleeping

- **WHEN** a `SecretStore` is created with a `ManualClock`, a secret is inserted, and the clock advances past `SecretLimits::idle`
- **THEN** `get` returns `None` immediately without wall-clock sleeping

## ADDED Requirements

### Requirement: Epoch fencing prevents stale write-back

`SecretStore` SHALL maintain a monotonic `Epoch` incremented on `clear`, `remove`, `remove_many`, and expiry sweeps, and `put_if_current` SHALL reject writes whose recorded epoch predates a clear of that key or the full store.

#### Scenario: Key cleared during foreground resolution is not resurrected

- **WHEN** a caller reads `epoch = store.epoch()`, another caller calls `store.remove_many(["API_KEY"])`, and the first caller invokes `store.put_if_current("API_KEY", secret, epoch)`
- **THEN** `put_if_current` returns `false` and `store.get("API_KEY", ...)` returns `None`
