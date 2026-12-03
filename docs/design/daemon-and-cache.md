# Per-user daemon runtime and bounded on-disk cache

This document is the architectural contract for the `unixd` workspace.
All seven crates share one workspace layout and strict lint policy, with zero async runtime outside `unixd-tokio`.

## 1. Crate boundaries and ownership

```text
                       unixd (facade + sync mux/rpc/client)
         ┌───────────┬────────────┬──────────────┬───────────────┐
         ▼           ▼            ▼              ▼               ▼
   unixd-tokio  unixd-service unixd-secrets  unixd-cache     unixd-protocol
         │           │            │              │               │
         └─────┬─────┴────────────┴──────────────┴───────────────┘
               ▼
           unixd-os
```

- `unixd-os`: safe Unix OS primitives (`rustix` only; optional `serde`, `tracing`). Owns `RuntimeDir` with automatic `sun_path` fallback and `SocketKey`, atomic `0600` socket binding with host listen backlog, `verify_activated_socket`, `O_NOFOLLOW` private directories and files, verified `(dev, ino)` `InstanceLock` / `StartLock` / `KeyLockGuard` and non-leaking `wait_for_release`, hardened `SpawnSpec` (`ETXTBSY`, `setsid`, `EnvPolicy`, stderr capture, reaping), `harden_process`, macOS `kern.maxfilesperproc`, `memory::reclaim`, `Clock` / `ManualClock`, guard-managed `Shutdown`, and zero-dependency `duration::parse`.
- `unixd-protocol`: `Protocol`, `ProtocolRange`, externally-tagged handshake and RPC envelopes (`Hello`, `HelloReply`, `Refusal`, `RpcRequest`, `RpcResponse`, `Outcome`, `Fault`, `Failure`, `DaemonHealth`) with zero `#[serde(flatten)]`, pluggable `FrameCodec` (`NdjsonCodec`, `LengthPrefixedCodec`), 64 KiB buffered `FrameStream`, non-blocking `FrameBuffer`, and `Limits` / `Lifecycle`.
- `unixd-cache`: bounded synchronous on-disk response cache over `unixd-os` with two freshness horizons, fixed stale-if-error matrix, cross-process key locks, single-pass `&RawValue` decoding, atomic writes, `CACHEDIR.TAG`, and LRU pruning.
- `unixd-service`: `launchd` and `systemd --user` unit installation with explicit `InstallOptions::env`, `working_dir`, log paths, control-character validation, and `adopt_activated_listener`.
- `unixd-secrets`: in-memory zeroized `SecretStore` with monotonic `Epoch` fencing (`put_if_current`, `remove_many`), deterministic `Clock`, core-dump hardening, and zero-wakeup condvar sweeping.
- `unixd-tokio`: sole Tokio crate in the workspace; provides `Semaphore`-bounded `AsyncRpcServer` sharing `unixd-os` `Shutdown`, native `AsyncRpcClient`, lock-safe `AsyncSingleFlight`, and `AsyncFrameStream`.
- `unixd`: bare facade plus feature-gated sync engines (`client` with zero `signal-hook`, `mux`, `rpc`) and opt-in leaf re-exports (`service`, `secrets`, `cache`, `tokio`, `tracing`).

`cargo-deny` `wrappers` enforces that `tokio`/`tokio-util` live only in `unixd-tokio`, `secrecy` only in `unixd-secrets`, `plist`/`indoc` only in `unixd-service`, `sha2` only in `unixd-cache`, and `signal-hook` only in `unixd`.

## 2. Startup and activation

Two listener acquisition modes exist, never mixed on one listener:

1. **Service-manager socket activation (`ListenerSource::Activated`):**
   - `launchd` (`inetdCompatibility` `Wait = true`) on macOS or `systemd --user` (`StandardInput=socket`, `Accept=no`, `StartLimitBurst=100` per 10 s, `TriggerLimitBurst=200` per 2 s) on Linux owns the socket.
   - `ListenerSource::Activated` moves to `/`, lifts `RLIMIT_NOFILE`, adopts stdin safely, verifies `0600` socket mode inside a `0700` user-owned directory, and never unlinks the socket on exit.
2. **Hardened on-demand self-spawn (`ListenerSource::Managed` + `AutoStart`):**
   - Client acquires `<dir>/start.lock` (verified `(dev, ino)` blocking `flock`), re-checks the socket, spawns the daemon through `unixd_os::process::spawn_and_wait_ready` (`setsid`, `cwd = "/"`, `ETXTBSY` retries, `poll`-bounded readiness pipe honoring caller deadline, stderr capture and reaping on early exit or timeout).
   - Daemon acquires `<dir>/daemon.lock`, removes a stale socket only after `ConnectionRefused` under that lock, binds `<dir>/<socket>` atomically at `0600` under `UMASK_LOCK` with host listen backlog, and writes `ready\n`.

## 3. Framing, protocol negotiation, and peer identity

- **Peer identity:** every accepted socket checks `peer_uid` (`SO_PEERCRED` on Linux, `getpeereid` on macOS) before reading a single byte; mismatches close with zero bytes written and no peer identity in logs or errors.
- **Framing:** `FrameCodec` supports `NdjsonCodec` (incremental `memchr` scanning only newly arrived bytes) and `LengthPrefixedCodec` (4-byte big-endian length checked before allocation). Blocking I/O reads in 64 KiB chunks into `FrameStream` so post-handshake pipelined frames stay intact; drained buffers larger than `Limits::retained_buffer_bytes` shrink back to zero.
- **Protocol ranges:** servers advertise `ProtocolRange { min, max }`. `Mux` replies `HelloReply::Welcome { protocol, meta }` or `HelloReply::Refused(Refusal::ProtocolMismatch { min, max } | Refusal::Rejected { code, message })`. RPC servers reply `Outcome::Err(Fault::unsupported_protocol(...))`.
- **Single-threaded `Mux`:** reuses poll event scratch across ticks, bounds per-client outbound queues (`Limits::client_queue`), drops slow clients without livelocking beside idle clients, supports lock-free slot-keyed `HubHandle::offer_coalesced` and re-entrant-safe `HubHandle::send_matching`, and drains under `Lifecycle::drain_timeout`.

## 4. On-disk cache (`unixd-cache`)

- **Horizons and stale-if-error:** fresh entries answer without upstream calls; stale entries answer only after timeout, network error, HTTP `429`, or HTTP `5xx` (`Failure::serves_stale`).
- **Concurrency and crash safety:** per-key exclusive `KeyLockGuard` (unlinked on `Drop`), maintenance lock excluding `clear`, single-pass `&RawValue` lookup, atomic `tempfile` + `sync_all` + rename + `sync_dir`, `0700`/`0600` `O_NOFOLLOW` storage, `CACHEDIR.TAG`, and bounded LRU/size/age prune.

## 5. Secrets (`unixd-secrets`)

- Stored only in memory in `SecretBox`, process hardened (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), zeroed on drop/expiry/remove/clear, redacted from `Debug`.
- Monotonic `Epoch` fencing rejects stale write-backs after keyed or full clears (`put_if_current`), with bounded `key_clear_epochs` compaction.

## 6. Configurable limits

Every limit has a measured default, a public override, and a disable path (`0s` or `false`):

- `Limits`: `max_frame_bytes` (16 MiB), `retained_buffer_bytes` (32 KiB), `client_queue` (64), `handshake_timeout` (5 s), `read_timeout` (10 s), `write_timeout` (10 s), `rpc_workers` (4), `max_concurrent_rpc` (64).
- `Lifecycle`: `idle_timeout` (10 m), `drain_timeout` (5 s), `reclaim_on_idle` (`true`).
- `SecretLimits`: `idle` (10 m), `max_age` (2 h), `sweep_every` (1 m).
- `unixd_cache::Limits`: `max_entry_bytes` (8 MiB), `hard_entries` (10,000), `hard_bytes` (256 MiB), `target_entries` (8,000), `target_bytes` (200 MiB), `unused_after` (30 d), `sweep_every` (24 h), `touch_after` (1 h).
