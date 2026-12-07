# Proposal

## Motivation

`unixd` 0.0.7 already runs per-user daemons on macOS and Linux, yet two gaps remain when compared with native macOS system daemons and multi-client agent tool servers.

1. **Legacy activation and coarse OS bindings on macOS:**
   - [`unixd-service`][unixd-service] writes `inetdCompatibility = { Wait = true }` plists on macOS and `StandardInput=socket` units on Linux.
     Both bind a single listener to fd `0`, hijack `stdin`, omit `ProcessType`, `EnablePressuredExit`, and `EnableTransactions`, drop connections during `bootout` upgrades, and miss Login Items approval errors.
   - [`unixd-os`][unixd-os] checks peers with `getpeereid(2)` only (UID without PID, kernel `audit_token_t`, or Security.framework code signing).
   - [`unixd`][unixd-crate] polls connections with `poll(2)` rebuilds instead of `kqueue(2)` / `epoll(7)`, and triggers [`memory::reclaim`][memory-rs] only on idle timers rather than kernel memory pressure events.
2. **Process multiplication across agent MCP sessions:**
   - Today each stdio Model Context Protocol (MCP) client spawns its own copy of every CLI server, duplicating caches, indexes, and memory across concurrent agent sessions.
   - Running one socket-activated `unixd` daemon per tool behind one shared local Streamable HTTP router and a thin stateless stdio-to-socket bridge eliminates per-session daemon copies while keeping zero per-tool TCP ports.

This change belongs to [UXD-012][tasks].

## Changes

1. Replace legacy stdin activation with native named socket activation (`launch_activate_socket` on macOS, `LISTEN_FDS` / `LISTEN_FDNAMES` on Linux), macOS `ProcessType`, `EnablePressuredExit`, `EnableTransactions`, bundled `SMAppService` agent support and Login Items checks, and zero-downtime dual-slot socket handoff in [`unixd-service`][unixd-service] and [`unixd`][unixd-crate].
2. Extend [`unixd-os`][unixd-os] peer checks to `PeerIdentity` (`LOCAL_PEERTOKEN` / `LOCAL_PEERPID`, `proc_pidpath`, and strict Apple-anchored Developer ID `SecCode` checks that reject ad-hoc signatures on macOS; `SO_PEERCRED` / `SO_PEERPIDFD` on Linux) plus opt-in `PT_DENY_ATTACH` hardening.
3. Replace `poll(2)` with a zero-Tokio native kernel event loop (`kqueue(2)` on macOS, `epoll(7)` on Linux) adding `EVFILT_SIGNAL` / `signalfd`, `EVFILT_VNODE` (`O_EVTONLY`) / `inotify` config watching, `EVFILT_PROC` / `pidfd` exit watching, and macOS `EVFILT_MEMORYSTATUS` pressure hooks.
4. Add a new `unixd-mcp` crate providing Streamable HTTP over Unix sockets and a thin stateless stdio-to-UDS bridge. Include one shared local loopback Streamable HTTP router with strict `Host`, `Origin`, and bearer-token checks backed by Apple Data Protection Keychain on signed macOS builds and `0600` runtime files on Linux.

## Capabilities

### New Capabilities

- `macos-native-activation`: named `launch_activate_socket` and `LISTEN_FDNAMES` activation, `ProcessType`, `EnablePressuredExit`, `EnableTransactions`, Login Items errors, and dual-slot atomic socket handoff.
- `native-peer-identity`: TOCTOU-free `audit_token_t` and `SecCode` signing checks on macOS, `SO_PEERCRED` / `SO_PEERPIDFD` on Linux, `PeerPolicy`, and opt-in `PT_DENY_ATTACH`.
- `native-kernel-events`: `kqueue(2)` / `epoll(7)` readiness, kernel signals, `O_EVTONLY` / `inotify` file watches, `EVFILT_PROC` / `pidfd`, and `EVFILT_MEMORYSTATUS` reclaim triggers.
- `mcp-router-and-bridge`: local Streamable HTTP MCP over Unix sockets, shared loopback MCP router, and stateless stdio-to-UDS bridge.

## Impact

1. Code: `crates/unixd-os`, `crates/unixd-service`, `crates/unixd`, and new `crates/unixd-mcp`.
2. Dependencies: zero Tokio in `unixd-os`, `unixd-service`, and `unixd`; macOS Security.framework FFI isolated in `unixd-os`; HTTP/1.1 parsing isolated in `unixd-mcp`.
3. Compatibility: drops legacy `inetdCompatibility` and `StandardInput=socket` in favor of named socket activation across the `0.0.x` workspace before `1.0.0`.

[unixd-service]: ../../../../crates/unixd-service/src/lib.rs
[unixd-os]: ../../../../crates/unixd-os/src/lib.rs
[unixd-crate]: ../../../../crates/unixd/src/lib.rs
[memory-rs]: ../../../../crates/unixd-os/src/memory.rs
[tasks]: ../../../../tasks.yaml
