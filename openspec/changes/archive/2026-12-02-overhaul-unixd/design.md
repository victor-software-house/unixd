# Design: Zero-Tokio Poll Daemon Core and Modular Cache

## Context

This change revises the workspace contract in [`docs/design/daemon-and-cache.md`][contract] to serve both one-shot RPC daemons with disk caching and long-lived bidirectional daemons that push updates to multiple clients.
Current `unixd` (`0.0.5`) forces [Tokio][tokio] on every consumer, closes every connection after one frame, and permits only service-manager activation.
`unixd-cache` (`0.0.2`) already has the right synchronous disk-cache semantics, but keeps 850 lines in a single `cache.rs` and depends on `humantime-serde`.

## Decisions

### 1. Workspace layout and opt-in feature tiers

Keep workspace members under `crates/unixd/` and `crates/unixd-cache/` so existing crate changelogs stay at their paths for `verctl check --versions`.
Keep `unixd-cache` completely synchronous and independent of `unixd`.
Keep `unixd` default features free of any async runtime, using [`rustix`][rustix], [`signal-hook`][signal-hook], [`memchr`][memchr], [`serde`][serde], and [`serde_json`][serde-json].

Opt-in Cargo features on `unixd`:

- `service`: `launchd` and `systemd --user` unit installation (`plist` on macOS, `indoc` on Linux).
- `secrets`: in-memory zeroized `SecretStore` (`secrecy`).
- `tokio`: optional async `AsyncRpcHandler`, `serve_async`, and `AsyncSingleFlight` (`tokio` and `tokio-util`).

Alternative considered: splitting `unixd` into five small crates (`unixd-wire`, `unixd-mux`, `unixd-service`, `unixd-secrets`, `unixd-tokio`).
Rejected because no second consumer imports those pieces independently today; Cargo features isolate optional dependencies without artificial crate boundaries.

### 2. Single-threaded `rustix::event::poll` multiplexer

`Mux` multiplexes the listening socket, a non-blocking wakeup socket pair, a signal self-pipe (`SIGINT` and `SIGTERM`), and every accepted client socket on one OS thread.
Background worker threads push replies through `HubHandle`, which enqueues under a short lock and writes one byte to the wakeup pipe.

- Every accepted peer is verified against `geteuid` (`SO_PEERCRED` on Linux, `getpeereid` on macOS) before reading a single byte; mismatches close silently.
- Each connection tracks `Handshake`, `Refused`, or `Admitted` phase with an explicit `handshake_timeout` (default 5 s, overridable, `0s` disables).
- Incoming frames are capped at `max_frame_bytes` (default 16 MiB, overridable) during read using incremental `memchr` scans over new bytes only.
- Outbound queues are capped at `client_queue` frames (default 64, overridable); a full queue marks the client overflowed and drops it rather than growing memory unbounded.
- `HubHandle::offer_coalesced` replaces a matching queued frame or drops an intermediate snapshot once the queue passes half capacity, supporting progress streaming without disconnecting slow readers.
- Drained read and write buffers exceeding `retained_buffer_bytes` (default 32 KiB, overridable) are released.
- When zero clients are connected, `poll` sleeps until `idle_timeout` (default 10 m, overridable, `0s` disables) or indefinitely when disabled, yielding zero idle CPU ticks and zero wakeups.
- Entering idle invokes `SessionHandler::on_idle` and optionally `memory::reclaim` (`malloc_zone_pressure_relief` on macOS, `malloc_trim` on glibc Linux, controlled by `Lifecycle::reclaim_on_idle`, default `true`).

Alternative considered: keeping Tokio as the mandatory multiplexer.
Rejected because a local Unix-socket daemon with bounded worker pools needs no async reactor, and Tokio adds binary size, compile time, and thread overhead for synchronous consumers.

### 3. Unified startup: activation and hardened self-spawn

`ListenerSource` exposes two explicit modes:

- `ListenerSource::Activated`: changes working directory to `/`, clones the listening socket from stdin with safe standard-library calls, and never unlinks the socket on exit.
- `ListenerSource::Managed { dir, socket_name }`: detaches with `setsid`, changes working directory to `/`, raises macOS soft `RLIMIT_NOFILE` up to its hard limit (clamped to 10,240), and takes a verified `(dev, ino)` `InstanceLock` on `<dir>/daemon.lock`. It removes an existing socket only after a probe connect returns `ConnectionRefused` and binds the socket atomically at `0600` under a process-wide umask `Mutex` in a `0700` `O_NOFOLLOW` directory. It writes `ready\n` to stdout when requested and unlinks the socket on clean exit while locked.

Client `Connector` optionally takes `AutoStart` (program, args, `env_remove`, ready timeout): on `Unavailable` or after stopping an older daemon, it takes a blocking `StartLock` (`<dir>/start.lock`), retries connecting, spawns the daemon in `/`, waits for `ready\n`, and connects.

Alternative considered: service-manager activation only.
Rejected because dev builds, containers, and zero-setup CLIs need working daemons before any unit install runs.

### 4. Message format without `#[serde(flatten)]` and protocol handoff

Every protocol uses a monotonic `Protocol(u32)` version newtype.
Persistent sessions begin with `Hello<M>` and receive externally tagged `HelloReply<W>`: `Welcome(W)` or `Refused { protocol }`.
On `Refused`:

- `theirs > ours` returns `ConnectOutcome::DaemonNewer { daemon_protocol }`; the older client leaves the newer daemon running.
- `theirs < ours` lets the caller send its shutdown request and wait on `daemon.lock` (shared flock with deadline, falling back to bounded socket-close probes only when no lock file is present) before starting the new daemon.

One-shot RPC envelopes use `RpcRequest<B>` (`{ protocol, id, body }`) and `RpcResponse<R>` (`{ protocol, id, outcome }`) with externally tagged `Outcome::Ok(R) | Outcome::Err(Fault)`.
No envelope uses `#[serde(flatten)]` or `#[serde(tag = ...)]`, eliminating serde buffering and double parsing via `&serde_json::value::RawValue`.

Alternative considered: keeping `#[serde(flatten)]` on `Response::outcome` and `Version { major, minor }`.
Rejected because `#[serde(flatten)]` trips the repository's `serde-buffered-input` ast-grep rule and loses numeric precision, and minor version fields were never used for negotiation.

### 5. Synchronous `SingleFlight`, `SecretStore`, and modular `unixd-cache`

- `SingleFlight<K, T, E>` uses `Mutex` + `Condvar` so concurrent worker threads share one upstream run without Tokio; an async wrapper lives under the `tokio` feature.
- `SecretStore<S: Zeroize>` hardens the process (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), zeroes secrets on expiry or drop, checks expiry lazily on `get`, and sweeps only while non-empty via one `Condvar`-parked thread.
- `unixd-cache` splits `cache.rs` into `store.rs`, `entry.rs`, `prune.rs`, `limits.rs`, `key.rs`, `policy.rs`, `private.rs`, and `error.rs`, keeping every file under 350 non-test lines, and replaces `humantime-serde` with a zero-dependency friendly duration parser (`30d`, `24h`, `10m`, `5s`, `0s`).

## Risks and Trade-offs

- **Unsafe FFI confined to tiny wrappers:** macOS `getpeereid` (replacing `nix`), macOS `malloc_zone_pressure_relief`, and Linux `malloc_trim` require narrow `#[expect(unsafe_code)]` wrappers with `// SAFETY:` comments, eliminating `nix` and preserving zero `unsafe` in protocol, mux, and cache code.
- **0.0.x breaking change:** shipped as `patch!` fragments in `.changeset/` per repository release policy; existing `0.0.3`/`0.0.5` pins stay untouched until consumers explicitly upgrade.

[contract]: ../../../../docs/design/daemon-and-cache.md
[tokio]: https://crates.io/crates/tokio
[rustix]: https://crates.io/crates/rustix
[signal-hook]: https://crates.io/crates/signal-hook
[memchr]: https://crates.io/crates/memchr
[serde]: https://crates.io/crates/serde
[serde-json]: https://crates.io/crates/serde_json
