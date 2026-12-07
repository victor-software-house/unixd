# Proposal: Overhaul `unixd` as a Zero-Tokio Poll Daemon Core and Modular Cache

Ledger row: `UXD-010` in [`tasks.yaml`][tasks].

## Motivation

`unixd` currently couples every daemon to a mandatory [Tokio][tokio] runtime, supports only one-shot request/response connections, and rejects self-started daemons in favour of service-manager activation alone.
Long-lived local daemons that push updates to multiple clients or work zero-setup on fresh installs cannot adopt it and instead duplicate socket binding, locks, framing, handshake upgrades, and backpressure loops.
Meanwhile, `unixd` carries avoidable crate and code debt: `#[serde(flatten)]` on message envelopes, double JSON parsing per request, `nix` on macOS solely for `getpeereid`, and unmaintained `humantime-serde`. It also has an 850-line `cache.rs` over the 800-line file cap and six separate integration test binaries.

## Changes

1. Rebuild `unixd` around a single-threaded [`rustix::event::poll`][rustix] multiplexer with zero async runtime in default features.
2. Support both persistent bidirectional NDJSON sessions (with bounded per-client outbound queues, coalescing updates, slow-client drop, and [`ReconnectingLink`][design]) and one-shot RPC (`RpcServer`, `RpcClient`, synchronous `SingleFlight`).
3. Support both startup models behind one `ListenerSource`: service-manager socket activation on stdin (`launchd` and `systemd --user`) and hardened self-spawn behind verified kernel `flock` locks (`start.lock`, `daemon.lock`), atomic `0600` socket creation, readiness pipe, and integer `Protocol` `Hello`/`Refused` handoff.
4. Keep `service`, `secrets`, and `tokio` as independent opt-in Cargo features on `unixd`, each verified alone by `check:features`.
5. Modularize `unixd-cache` under `crates/unixd-cache/` (and `unixd` under `crates/unixd/`) with every source file under 500 non-test lines, a zero-dependency duration parser, single `tests/it/main.rs` integration binaries, and `patch!` release fragments for both crates.

## Capabilities

### Modified Capabilities

- `activation`: add hardened self-spawn (`ListenerSource::Managed` and client `AutoStart`) alongside service-manager stdin activation (`ListenerSource::Activated`), and move unit installation behind the `service` feature.
- `lifecycle`: run signals (`SIGINT`, `SIGTERM`), idle timeout, idle memory reclamation, and bounded drain on a single `poll` loop without Tokio.
- `transport`: remove `#[serde(flatten)]` and double parsing, add persistent multiplexed sessions with `Hello`/`Refused` protocol handoff and `ReconnectingLink`, and keep peer-UID auth and capped incremental framing.
- `coalescing`: move `SingleFlight` to synchronous `Mutex` + `Condvar` (with an optional async adapter under the `tokio` feature).
- `secrets`: move `SecretStore` behind the `secrets` feature with lazy plus condition-variable sweeping and zero Tokio dependency.
- `cache`: modularize `unixd-cache` into single-concern modules under 500 lines and replace `humantime-serde` with a zero-dependency friendly duration parser.

## Impact

- Breaking API changes inside `0.0.x` ship as `patch!` releases for `unixd` and `unixd-cache`.
- Default `unixd` drops `tokio`, `tokio-util`, `futures-util`, `nix`, `humantime-serde`, `plist`, and `secrecy` from its normal dependency tree.
- Both persistent push daemons and one-shot cached RPC daemons can share one runtime and cache contract.

[tasks]: ../../../../tasks.yaml
[design]: ./design.md
[tokio]: https://crates.io/crates/tokio
[rustix]: https://crates.io/crates/rustix
