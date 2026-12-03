# Changelog

## unixd-cache 0.0.3

### Breaking

- Overhaul `unixd` onto a zero-Tokio `rustix::event::poll` multiplexer supporting persistent bidirectional sessions, one-shot RPC, both socket activation and hardened self-spawn, and opt-in `service`, `secrets`, and `tokio` features; modularize `unixd-cache` and remove `humantime-serde` ([`89cf5bd`](https://github.com/victor-software-house/unixd/commit/89cf5bd47fa217ca17fc019d0ad4134e6e23f2a7)).

### Changed

- Update `sha2` to `0.11.3` ([`0261840`](https://github.com/victor-software-house/unixd/commit/02618407fd31c815cb9db2c949d1d8cf2e9df233)).

## unixd-cache 0.0.2

- Raise `rust-version` to 1.99.0. Both crates now build, lint, and test on the pinned stable 1.99.0 instead of a dated nightly, and the declared minimum equals it. A consumer on an older compiler stays on the previous release.

## unixd-cache 0.0.1

- First release: a bounded on-disk cache with fresh and stale horizons, cross-process key locks, atomic writes, and configurable limits.

