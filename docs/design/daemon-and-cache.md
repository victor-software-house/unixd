# Per-user daemon runtime, MCP router, and bounded on-disk cache

This document is the architectural contract for the `unixd` workspace.
All eight crates share one workspace layout and strict lint policy, with zero async runtime outside `unixd-tokio`.

## 1. Crate boundaries and ownership

```text
                             unixd (facade + sync mux/rpc/client)
         ┌───────────┬────────────┬──────────────┬───────────┬──────────────┬───────────────┐
         ▼           ▼            ▼              ▼           ▼              ▼               ▼
   unixd-tokio  unixd-service  unixd-mcp   unixd-secrets unixd-cache  unixd-protocol  (re-exports)
         │           │            │              │           │              │
         │           │            └──────┬───────┘           │              │
         └───────────┴────────────┬──────┴───────────────────┴──────────────┘
                                  ▼
                              unixd-os
```

- `unixd-os`: safe Unix OS primitives (`rustix` only; optional `serde`, `tracing`, `allow-debug`). Owns `RuntimeDir` with automatic `sun_path` fallback and `SocketKey`, atomic `0600` socket binding with host listen backlog, `verify_activated_socket`, named socket activation (`activate_named_socket` / `activate_named_sockets`), `ActivityTransaction` (`xpc_transaction_*` on macOS), native kernel `Poller` (`kqueue(2)` on macOS, `epoll(7)` on Linux) with signals, atomic-rename file watch, process exit watch, and macOS `EVFILT_MEMORYSTATUS` pressure reclamation, `PeerIdentity` / `PeerPolicy` (macOS `LOCAL_PEERTOKEN` + Security.framework Developer ID `SecCode` checks; Linux `SO_PEERCRED` + `SO_PEERPIDFD` + `/proc/<pid>/exe`), `check_process_binary`, `O_NOFOLLOW` private directories and files, verified `(dev, ino)` `InstanceLock` / `StartLock` / `KeyLockGuard` and non-leaking `wait_for_release`, hardened `SpawnSpec` (`ETXTBSY`, `setsid`, `EnvPolicy`, stderr capture, reaping), `harden_process`, opt-in `deny_debugger_attach` (`PT_DENY_ATTACH`), macOS `kern.maxfilesperproc`, `memory::reclaim`, `Clock` / `ManualClock`, guard-managed `Shutdown`, and zero-dependency `duration::parse`.
- `unixd-protocol`: `Protocol`, `ProtocolRange`, externally-tagged handshake and RPC envelopes (`Hello`, `HelloReply`, `Refusal`, `RpcRequest`, `RpcResponse`, `Outcome`, `Fault`, `Failure`, `DaemonHealth`) with zero `#[serde(flatten)]`, pluggable `FrameCodec` (`NdjsonCodec`, `LengthPrefixedCodec`), 64 KiB buffered `FrameStream`, non-blocking `FrameBuffer`, and `Limits` / `Lifecycle`.
- `unixd-cache`: bounded synchronous on-disk response cache over `unixd-os` with two freshness horizons, fixed stale-if-error matrix, cross-process key locks, single-pass `&RawValue` decoding, atomic writes, `CACHEDIR.TAG`, and LRU pruning.
- `unixd-service`: `launchd` and `systemd --user` named socket-activation unit installation with explicit `InstallOptions::env`, `working_dir`, log paths, control-character validation, macOS `ProcessType` / `EnablePressuredExit` / `EnableTransactions` defaults, `SMAppService` bundled-agent registration and Login Items status checks via a small Objective-C `cc` shim, `adopt_activated_listener`, and zero-downtime dual-slot `upgrade_handoff`.
- `unixd-secrets`: in-memory zeroized `SecretStore` with monotonic `Epoch` fencing (`put_if_current`, `remove_many`), deterministic `Clock`, core-dump hardening, and zero-wakeup condvar sweeping, plus zero-Tokio persistent OS `keystore` backends (macOS Data Protection Keychain with `Local` and `ICloud` `kSecAttrSynchronizable` sync and Developer ID verification; Linux `CREDENTIALS_DIRECTORY` and kernel `keyutils`).
- `unixd-mcp`: zero-Tokio Streamable HTTP/1.1 + SSE MCP server over private `0600` Unix sockets (`McpUdsServer`), shared local loopback MCP router (`McpRouter`) with strict `Host`/`Origin`/constant-time bearer-token defenses and Data Protection Keychain / `LocalAuthentication` / `PeerPolicy` export socket support, and stateless stdio-to-UDS bridge (`stdio_bridge`).
- `unixd-tokio`: sole Tokio crate in the workspace; provides `Semaphore`-bounded `AsyncRpcServer` sharing `unixd-os` `Shutdown`, native `AsyncRpcClient`, lock-safe `AsyncSingleFlight`, and `AsyncFrameStream`.
- `unixd`: bare facade plus feature-gated sync engines (`client`, `mux`, `rpc`) and opt-in leaf re-exports (`service`, `secrets`, `cache`, `mcp`, `tokio`, `tracing`).

`cargo-deny` `wrappers` enforces that `tokio`/`tokio-util` live only in `unixd-tokio`, `secrecy` only in `unixd-secrets`, `plist`/`indoc` only in `unixd-service`, `cc` only in `unixd-service` and `unixd-mcp`, `sha2` only in `unixd-cache`, and `signal-hook` nowhere in the workspace.

## 2. Startup, activation, and upgrades

Two listener acquisition modes exist, never mixed on one listener:

1. **Named service-manager socket activation (`ListenerSource::ActivatedNamed`):**
   - `launchd` named `Sockets` dictionaries (no `inetdCompatibility`, defaulting to `ProcessType = "Interactive"`, `EnablePressuredExit = true`, `EnableTransactions = true`) on macOS or `systemd --user` `.socket` units with `FileDescriptorName=` (no `StandardInput=socket`, `Accept=no`, `StartLimitBurst=100` per 10 s, `TriggerLimitBurst=200` per 2 s) on Linux own the socket.
   - `ListenerSource::ActivatedNamed` adopts named descriptors through `launch_activate_socket` on macOS and `LISTEN_PID` / `LISTEN_FDS` / `LISTEN_FDNAMES` on Linux without touching fd `0`, clears Linux activation env vars before any handler or child runs, verifies `0600` mode inside a `0700` user-owned directory, and never unlinks the socket on exit.
   - On macOS, `unixd-service` registers bundled agents (`Contents/Library/LaunchAgents` with `BundleProgram`) via `SMAppService` and checks per-user plists via `SMAppService.statusForLegacyPlist(at:)`, returning `InstallError::ApprovalRequired` when disabled in Login Items.
   - Daemons hold an `ActivityTransaction` (`xpc_transaction_begin` / `xpc_transaction_end` on macOS) across every active request or client session so `launchd` pressured exit never terminates in-flight work.
   - Zero-downtime upgrades install into the alternate slot (`slot-a` / `slot-b`), swap the active symlink atomically via `rename(2)`, drain the retired slot until idle or `drain_timeout`, and detect stale running executables via `check_process_binary`.
2. **Hardened on-demand self-spawn (`ListenerSource::Managed` + `AutoStart`):**
   - Client acquires `<dir>/start.lock` (verified `(dev, ino)` blocking `flock`), re-checks the socket, spawns the daemon through `unixd_os::process::spawn_and_wait_ready` (`setsid`, `cwd = "/"`, `ETXTBSY` retries, `poll`-bounded readiness pipe honoring caller deadline, stderr capture and reaping on early exit or timeout).
   - Daemon acquires `<dir>/daemon.lock`, removes a stale socket only after `ConnectionRefused` under that lock, binds `<dir>/<socket>` atomically at `0600` under `UMASK_LOCK` with host listen backlog, and writes `ready\n`.

## 3. Event loop, framing, protocol negotiation, and peer identity

- **Native kernel event loop (`Poller`):** `unixd-os::events::Poller` runs persistent `kqueue(2)` on macOS and `epoll(7)` on Linux, delivering early peer hangup (`EV_EOF` / `EPOLLRDHUP`), kernel signals (`EVFILT_SIGNAL` / `signalfd(2)`), atomic-rename file watching (`O_EVTONLY` + `EVFILT_VNODE` / `inotify(7)` with configurable debounce), process exit watching (`EVFILT_PROC` / `pidfd_open(2)`), and macOS memory-pressure reclamation (`EVFILT_MEMORYSTATUS` -> `memory::reclaim`).
- **Peer identity and signing policies:** every accepted socket evaluates `PeerPolicy` before reading a single byte; mismatches close with zero bytes written and no peer identity in logs or errors. UID policies check `SO_PEERCRED` / `getpeereid`; macOS signing policies (`RequireTeamId`, `RequireSigningId`, `RequireEntitlement`, `RequireCdHash`) validate `LOCAL_PEERTOKEN` (`audit_token_t`) against Security.framework Developer ID requirements with hardened runtime and reject unsigned or ad-hoc peers.
- **Framing:** `FrameCodec` supports `NdjsonCodec` (incremental `memchr` scanning only newly arrived bytes) and `LengthPrefixedCodec` (4-byte big-endian length checked before allocation). Blocking I/O reads in 64 KiB chunks into `FrameStream` so post-handshake pipelined frames stay intact; drained buffers larger than `Limits::retained_buffer_bytes` shrink back to zero.
- **Protocol ranges:** servers advertise `ProtocolRange { min, max }`. `Mux` replies `HelloReply::Welcome { protocol, meta }` or `HelloReply::Refused(Refusal::ProtocolMismatch { min, max } | Refusal::Rejected { code, message })`. RPC servers reply `Outcome::Err(Fault::unsupported_protocol(...))`.
- **Single-threaded `Mux`:** runs directly on `Poller`, bounds per-client outbound queues (`Limits::client_queue`), drops slow clients without livelocking beside idle clients, supports lock-free slot-keyed `HubHandle::offer_coalesced` and re-entrant-safe `HubHandle::send_matching`, and drains under `Lifecycle::drain_timeout`.

## 4. On-disk cache (`unixd-cache`)

- **Horizons and stale-if-error:** fresh entries answer without upstream calls; stale entries answer only after timeout, network error, HTTP `429`, or HTTP `5xx` (`Failure::serves_stale`).
- **Concurrency and crash safety:** per-key exclusive `KeyLockGuard` (unlinked on `Drop`), maintenance lock excluding `clear`, single-pass `&RawValue` lookup, atomic `tempfile` + `sync_all` + rename + `sync_dir`, `0700`/`0600` `O_NOFOLLOW` storage, `CACHEDIR.TAG`, and bounded LRU/size/age prune.

## 5. Secrets (`unixd-secrets`)

- In-memory `SecretStore` keeps secrets in `SecretBox`, process hardened (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), zeroed on drop/expiry/remove/clear, redacted from `Debug`.
- Monotonic `Epoch` fencing rejects stale write-backs after keyed or full clears (`put_if_current`), with bounded `key_clear_epochs` compaction.
- Persistent OS `keystore` backends return `SecretBox<String>` with zero Tokio and zero external FFI crates:
  - macOS (`keystore::macos::MacosKeychain`): pure-Rust `Security.framework` Data Protection Keychain (`KeychainSync::Local` device-only or `KeychainSync::ICloud` `kSecAttrSynchronizable`), optional `access_group`, fail-closed Developer ID verification (`is_developer_id_signed()`), and zero Legacy Login Keychain or ad-hoc fallback; shared by `unixd-mcp` and downstream tools.
  - Linux (`keystore::linux`): `CredentialsDir` (`$CREDENTIALS_DIRECTORY` with `O_NOFOLLOW | O_NONBLOCK` symlink/FIFO rejection and bounded reads) and `KeyutilsKeystore` (direct Linux `add_key` / `keyctl` syscalls on `x86_64` and `aarch64`, using `KEYCTL_SEARCH` with no destination linking).

## 6. Single-daemon Streamable HTTP MCP (`unixd-mcp`)

- **UDS Streamable HTTP MCP (`McpUdsServer`):** serves HTTP/1.1 `POST` (JSON-RPC / SSE), `GET` (SSE event stream), and `DELETE` (session teardown) with `Mcp-Session-Id` directly over `0600` Unix sockets, enforcing `PeerPolicy` before reading a byte, rejecting HTTP request-smuggling (`TE+CL` and duplicate conflicting `Content-Length`), and holding `ActivityTransaction` guards for every request.
- **Shared local loopback router (`McpRouter`):** binds strictly to loopback (`127.0.0.1:<port>` or `[::1]:<port>`, refusing non-loopback `--listen` / `UNIXD_MCP_LISTEN`), validates `Host` (`127.0.0.1:<port>`, `[::1]:<port>`, `localhost:<port>` -> `403`), rejects browser `Origin` headers unless explicitly allowlisted (`403`), verifies a 256-bit bearer token in constant time (`401`), validates percent-decoded `/mcp/<tool>` against `^[a-z0-9][a-z0-9_-]{0,63}$` (`400`), enforces symlink-safe containment under canonical `<runtime-dir>`, supports an explicit per-tool allowlist (`403`), streams live SSE responses, and writes a `0600` `router.json` discovery file containing only `{"listen": ...}` (never the bearer token) that cleans up on exit.
- **Bearer token storage and export:** signed macOS Developer ID builds store the bearer token only in the Data Protection Keychain (`kSecUseDataProtectionKeychain`, `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`, never writing a plaintext file) and gate export on `LocalAuthentication` (`export_with_presence`) or a `PeerPolicy`-verified `TokenExportServer` socket; Linux and unsigned local dev macOS builds use a `0600` atomic runtime file.
- **Stateless stdio bridge (`stdio_bridge` / `run_stdio_bridge`):** translates newline-delimited JSON-RPC over `stdin`/`stdout` into Streamable HTTP `POST` / SSE calls against `<tool>-mcp.sock`, reuses `Mcp-Session-Id`, supports bounded concurrent pipelining, and drains pending in-flight responses under `HttpLimits::drain_timeout` on `stdin` EOF before exiting `0` without stopping the shared daemon.

## 7. Configurable limits

Every limit has a measured default, a public override, and a disable path (`0`, `0s`, or `false`):

- `Limits`: `max_frame_bytes` (16 MiB), `retained_buffer_bytes` (32 KiB), `client_queue` (64), `handshake_timeout` (5 s), `read_timeout` (10 s), `write_timeout` (10 s), `rpc_workers` (4), `max_concurrent_rpc` (64).
- `Lifecycle`: `idle_timeout` (10 m), `drain_timeout` (5 s), `reclaim_on_idle` (`true`), `reclaim_on_pressure` (`true`).
- `WatchOptions`: `debounce` (50 ms; `0s` disables).
- `SecretLimits`: `idle` (10 m), `max_age` (2 h), `sweep_every` (1 m).
- `HttpLimits` (`unixd-mcp`): `max_header_bytes` (16 KiB), `max_header_count` (64), `max_body_bytes` (16 MiB), `header_timeout` (5 s), `body_timeout` (30 s), `write_timeout` (10 s), `idle_timeout` (10 m), `drain_timeout` (10 s), `max_concurrent_connections` (64).
- `unixd_cache::Limits`: `max_entry_bytes` (8 MiB), `hard_entries` (10,000), `hard_bytes` (256 MiB), `target_entries` (8,000), `target_bytes` (200 MiB), `unused_after` (30 d), `sweep_every` (24 h), `touch_after` (1 h).
