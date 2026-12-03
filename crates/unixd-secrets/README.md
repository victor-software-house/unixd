# unixd-secrets

In-memory zeroized secret store with process core-dump hardening, idle and max-age expiry, deterministic clock injection, and epoch fencing, with zero async runtime.

## Capabilities

- **Memory-only zeroized storage:** wraps values in `secrecy::SecretBox`, hardens the process (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), and zeroes bytes on expiry, removal, clear, or drop.
- **Epoch fencing (`Epoch`, `put_if_current`):** prevents a stale foreground resolution from writing back a secret that was cleared or expired in the meantime.
- **Deterministic expiry (`Clock`, `ManualClock`):** idle and max-age lifetimes evaluate against an injected `Clock`, while the optional background sweeper parks on a condition variable with zero wakeups while empty.

## Example

```rust
use std::time::Duration;

use unixd_secrets::{SecretBox, SecretLimits, SecretStore};

let store: SecretStore<String> = SecretStore::new(SecretLimits {
    sweep_every: Duration::ZERO,
    ..SecretLimits::default()
})?;
let epoch = store.epoch();
assert!(store.put_if_current("TOKEN", SecretBox::new(Box::new("val".to_owned())), epoch));
assert_eq!(store.get("TOKEN", |v| v.len()), Some(3));
# Ok::<(), std::io::Error>(())
```

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-secrets).

## License

MIT.
