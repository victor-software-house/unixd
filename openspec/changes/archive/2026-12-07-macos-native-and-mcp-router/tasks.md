# Tasks: native macOS parity and single-daemon MCP router

Tracked as [UXD-012][tasks].
Compile, format, lint, and test checks run in PR CI on Linux and macOS runners.

## 1. Native peer identity and hardening (`unixd-os`)

- [x] 1.1 Add `PeerIdentity`, `PeerPolicy`, macOS `LOCAL_PEERTOKEN` / `LOCAL_PEERPID` / `proc_pidpath` / Security.framework Developer ID `SecCode` checks (rejecting unsigned and ad-hoc `kSecCodeSignatureAdhoc` peers), and Linux `SO_PEERCRED` / `SO_PEERPIDFD` / `/proc/<pid>/exe` checks in [`identity.rs`][identity-rs].
  Verify: integration tests pass on both Linux and macOS CI, accepting matching peers and rejecting mismatched or ad-hoc peers.
- [x] 1.2 Add opt-in `hardening::deny_debugger_attach()` (`PT_DENY_ATTACH` on macOS, `UNIXD_ALLOW_DEBUG=1` bypass) in [`hardening.rs`][hardening-rs].
  Verify: unit test verifies the bypass env var and macOS CI verifies the syscall path.

## 2. Native kernel event loop (`unixd-os` and `unixd`)

- [x] 2.1 Add `unixd_os::events::Poller` (`kqueue(2)` on macOS, `epoll(7)` on Linux) with readiness, `EVFILT_SIGNAL`/`signalfd`, `EVFILT_VNODE` (`O_EVTONLY`)/`inotify` file watch, `EVFILT_PROC`/`pidfd` exit watch, and macOS `EVFILT_MEMORYSTATUS` pressure callbacks.
  Verify: tests prove atomic-rename file watch delivery, child exit watch, signal delivery, and pressure reclaim hook.
- [x] 2.2 Switch [`unixd`][unixd-crate] `Mux` and `Signal` onto `unixd_os::events::Poller` and drop `signal-hook` from `Cargo.toml` and `deny.toml`.
  Verify: all existing `unixd` mux, rpc, single-flight, and shutdown tests pass in CI with zero `signal-hook` dependency.

## 3. Native activation and dual-slot upgrades (`unixd-service` and `unixd`)

- [x] 3.1 Replace `inetdCompatibility` and `StandardInput=socket` with named `launch_activate_socket` (macOS) and `LISTEN_FDS` / `LISTEN_FDNAMES` (Linux), adding `ProcessType`, `EnablePressuredExit`, `EnableTransactions` (`ActivityTransaction`), and a small ObjC `cc` shim for `SMAppService` bundled agents and Login Items status checks in [`unixd-service`][unixd-service] and [`startup.rs`][startup-rs].
  Verify: rendered plist/unit snapshot tests confirm named sockets and QoS keys, and activation tests adopt multiple named descriptors without touching stdin.
- [x] 3.2 Add dual-slot `upgrade_handoff` with atomic symlink `rename(2)`, graceful drain, and stale-binary detection (`SecCodeCheckValidity` on macOS, `/proc/<pid>/exe` on Linux).
  Verify: upgrade test completes in-flight requests on slot A while new clients connect to slot B with zero failed connects.

## 4. Streamable HTTP MCP router and stdio bridge (`unixd-mcp`)

- [x] 4.1 Add `crates/unixd-mcp` with local HTTP/1.1 + SSE Streamable MCP over Unix sockets and a stateless stdio-to-UDS bridge. Include a shared loopback router (`/mcp/<tool>`) with strict `Host`, `Origin`, and bearer-token checks (`unixd-secrets` Data Protection Keychain on signed macOS builds; `0600` runtime file on Linux).
  Verify: integration tests prove `Host`/`Origin`/token rejection, SSE streaming, multi-session sharing of one daemon, and clean bridge exit on stdin EOF.
- [x] 4.2 Update [`docs/design/daemon-and-cache.md`][contract] to reflect the new crates, named activation, `Poller`, `PeerPolicy`, and `unixd-mcp`.
  Verify: `mise run specs`, `specs:budget`, `lint:prose`, and `verify` pass in CI.

[tasks]: ../../../../tasks.yaml
[identity-rs]: ../../../../crates/unixd-os/src/identity.rs
[hardening-rs]: ../../../../crates/unixd-os/src/hardening.rs
[unixd-crate]: ../../../../crates/unixd/src/lib.rs
[unixd-service]: ../../../../crates/unixd-service/src/lib.rs
[startup-rs]: ../../../../crates/unixd/src/startup.rs
[contract]: ../../../../docs/design/daemon-and-cache.md
