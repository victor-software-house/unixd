# Design: a zero-Tokio per-user Unix-socket daemon runtime and bounded on-disk cache

- **Status:** Active contract, revised 2026-12-02 (`UXD-010`)
- **Scope:** both crates in this workspace (`crates/unixd/` and `crates/unixd-cache/`)
- **Platforms:** macOS on Apple Silicon and Linux

## What this decides

Two crates, separately selectable, neither requiring an async runtime by default:

| Crate | Owns | Default runtime | Optional features |
|:--|:--|:--|:--|
| `unixd` | `rustix::event::poll` multiplexer, persistent bidirectional NDJSON sessions, one-shot RPC, synchronous `SingleFlight`, peer-UID auth, capped framing, activation and hardened self-spawn, `Connector`, `ReconnectingLink`, allocator reclamation | None (`std` + `rustix`) | `service` (`launchd`/`systemd`), `secrets` (`SecretStore`), `tokio` (async RPC + `AsyncSingleFlight`) |
| `unixd-cache` | Freshness horizons, stale-if-error policy, cross-process per-key flocks, atomic writes, `O_NOFOLLOW` safety, bounds, LRU/size/age prune | None (`std` + `rustix`) | None |

## Why two crates and zero-Tokio defaults

Three real consumer shapes share these primitives:

1. **Persistent local UI/broker daemons:** push state snapshots to multiple connected clients, coalesce intermediate updates, drop slow clients, hibernate/reclaim memory when idle, and self-spawn behind a flock with zero setup.
   They need `unixd` with default features and zero Tokio overhead.
2. **Synchronous CLI direct paths:** read and write a shared response cache with cross-process locks and stale-if-error semantics without pulling in a socket runtime or Tokio.
   They take `unixd-cache` alone.
3. **Cached RPC daemons (sync or async upstream):** coalesce concurrent requests, share the on-disk cache with direct CLI calls, and run either under service-manager activation or on-demand self-spawn.
   They take `unixd` (optionally with `service`, `secrets`, or `tokio`) plus `unixd-cache`.

## Layer A: `unixd`

### 1. Single-threaded `rustix::event::poll` multiplexer (`Mux`)

One OS thread multiplexes the listening socket, a non-blocking wakeup socket pair, a `signal-hook` self-pipe (`SIGINT` and `SIGTERM`), and every accepted client socket.

- **Peer identity:** every accepted connection checks same effective UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS) before reading a single byte.
  A mismatch closes silently with no reply and no log line.
- **Framing:** newline-delimited JSON capped at `Limits::max_frame_bytes` (default 16 MiB) during read, scanning only newly arrived bytes with `memchr`.
  Drained read and write buffers larger than `Limits::retained_buffer_bytes` (default 32 KiB) are released.
- **Wire format:** monotonic `Protocol(u32)` with externally tagged enums (`HelloReply::Welcome | Refused`, `Outcome::Ok | Err`) and zero `#[serde(flatten)]` or double-deserialization (`&RawValue`).
- **Backpressure and coalescing:** each client has a bounded outbound queue (`Limits::client_queue`, default 64).
  Overflow closes the slow client without stalling healthy peers.
  `HubHandle::offer_coalesced` replaces matching queued snapshots or drops intermediate updates past half capacity.
- **Zero idle wakeups and memory reclamation:** when zero clients are connected, `poll` sleeps until `Lifecycle::idle_timeout` (default 10 m, `0s` disables) or indefinitely.
  On idle transition, `SessionHandler::on_idle` runs and, when `Lifecycle::reclaim_on_idle` is enabled, `reclaim_memory` calls `malloc_zone_pressure_relief(NULL, 0)` on macOS or `malloc_trim(0)` on glibc Linux.
- **Hard-deadline drain:** `SIGINT`, `SIGTERM`, `Shutdown::request`, `HubHandle::shutdown`, or idle exit stops accepting, invokes `on_drain`, flushes pending replies up to `Lifecycle::drain_timeout` (default 5 s), and exits cleanly.

### 2. Unified startup (`ListenerSource` and `Connector`)

Two explicit startup modes live behind one enum:

- `ListenerSource::Activated`: changes working directory to `/`, adopts the listening socket passed on stdin by `launchd` (`inetdCompatibility` `Wait = true`) or `systemd --user` (`StandardInput=socket`) using safe standard-library calls, and never unlinks the socket on exit.
- `ListenerSource::Managed`: detaches into its own session (`setsid`), changes working directory to `/`, raises macOS soft `RLIMIT_NOFILE`, takes a verified `(dev, ino)` `InstanceLock` on `daemon.lock`, removes an existing socket only after a probe connect returns `ConnectionRefused`, binds the socket atomically at mode `0600` under a process-wide umask `Mutex` inside a `0700` user-owned directory, optionally writes `ready\n` on stdout, and unlinks the socket on clean drop while holding `daemon.lock`.

On the client side, `Connector` verifies `trusted_listener` (same UID, plus root on macOS for `launchd`), runs the `Hello`/`HelloReply` handshake, and handles protocol upgrades:

- `theirs > ours` returns `ConnectOutcome::DaemonNewer` so an older client never stops a newer daemon.
- `theirs < ours` lets the caller stop the older daemon, waits on `daemon.lock` release via blocking shared flock (zero sleep polling), and starts the new daemon under `start.lock`.

`ReconnectingLink` wraps `Connector` in an event-driven background loop (`100 ms` to `2 s` exponential backoff, zero-polling `Outbound::Send | Stop` writer, automatic stale-outbox drain on reconnect).

### 3. One-shot RPC, coalescing, and opt-in features

- `RpcServer` + `RpcClient`: one bounded request and response per connection dispatched onto a bounded worker pool (`Limits::rpc_workers`, default 4) using `&RawValue` single-pass parsing.
- `SingleFlight<K, T, E>`: synchronous `Mutex` + `Condvar` request deduplication with panic isolation (`FlightError::Panicked`).
- `service` feature: `Service`, `InstallOptions`, `install`, and `uninstall` for `launchd` (supporting explicit stdout/stderr paths) and `systemd --user` (`StartLimitBurst=100`, `TriggerLimitBurst=200`, `daemon-reload` before enable and restart).
- `secrets` feature: `SecretStore<S: Zeroize>` with `harden_process` (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), lazy expiry, and a `Condvar`-parked sweeper with zero wakeups while empty.
- `tokio` feature: `AsyncRpcHandler`, `serve_async`, `serve_listener_async`, and `AsyncSingleFlight` without `futures-util`.

## Layer B: `unixd-cache`

Synchronous, no async runtime, no database.
Modularized into single-concern modules under 350 non-test lines each (`store.rs`, `entry.rs`, `prune.rs`, `limits.rs`, `key.rs`, `policy.rs`, `private.rs`, `error.rs`).

- Two independent absolute horizons per entry (`fresh_until_ms` and `stale_until_ms`) plus policy provenance (`CallerDefault` or `CacheControl`).
- Fixed transient failure matrix (`Failure::serves_stale`): timeout, network failure, HTTP `429`, and HTTP `5xx` serve stale; `401`, `403`, `404`, invalid JSON, and schema mismatches never serve stale.
- Schema version bumps downgrade older entries to stale-only and ignore newer schema entries.
- Private `0700` directories, `0600` files, `O_NOFOLLOW` opens, verified `(dev, ino)` per-key flocks deleted on drop, atomic write + `fsync` + `sync_dir`, `CACHEDIR.TAG`, and built-in friendly duration config (`30d`, `24h`, `10m`, `0s`) with zero extra dependencies.

## Verification

| # | Area | Proof |
|--:|:--|:--|
| 1 | Runtime-free defaults | `mise run check:runtime-free` proves neither `unixd-cache` nor default `unixd` links `tokio` |
| 2 | Feature matrix | `mise run check:features` compiles `default`, `service`, `secrets`, `tokio`, and `--all-features` |
| 3 | Structure & lints | `mise run verify:static` and `mise run verify:lint` pass with zero baseline entries |
| 4 | Persistent `Mux` & links | `unixd` `tests/it/mux.rs` proves bidirectional push, coalescing, slow-client drop, peer-UID check, frame caps, protocol refusal, idle exit, `SIGTERM` drain, and `ReconnectingLink` |
| 5 | Startup & self-spawn | `unixd` `tests/it/startup.rs` proves atomic `0600` bind, lock exclusivity, stale-socket probe, symlink refusal, and multi-client `AutoStart` convergence |
| 6 | RPC, coalescing & cache | `unixd` `tests/it/rpc.rs`, `single_flight.rs`, `async_rpc.rs`, and `unixd-cache` `tests/it/cache.rs` prove RPC faults, single-flight deduplication, cache horizons/locking/prune, and cross-mode equivalence |
| 7 | Secrets & service | `unixd` `tests/it/secrets.rs` and `service.rs` prove `RLIMIT_CORE=0`, expiry, and socket-path budget |
