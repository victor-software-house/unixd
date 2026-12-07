# Design: Modular 7-Crate `unixd` Workspace

Architectural contract reference: [`docs/design/daemon-and-cache.md`][contract].

## 1. Crate Graph and Ownership

```text
                       unixd (facade + sync mux/rpc/client)
         ┌───────────┬────────────┬──────────────┬───────────────┐
         ▼           ▼            ▼              ▼               ▼
   unixd-tokio  unixd-service unixd-secrets  unixd-cache     unixd-protocol
         │           │            │              │               │
         └─────┬─────┴────────────┴──────────────┴───────────────┘
               ▼
           unixd-os  (rustix only; optional serde, tracing)
```

- **Why seven crates instead of two:** Every leaf boundary matches an independent consumer or a heavy dependency (`tokio`/`tokio-util`, `secrecy`, `plist`/`indoc`, `sha2`/`tempfile`, `memchr`/`serde_json`). A thin client takes `unixd-protocol` + `unixd-os` (or `unixd` with `default-features = false, features = ["client"]`) without compiling `signal-hook` or any server loop. A five-crate alternative keeping `service` and `secrets` inside `unixd` lost because standalone installers and secret caches would then depend on `unixd`'s framing and session facade.
- **Why unified workspace version `0.0.7` (`patch!`):** Cargo treats every `0.0.x` release as semver-incompatible. Unified `version.workspace = true` with `={version}` pins in root `Cargo.toml` and `.config/ver.yaml` guarantees that consumers mixing `unixd` and leaf crates never link two incompatible `unixd-os` copies. Moving to `0.1.0-rc.1` was rejected because `0.0.x` already signals pre-1.0 evolution without prematurely locking a minor series.
- **Why `unixd-os` and `unixd-protocol` instead of `unixd-sys` and `unixd-wire`:** Cargo reserves `-sys` for raw C FFI binding crates, and `wire` does not describe protocol range negotiation, buffered stream I/O, or pluggable codecs.

## 2. Defect Fixes and Core Invariants

1. **Buffered 64 KiB `FrameStream` (`unixd-protocol`):** Owns a 64 KiB read buffer plus read cursor around `UnixStream`, refreshes `SO_RCVTIMEO`/`SO_SNDTIMEO` per syscall, retries `EINTR`, caps frames before buffering, and preserves unread bytes after `HelloReply\n` into the live session. Eliminates the 1-byte syscall loop.
2. **Livelock-free `Mux` (`unixd`):** `pump_outbound` loops only while `stage_outbound` actually moved a frame and `flush_and_prune` wrote bytes, eliminating the slow-plus-idle livelock. Poll descriptor/event vectors are reused across ticks. `HubHandle` snapshots IDs or runs matching predicates outside `Mutex` locks so caller closures cannot deadlock.
3. **Owned `ReconnectingLink` (`unixd`):** Returns `PumpEnd` cleanly from `thread::scope`, waits during backoff via `rx.recv_timeout(wait)` for instant wakeup on `close()`, and stores the worker `JoinHandle` on `LinkHandle` for deterministic teardown.
4. **Hardened `ChildSpawn` (`unixd-os`):** Replaces `AutoStart`'s raw spawn with explicit `EnvPolicy`, `setsid`/process group, and `ETXTBSY` retry (50 x 20 ms). It adds a `poll`-bounded readiness pipe honoring the caller's deadline, stderr capture on early exit, and `try_wait` reaping so no zombie or detached thread leaks.
5. **Non-leaking waits and OS limits (`unixd-os`):** `wait_for_release` uses bounded `try_lock_shared` polling without spawning detached blocking threads, and `Shutdown` hands out RAII `WakeRegistration` guards that unregister on drop. `raise_nofile_limit` queries macOS `kern.maxfilesperproc`, `bind_private_socket` sets listen backlog from host `SOMAXCONN` / `net.core.somaxconn`, and `verify_activated_socket` validates `0600` sockets inside `0700` user-owned directories.
6. **Bounded async runtime (`unixd-tokio`):** `AsyncRpcServer` takes `H` directly (no `Arc<H>`), uses `unixd_os::Shutdown` (no `CancellationToken` in public API), and caps concurrent handlers with a `tokio::sync::Semaphore` (`Limits::max_concurrent_rpc`). `AsyncSingleFlight` evaluates `work()` outside the map mutex and removes the flight key via `DropGuard`. Native `AsyncRpcClient` avoids `spawn_blocking`.
7. **Epoch-fenced `SecretStore` (`unixd-secrets`):** Tracks a monotonic `Epoch` plus per-key clear epochs so foreground resolution can write back via `put_if_current` without resurrecting cleared or expired secrets. Accepts an injected `Clock`.
8. **Single-pass `unixd-cache`:** Reuses `unixd-os` private dirs, locks, `Clock`, and `Duration` parser; decodes entry metadata and payload in one pass using `&RawValue`; takes `C: Clock + 'static` directly without `Arc<dyn Clock>`.

## 3. Configurable Defaults, Overrides, and Disable Paths

| Limit / Behaviour | Default | Override | Disable path |
|:--|:--|:--|:--|
| `Limits::max_frame_bytes` | 16 MiB | `Limits` struct / config | Set larger cap |
| `Limits::retained_buffer_bytes` | 32 KiB | `Limits` struct / config | Set `usize::MAX` |
| `Limits::client_queue` | 64 frames | `Limits` struct / config | Set larger cap |
| `Limits::handshake_timeout` | 5 s | `Limits` struct / config | `0s` |
| `Limits::read_timeout` / `write_timeout` | 10 s | `Limits` struct / config | `0s` |
| `Limits::max_concurrent_rpc` | 64 | `Limits` struct / config | Set larger cap |
| `Lifecycle::idle_timeout` | 10 m | `Lifecycle` struct / config | `0s` |
| `Lifecycle::drain_timeout` | 5 s | `Lifecycle` struct / config | `0s` |
| `Lifecycle::reclaim_on_idle` | `true` | `Lifecycle` struct / config | `false` |
| `SecretLimits::idle` / `max_age` / `sweep_every` | `10m` / `2h` / `1m` | `SecretLimits` struct / config | `0s` |

## 4. Guardrails

- `cargo-deny` `wrappers` restricts `tokio`/`tokio-util` to `unixd-tokio`, `secrecy` to `unixd-secrets`, `plist`/`indoc` to `unixd-service`, `sha2`/`tempfile` to `unixd-cache`, `memchr` to `unixd-protocol`, and `signal-hook` to `unixd`.
- `mise run check:runtime-free` asserts zero `tokio` in `unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, and default `unixd`.
- `mise run check:size` enforces CI-measured `.text` budgets per `unixd` feature tier on `linux-x64`.

[contract]: ../../../../docs/design/daemon-and-cache.md
