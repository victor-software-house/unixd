# Design: native macOS parity and single-daemon MCP router

This design covers [UXD-012][tasks] and extends the [workspace contract][contract].

## 1. Crate boundaries

```text
                       unixd (facade + sync mux/rpc/client)
   ┌─────────────┬──────────┬───────────┬────────────┬──────────────┬───────────────┐
   ▼             ▼          ▼           ▼            ▼              ▼               ▼
unixd-mcp  unixd-tokio unixd-service unixd-secrets unixd-cache unixd-protocol   unixd-os
```

1. `unixd-os` stays zero-async and zero-Swift-runtime, keeping every crate publishable on `crates.io` for `arm64` macOS 27+. It uses Rust plus C FFI (`libSystem`, `Security.framework`, `libxpc`) for macOS `launch_activate_socket`, `LOCAL_PEERTOKEN`, strict Developer ID `SecCode`, `kqueue(2)` / `epoll(7)`, `O_EVTONLY`, `EVFILT_MEMORYSTATUS`, and opt-in `PT_DENY_ATTACH`.
2. `unixd-service` owns named `Sockets` plists, `ProcessType`, `EnablePressuredExit`, `EnableTransactions`, a small ObjC `.m` shim (built via the `cc` crate, zero Swift runtime) for `SMAppService` bundled and legacy agents, dual-slot handoff, and `systemd` `FileDescriptorName=` units.
3. `unixd` replaces `mux/poll.rs` with [`unixd-os` `events/poller.rs`][poller-rs] and exposes multi-socket activation.
4. `unixd-mcp` isolates local HTTP/1.1 + Server-Sent Events (SSE) MCP framing, the shared loopback router, and the stateless stdio-to-UDS bridge without pulling HTTP into `unixd-os` or `unixd-protocol`.

## 2. Native socket activation and dual-slot upgrades

### 2.1 Named activation instead of fd 0

1. **macOS:** [`macos.rs`][macos-rs] drops `inetdCompatibility` and writes named entries under `Sockets` (`SockFamily = "Unix"`, `SockPathName`, `SockPathMode = 0o600`).
   On startup, `unixd-os` calls `launch_activate_socket(name, &fds, &count)` (`<launch.h>`), copies the descriptor list, calls `free(fds)`, sets `O_CLOEXEC` and `O_NONBLOCK`, and verifies `0600` inside a `0700` user directory.
2. **Linux:** [`linux.rs`][linux-rs] drops `StandardInput=socket` and writes `FileDescriptorName=<name>` in each `.socket` unit.
   On startup, `unixd-os` checks `LISTEN_PID == getpid()`, parses `LISTEN_FDS` and `LISTEN_FDNAMES` starting at fd `3`, sets `O_CLOEXEC` and `O_NONBLOCK`, and clears `LISTEN_*` env vars so child processes never inherit them.
3. **macOS agent QoS and transactions:**
   - `InstallOptions::process_type` defaults to `ProcessType::Interactive` (`"Interactive"` in plist) so `launchd` does not throttle interactive CLI or MCP daemons.
     Override: `ProcessType::Standard` or `ProcessType::Background`.
     Disable: `InstallOptions::without_process_type()`.
   - `InstallOptions::pressured_exit` defaults to `true` (`EnablePressuredExit = true`, `EnableTransactions = true`).
     While handling an active request or session, the daemon guards work with an `ActivityTransaction` (`xpc_transaction_begin` / `xpc_transaction_end` on macOS; no-op on Linux) so `launchd` only terminates an idle daemon.
     Disable: `InstallOptions::with_pressured_exit(false)`.
4. **Bundled `SMAppService` agents and Login Items approval (Tier 2, zero Swift runtime):**
   - macOS targets `arm64` on macOS 27+ and assumes real Apple Developer ID signing with hardened runtime (never ad-hoc signing, and never a hardcoded Team ID in public repositories).
   - For fixed-plist agents inside a signed `.app` bundle (`Contents/Library/LaunchAgents` with `BundleProgram`), `unixd-service` registers and queries status via a small ObjC `cc` shim calling `SMAppService.agent(plistName:)` so Login Items displays the app's name and icon.
   - For per-user plists under `~/Library/LaunchAgents` (where `SockPathName` or `ProgramArguments` vary per user), `unixd-service` supports `AssociatedBundleIdentifiers` and checks `SMAppService.statusForLegacyPlist(at:)` through the same shim on bootstrap failure, returning `InstallError::ApprovalRequired` when disabled in Login Items.

### 2.2 Dual-slot zero-downtime handoff

1. `unixd-service::upgrade_handoff` installs the new version in the inactive slot (`slot-a` or `slot-b`), starts it so `launchd` or `systemd` binds its socket, and atomically swaps `<name>.sock` via temp symlink plus `rename(2)`. It then sends a drain notice to the old slot and retires it once connections finish or `drain_timeout` elapses.
2. **Stale binary detection:** macOS checks `SecCodeCopyGuestWithAttributes` + `SecCodeCheckValidity` (`errSecCSStaticCodeChanged`) plus `proc_pidpath`; Linux checks `/proc/<pid>/exe` for `(deleted)` or path mismatch.
3. **Override and disable:** single-slot `unixd_service::install` stays available for services that want in-place replacement; `HandoffOptions::drain_timeout` overrides the default `30 s` wait (`0s` disables graceful wait).

### 2.3 Alternatives considered

- **Keeping `inetdCompatibility` + fd 0:** deprecated on macOS, prevents activating multiple named sockets in one process, and hijacks `stdin`.
- **Using `launchctl kickstart -k` only:** kills in-flight requests on every upgrade instead of draining across an atomic symlink swap.

## 3. Native peer identity and process hardening

1. **Typed `PeerIdentity` in [`identity.rs`][identity-rs]:**
   - Always captures `uid`, `gid`, and `pid`.
   - macOS reads `LOCAL_PEERTOKEN` (`audit_token_t`, kernel-authenticated and immune to PID reuse) and `LOCAL_PEERPID` via `getsockopt(SOL_LOCAL, ...)`, resolves `proc_pidpath`, and queries Security.framework (`SecCodeCopyGuestWithAttributes` with `kSecGuestAttributeAudit`, `SecCodeCheckValidity`, `SecCodeCopySigningInformation`) when `PeerPolicy` requires signing checks.
   - Linux reads `SO_PEERCRED`, optional `SO_PEERPIDFD`, and `/proc/<pid>/exe`.
2. **`PeerPolicy` (real Apple signing, no ad-hoc fallback):**
   - Default: same effective UID (`PeerPolicy::SameUid`, plus root `0` for `launchd` listeners in `trusted_listener`).
   - macOS signing policies (`RequireTeamId`, `RequireSigningId`, `RequireEntitlement`, `RequireCdHash`) require a valid Apple-anchored code signature (`anchor apple generic`, hardened runtime, non-empty Team ID) and explicitly reject unsigned and ad-hoc (`kSecCodeSignatureAdhoc`) peers.
   - Never fall back to ad-hoc signatures; local unsigned tests explicitly configure `PeerPolicy::SameUid`.
   - Override: `ServerConfig::with_peer_policy(policy)`.
3. **Opt-in macOS `PT_DENY_ATTACH`:**
   - [`hardening::harden_process`][hardening-rs] keeps `RLIMIT_CORE = 0` on both OSes and `PR_SET_DUMPABLE = 0` on Linux (which already blocks same-UID ptrace on Linux); macOS debuggers still work in tests because `PT_DENY_ATTACH` is not applied implicitly.
   - New `hardening::deny_debugger_attach()` calls `ptrace(PT_DENY_ATTACH, 0, 0, 0)` on macOS (no-op on Linux where `PR_SET_DUMPABLE` already blocks ptrace).
     Disable: do not call it; only debug builds (`cfg(debug_assertions)`) or the opt-in `allow-debug` feature honor `UNIXD_ALLOW_DEBUG=1`, and release builds always ignore it.

### 3.1 Alternatives considered

- **Using `LOCAL_PEERPID` + `kSecGuestAttributePid` alone:** vulnerable to PID recycling races between `getsockopt` and Security.framework lookup.
  `LOCAL_PEERTOKEN` (`audit_token_t`) removes that race in the kernel.

## 4. Zero-Tokio native kernel event loop (`kqueue` and `epoll`)

1. `unixd-os::events::Poller` wraps `kqueue(2)` on macOS and `epoll(7)` on Linux behind one tiny trait-free API (zero async runtime, zero per-tick `Vec<PollFd>` rebuild):
   - Socket readiness (`READ`, `WRITE`, early `EOF` via `EV_EOF` / `EPOLLRDHUP`).
   - Native signals (`EVFILT_SIGNAL` on macOS, `signalfd(2)` on Linux), removing `signal-hook` self-pipes from `unixd`.
   - File and folder watching (`EVFILT_VNODE` on `O_EVTONLY` descriptors on macOS, `inotify(7)` on Linux) with debounced atomic-rename reload support.
   - Process exit watching (`EVFILT_PROC` `NOTE_EXIT` on macOS, `pidfd_open(2)` on Linux).
   - macOS memory pressure (`EVFILT_MEMORYSTATUS` warn/critical) calling [`memory::reclaim`][memory-rs] (`malloc_zone_pressure_relief(NULL, 0)`) and an optional user callback.
2. **Overrides and disable paths:**
   - `Lifecycle::reclaim_on_pressure` defaults to `true`; setting `false` disables `EVFILT_MEMORYSTATUS` registration.
   - `WatchOptions::debounce` defaults to `50 ms`; `0s` disables debouncing.

### 4.1 Alternatives considered

- **Keeping `poll(2)` in `unixd`:** O(N) scan per wakeup, cannot receive kernel `EVFILT_VNODE`, `EVFILT_PROC`, or `EVFILT_MEMORYSTATUS` events without extra threads or polling.
- **Requiring Tokio for `kqueue`/`epoll`:** violates the zero-Tokio foundation of `unixd-os` and `unixd`.

## 5. Single-daemon Streamable HTTP MCP router and stdio bridge (`unixd-mcp`)

```text
Agent (HTTP MCP) ──► loopback router (127.0.0.1:<port>/mcp/<tool>) ──► UDS (0600) ──► tool daemon (1 process, idle-exit)
Agent (stdio MCP) ─► thin stdio bridge (`tool mcp --stdio`) ─────────► UDS (0600) ──┘
```

1. **Tool daemon socket endpoint:**
   - Each tool runs one socket-activated `unixd` daemon listening on its private `0600` Unix socket (zero per-tool TCP ports).
   - Daemons speak Streamable HTTP/1.1 MCP over the Unix socket (`POST` JSON-RPC request/response or SSE stream, `GET` SSE stream, `DELETE` session end, `Mcp-Session-Id` header) or reuse `unixd-protocol` RPC framing behind an adapter.
2. **Shared local Streamable HTTP router:**
   - One local router process (socket-activated or managed) listens on `127.0.0.1:<port>` (ephemeral by default, recorded in a `0600` runtime discovery file; override: `--listen` or `UNIXD_MCP_LISTEN`, which rejects non-loopback bind addresses).
   - Routes `/mcp/<tool>` to `<runtime-dir>/<tool>/<tool>-mcp.sock`, waking idle tool daemons on first request.
     Rejects (HTTP `400`) any percent-decoded `<tool>` not matching `^[a-z0-9][a-z0-9_-]{0,63}$` and verifies the resolved socket path stays under `<runtime-dir>`.
   - **Confused-deputy boundary:** because the router opens `<tool>-mcp.sock`, the tool daemon's `PeerPolicy` sees the router's peer identity rather than the HTTP client's.
     Tools requiring per-client code-signing `PeerPolicy` SHALL either reject router-proxied sockets (accepting direct Unix socket clients only) or require an equivalent per-tool `RouterPolicy` check before forwarding.
   - **Security checks (enabled by default):**
     - Rejects any request whose `Host` header does not match the actual bound loopback literal (`127.0.0.1:<port>` or `[::1]:<port>`) or `localhost:<port>` (stops DNS rebinding).
     - Rejects any request with an `Origin` header outside `RouterPolicy::allowed_origins` (empty by default, rejecting all browser origins).
     - Requires `Authorization: Bearer <token>` using a random 256-bit secret held in [`unixd-secrets`][unixd-secrets], compared in constant time.
       Developer ID signed macOS builds store the secret only in the macOS Data Protection Keychain (`kSecUseDataProtectionKeychain` under the signed binary's `keychain-access-groups`). They never persist it in a plaintext discovery file (the `0600` discovery file records only the bound address and port).
       Linux and unsigned local dev/test macOS builds store the token in a `0600` per-user runtime file (local-UID trust boundary).
       The router fails closed and refuses to bind if no token can be provisioned (disable auth only via explicit `RouterPolicy::without_bearer_auth()` in local tests).
       Third-party HTTP MCP clients outside our Keychain access group get the token through `unixd-mcp token` (requiring interactive `LocalAuthentication` confirmation on signed macOS builds). They can also request it over a token-export Unix socket that verifies the requester via `LOCAL_PEERTOKEN` and `SecCode` against an explicit client allowlist. Alternatively, they connect via the `0600` UDS stdio bridge without an HTTP token.
3. **Stateless stdio-to-UDS bridge (`unixd_mcp::stdio_bridge`):**
   - Connects to the tool's `<tool>-mcp.sock` (triggering `launchd`/`systemd` activation or `AutoStart`), translates each newline-delimited JSON-RPC frame from `stdin` into a Streamable HTTP `POST` (reusing `Mcp-Session-Id`), and writes response or SSE JSON-RPC messages back to `stdout`.
   - On `stdin` EOF, stops reading new requests, drains in-flight daemon responses to `stdout` (bounded by a configurable drain timeout, default `10 s`), then exits `0` without terminating the shared daemon.
   - Ten agent sessions running stdio MCP against one tool spawn ten tiny bridges (<2 MiB each) and **one** shared daemon process.

### 5.1 Alternatives considered

- **One TCP port per tool daemon:** causes port collisions, expands loopback attack surface, and forces manual port allocation.
- **Full tool server per stdio session:** duplicates indexes, caches, and resident memory across every agent session.

[tasks]: ../../../../tasks.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
[poller-rs]: ../../../../crates/unixd-os/src/events/poller.rs
[macos-rs]: ../../../../crates/unixd-service/src/macos.rs
[linux-rs]: ../../../../crates/unixd-service/src/linux.rs
[identity-rs]: ../../../../crates/unixd-os/src/identity.rs
[hardening-rs]: ../../../../crates/unixd-os/src/hardening.rs
[memory-rs]: ../../../../crates/unixd-os/src/memory.rs
[unixd-secrets]: ../../../../crates/unixd-secrets/src/lib.rs
