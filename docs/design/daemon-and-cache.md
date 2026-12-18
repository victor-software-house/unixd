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

- `unixd-os`: safe Unix OS primitives (`rustix` only; optional `serde`, `tracing`, `allow-debug`). It provides `RuntimeDir` with automatic `sun_path` fallback and `SocketKey`, atomic `0600` socket binding with host listen backlog, `verify_activated_socket`, named socket activation (`activate_named_socket` / `activate_named_sockets`), and `ActivityTransaction` (`xpc_transaction_*` on macOS). It also implements native kernel `Poller` (`kqueue(2)` on macOS, `epoll(7)` on Linux) with signals, atomic-rename file watch, process exit watch, and macOS `EVFILT_MEMORYSTATUS` pressure reclamation. Peer checks cover `PeerIdentity` / `PeerPolicy` (macOS `LOCAL_PEERTOKEN` + Security.framework Developer ID `SecCode` checks; Linux `SO_PEERCRED` + `SO_PEERPIDFD` + `/proc/<pid>/exe`) and `check_process_binary`. Process and file helpers include `O_NOFOLLOW` private directories and files, `sync_file_barrier` (`F_BARRIERFSYNC` on macOS, `fdatasync` elsewhere), verified `(dev, ino)` `InstanceLock` / `StartLock` / `KeyLockGuard`, non-leaking `wait_for_release`, hardened `SpawnSpec`, `harden_process`, opt-in `deny_debugger_attach`, macOS `kern.maxfilesperproc`, `memory::reclaim`, `Clock` / `ManualClock`, `Shutdown`, and `duration::parse`.
- `unixd-protocol`: `Protocol`, `ProtocolRange`, externally-tagged handshake and RPC envelopes (`Hello`, `HelloReply`, `Refusal`, `RpcRequest`, `RpcResponse`, `Outcome`, `Fault`, `Failure`, `DaemonHealth`) with zero `#[serde(flatten)]`, pluggable `FrameCodec` (`NdjsonCodec`, `LengthPrefixedCodec`), 64 KiB buffered `FrameStream`, non-blocking `FrameBuffer`, and `Limits` / `Lifecycle`.
- `unixd-cache`: bounded synchronous on-disk response and binary blob cache over `unixd-os`. It provides two freshness horizons, a fixed stale-if-error matrix, cross-process key locks, and single-pass `&RawValue` decoding. It also stores content-addressed `blobs/` with optional adaptive `lz4` compression (`lz4_flex`), HTTP `Validator` metadata, zero-rewrite `revalidate`, barrier-ordered atomic writes, `CACHEDIR.TAG`, and unified LRU pruning.
- `unixd-service`: `launchd` and `systemd --user` named socket-activation unit installation with explicit `InstallOptions::env`, `working_dir`, log paths, and control-character validation. It sets macOS `ProcessType`, `EnablePressuredExit`, and `EnableTransactions` defaults, registers `SMAppService` bundled agents and checks Login Items status via a small Objective-C `cc` shim, and provides `adopt_activated_listener` and dual-slot `upgrade_handoff`.
- `unixd-secrets`: in-memory zeroized `SecretStore` with monotonic `Epoch` fencing (`put_if_current`, `remove_many`), deterministic `Clock`, core-dump hardening, and zero-wakeup condvar sweeping. It also provides zero-Tokio persistent OS `keystore` backends: macOS Data Protection Keychain (`Local` and `ICloud` `kSecAttrSynchronizable` sync with Developer ID verification) plus Linux `CREDENTIALS_DIRECTORY` and kernel `keyutils`.
- `unixd-mcp`: zero-Tokio Streamable HTTP/1.1 + SSE MCP server over private `0600` Unix sockets (`McpUdsServer`) and a stateless stdio-to-UDS bridge (`stdio_bridge`). It also includes a shared local loopback MCP router (`McpRouter`) with strict `Host`, `Origin`, and constant-time bearer-token defenses backed by Data Protection Keychain, `LocalAuthentication`, or a `PeerPolicy` export socket.
- `unixd-tokio`: sole Tokio crate in the workspace; provides `Semaphore`-bounded `AsyncRpcServer` sharing `unixd-os` `Shutdown`, native `AsyncRpcClient`, lock-safe `AsyncSingleFlight` (`run` and background `trigger`), and `AsyncFrameStream`.
- `unixd`: bare facade plus feature-gated sync engines (`client`, `mux`, `rpc`) and opt-in leaf re-exports (`service`, `secrets`, `cache`, `cache-lz4`, `mcp`, `tokio`, `tracing`).

`cargo-deny` `wrappers` enforces that `tokio`/`tokio-util` live only in `unixd-tokio`, `secrecy` only in `unixd-secrets`, `plist`/`indoc` only in `unixd-service`, `cc` only in `unixd-service` and `unixd-mcp`, `sha2` and `lz4_flex` only in `unixd-cache`, and `signal-hook` nowhere in the workspace.

## 2. Startup, activation, and upgrades

Two listener acquisition modes exist, never mixed on one listener:

1. **Named service-manager socket activation (`ListenerSource::ActivatedNamed`):**
   - `launchd` named `Sockets` dictionaries (no `inetdCompatibility`, defaulting to `ProcessType = "Interactive"`, `EnablePressuredExit = true`, `EnableTransactions = true`) on macOS or `systemd --user` `.socket` units with `FileDescriptorName=` (no `StandardInput=socket`, `Accept=no`, `StartLimitBurst=100` per 10 s, `TriggerLimitBurst=200` per 2 s) on Linux own the socket.
   - `ListenerSource::ActivatedNamed` adopts named descriptors through `launch_activate_socket` on macOS and `LISTEN_PID` / `LISTEN_FDS` / `LISTEN_FDNAMES` on Linux without touching fd `0`. It clears Linux activation env vars before any handler or child runs, verifies `0600` mode inside a `0700` user-owned directory, and never unlinks the socket on exit.
   - On macOS, `unixd-service` registers bundled agents (`Contents/Library/LaunchAgents` with `BundleProgram`) via `SMAppService` and checks per-user plists via `SMAppService.statusForLegacyPlist(at:)`, returning `InstallError::ApprovalRequired` when disabled in Login Items.
   - Daemons hold an `ActivityTransaction` (`xpc_transaction_begin` / `xpc_transaction_end` on macOS) across every active request or client session so `launchd` pressured exit never terminates in-flight work.
   - Zero-downtime upgrades install into the alternate slot (`slot-a` / `slot-b`), swap the active symlink atomically via `rename(2)`, drain the retired slot until idle or `drain_timeout`, and detect stale running executables via `check_process_binary`.
2. **Hardened on-demand self-spawn (`ListenerSource::Managed` + `AutoStart`):**
   - Client acquires `<dir>/start.lock` (verified `(dev, ino)` blocking `flock`), re-checks the socket, spawns the daemon through `unixd_os::process::spawn_and_wait_ready` (`setsid`, `cwd = "/"`, `ETXTBSY` retries, `poll`-bounded readiness pipe honoring caller deadline, stderr capture and reaping on early exit or timeout).
   - Daemon acquires `<dir>/daemon.lock`, removes a stale socket only after `ConnectionRefused` under that lock, binds `<dir>/<socket>` atomically at `0600` under `UMASK_LOCK` with host listen backlog, and writes `ready\n`.

## 3. Event loop, framing, protocol negotiation, and peer identity

- **Native kernel event loop (`Poller`):** `unixd-os::events::Poller` runs persistent `kqueue(2)` on macOS and `epoll(7)` on Linux, delivering early peer hangup (`EV_EOF` / `EPOLLRDHUP`) and kernel signals (`EVFILT_SIGNAL` / `signalfd(2)`). It also supports debounced atomic-rename file watching (`O_EVTONLY` + `EVFILT_VNODE` / `inotify(7)`), process exit watching (`EVFILT_PROC` / `pidfd_open(2)`), and macOS memory-pressure reclamation (`EVFILT_MEMORYSTATUS` -> `memory::reclaim`).
- **Peer identity and signing policies:** every accepted socket evaluates `PeerPolicy` before reading a single byte; mismatches close with zero bytes written and no peer identity in logs or errors. UID policies check `SO_PEERCRED` / `getpeereid`; macOS signing policies (`RequireTeamId`, `RequireSigningId`, `RequireEntitlement`, `RequireCdHash`) validate `LOCAL_PEERTOKEN` (`audit_token_t`) against Security.framework Developer ID requirements with hardened runtime and reject unsigned or ad-hoc peers.
- **Framing:** `FrameCodec` supports `NdjsonCodec` (incremental `memchr` scanning only newly arrived bytes) and `LengthPrefixedCodec` (4-byte big-endian length checked before allocation). Blocking I/O reads in 64 KiB chunks into `FrameStream` so post-handshake pipelined frames stay intact; drained buffers larger than `Limits::retained_buffer_bytes` shrink back to zero.
- **Protocol ranges:** servers advertise `ProtocolRange { min, max }`. `Mux` replies `HelloReply::Welcome { protocol, meta }` or `HelloReply::Refused(Refusal::ProtocolMismatch { min, max } | Refusal::Rejected { code, message })`. RPC servers reply `Outcome::Err(Fault::unsupported_protocol(...))`.
- **Single-threaded `Mux`:** runs directly on `Poller`, bounds per-client outbound queues (`Limits::client_queue`), drops slow clients without livelocking beside idle clients, supports lock-free slot-keyed `HubHandle::offer_coalesced` and re-entrant-safe `HubHandle::send_matching`, and drains under `Lifecycle::drain_timeout`.

## 4. On-disk cache (`unixd-cache`)

- **Horizons and stale-if-error:** fresh entries answer without upstream calls; stale entries answer only after timeout, network error, HTTP `429`, or HTTP `5xx` (`Failure::serves_stale`).
- **Content-addressed blobs and adaptive codecs:** binary payloads live in immutable `0600` files under `blobs/<sha256>.<ext>` referenced by small metadata entries. With the optional `lz4` feature (`lz4_flex`), `Compression::Auto` skips tiny (`< 1 KiB`) and precompressed formats (`PNG`, `JPEG`, `WebP`, `ZIP`, `gzip`, `zstd`, `WOFF`, media) for zero-copy `raw_path()` reads, and compresses compressible payloads when space savings reach 15%.
- **Validators and concurrency:** entries store optional HTTP `Validator` fields (`etag`, `last_modified`, `content_type`) and support zero-rewrite `KeyLock::revalidate` on `304 Not Modified`. Per-key exclusive `KeyLockGuard` (unlinked on `Drop`), shared/exclusive `maintenance.lock`, barrier-ordered atomic writes (`sync_file_barrier` + rename + `sync_dir`), `CACHEDIR.TAG`, and unified LRU/size/age/orphan blob pruning keep concurrent callers consistent.

## 5. Secrets (`unixd-secrets`)

- In-memory `SecretStore` keeps secrets in `SecretBox`, process hardened (`RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`), zeroed on drop/expiry/remove/clear, redacted from `Debug`.
- Monotonic `Epoch` fencing rejects stale write-backs after keyed or full clears (`put_if_current`), with bounded `key_clear_epochs` compaction.
- Persistent OS `keystore` backends return `SecretBox<String>` with zero Tokio and zero external FFI crates:
  - macOS (`keystore::macos::MacosKeychain`): pure-Rust `Security.framework` Data Protection Keychain (`KeychainSync::Local` device-only or `KeychainSync::ICloud` `kSecAttrSynchronizable`), optional `access_group`, fail-closed Developer ID verification (`is_developer_id_signed()`), and zero Legacy Login Keychain or ad-hoc fallback; shared by `unixd-mcp` and downstream tools.
  - Linux (`keystore::linux`): `CredentialsDir` (`$CREDENTIALS_DIRECTORY` with `O_NOFOLLOW | O_NONBLOCK` symlink/FIFO rejection and bounded reads) and `KeyutilsKeystore` (direct Linux `add_key` / `keyctl` syscalls on `x86_64` and `aarch64`, using `KEYCTL_SEARCH` with no destination linking).

## 6. Single-daemon Streamable HTTP MCP (`unixd-mcp`)

- **UDS Streamable HTTP MCP (`McpUdsServer`):** serves HTTP/1.1 `POST` (JSON-RPC / SSE), `GET` (SSE event stream), and `DELETE` (session teardown) with `Mcp-Session-Id` directly over `0600` Unix sockets. It enforces `PeerPolicy` before reading a byte, rejects HTTP request-smuggling (`TE+CL` and duplicate conflicting `Content-Length`), and keeps an `ActivityTransaction` guard active for every request.
- **Shared local loopback router (`McpRouter`):** binds strictly to loopback (`127.0.0.1:<port>` or `[::1]:<port>`, refusing non-loopback `--listen` / `UNIXD_MCP_LISTEN`), validates `Host` (`127.0.0.1:<port>`, `[::1]:<port>`, `localhost:<port>` -> `403`), and rejects browser `Origin` headers unless explicitly allowlisted (`403`). It verifies a 256-bit bearer token in constant time (`401`), validates percent-decoded `/mcp/<tool>` against `^[a-z0-9][a-z0-9_-]{0,63}$` (`400`), enforces symlink-safe containment under canonical `<runtime-dir>`, and supports an explicit per-tool allowlist (`403`). It streams live SSE responses and writes a `0600` `router.json` discovery file containing only `{"listen": ...}` (never the bearer token) that cleans up on exit.
- **Bearer token storage and export:** signed macOS Developer ID builds store the bearer token only in the Data Protection Keychain (`kSecUseDataProtectionKeychain`, `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`, never writing a plaintext file). Signed builds gate export on `LocalAuthentication` (`export_with_presence`) or a `PeerPolicy`-verified `TokenExportServer` socket; Linux and unsigned local dev macOS builds use a `0600` atomic runtime file.
- **Stateless stdio bridge (`stdio_bridge` / `run_stdio_bridge`):** translates newline-delimited JSON-RPC over `stdin`/`stdout` into Streamable HTTP `POST` / SSE calls against `<tool>-mcp.sock`, reuses `Mcp-Session-Id`, and supports bounded concurrent pipelining. On `stdin` EOF it drains pending in-flight responses under `HttpLimits::drain_timeout` and exits `0` without stopping the shared daemon.

## 7. Configurable limits

Every limit has a measured default, a public override, and a disable path (`0`, `0s`, or `false`):

- `Limits`: `max_frame_bytes` (16 MiB), `retained_buffer_bytes` (32 KiB), `client_queue` (64), `handshake_timeout` (5 s), `read_timeout` (10 s), `write_timeout` (10 s), `rpc_workers` (4), `max_concurrent_rpc` (64).
- `Lifecycle`: `idle_timeout` (10 m), `drain_timeout` (5 s), `reclaim_on_idle` (`true`), `reclaim_on_pressure` (`true`).
- `WatchOptions`: `debounce` (50 ms; `0s` disables).
- `SecretLimits`: `idle` (10 m), `max_age` (2 h), `sweep_every` (1 m).
- `HttpLimits` (`unixd-mcp`): `max_header_bytes` (16 KiB), `max_header_count` (64), `max_body_bytes` (16 MiB), `header_timeout` (5 s), `body_timeout` (30 s), `write_timeout` (10 s), `idle_timeout` (10 m), `drain_timeout` (10 s), `max_concurrent_connections` (64).
- `unixd_cache::Limits`: `max_entry_bytes` (8 MiB), `hard_entries` (10,000), `hard_bytes` (256 MiB), `target_entries` (8,000), `target_bytes` (200 MiB), `unused_after` (30 d), `sweep_every` (24 h), `touch_after` (1 h).
