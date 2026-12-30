# Changelog

## unixd [0.1.0-rc.4](https://github.com/victor-software-house/unixd/compare/v0.1.0-rc.3...v0.1.0-rc.4) - 2026-12-30

- Wake `McpUdsServer::serve` and `McpRouter::serve` through a non-blocking drain pipe when the last in-flight request completes so `HttpLimits::idle_timeout` arms promptly instead of blocking indefinitely after serving requests ([`6914743`](https://github.com/victor-software-house/unixd/commit/6914743c2e5927cf441a6caf9cb1483d156ce5c6)).

## unixd [0.1.0-rc.3](https://github.com/victor-software-house/unixd/compare/v0.1.0-rc.2...v0.1.0-rc.3) - 2026-12-28

- Stop mutating process-wide `umask` inside `unixd_os::socket::bind_private_socket` so concurrent threads creating directories or temporary files keep their execute bits.
  Validate the parent directory via `open(..., O_DIRECTORY | O_NOFOLLOW)` and `fstat` (`0700` user-owned).
  Use `fchmod(fd, 0600)` before `bind` on Linux and `fchmodat(dir_fd, name, 0600, AT_SYMLINK_NOFOLLOW)` before `listen` on macOS ([`03136d3`](https://github.com/victor-software-house/unixd/commit/03136d3fb9d57476996400332560237d7245ac56)).

## unixd [0.1.0-rc.2](https://github.com/victor-software-house/unixd/compare/v0.1.0-rc.1...v0.1.0-rc.2) - 2026-12-18

- Add barrier synchronization (`unixd_os::private::sync_file_barrier`), content-addressed binary blobs with optional adaptive `lz4` compression (`lz4_flex`), HTTP `Validator` metadata with zero-rewrite `KeyLock::revalidate`, unified blob garbage collection in `unixd-cache`, and `AsyncSingleFlight::trigger` for deduplicated background refreshes in `unixd-tokio` ([`4609663`](https://github.com/victor-software-house/unixd/commit/460966302cb41dec6b6daab79e834190b9980bae)).

## unixd [0.1.0-rc.1](https://github.com/victor-software-house/unixd/compare/v0.0.7...v0.1.0-rc.1) - 2026-12-07

- Add native kernel `Poller` (`kqueue`/`kevent64` on macOS, `epoll`/`signalfd`/`inotify`/`pidfd_open` on Linux) with persistent socket readiness, native signal delivery, debounced atomic-rename file watching, child process exit notifications, and macOS `EVFILT_MEMORYSTATUS` memory pressure reclaim callbacks. Switch `Mux` and `RpcServer` onto `Poller`, add `Lifecycle::reclaim_on_pressure`, and remove `signal-hook` ([`18324fb`](https://github.com/victor-software-house/unixd/commit/18324fb6ee1ae9c9775f92d2582e30b28f486a5a)).
- Add zero-Tokio `unixd-mcp` crate with Streamable HTTP/1.1 + SSE MCP over private `0600` Unix sockets (`McpUdsServer`) and a stateless multi-session `stdio_bridge`. Add `McpRouter` with strict `Host`, `Origin`, and constant-time 256-bit bearer-token checks backed by `unixd-secrets`, Data Protection Keychain on signed macOS builds, and `0600` runtime files on Linux. Wire `unixd-mcp` into `unixd` under the optional `mcp` feature ([`5873641`](https://github.com/victor-software-house/unixd/commit/5873641167f75187fb05a4b66f46ecc077934a71)).
- Replace legacy stdin socket activation with named `launch_activate_socket` (macOS) and `LISTEN_FDS` / `LISTEN_FDNAMES` (Linux) adoption, add macOS `ProcessType` / `EnablePressuredExit` / `EnableTransactions` (`ActivityTransaction`) and an Objective-C `SMAppService` shim, and add dual-slot `upgrade_handoff` with atomic symlink `rename(2)` and stale-binary detection ([`b19d3da`](https://github.com/victor-software-house/unixd/commit/b19d3da25f951d3384aaf6be27fc1f00a113371e)).
- Add typed kernel `PeerIdentity`, policy-driven `PeerPolicy` / `authorize_peer` (with atomic macOS `LOCAL_PEERTOKEN` + Developer ID `SecCode` validation, fast UID-only checks, and `spawn_blocking` offload in `unixd-tokio`), `with_peer_policy` on `RpcServer`/`Mux`/`AsyncRpcServer`, and opt-in `deny_debugger_attach()` with debug-only `UNIXD_ALLOW_DEBUG=1` bypass ([`8408f86`](https://github.com/victor-software-house/unixd/commit/8408f86a15959977899906a307ca0924c7cb3753)).
- Add zero-Tokio persistent OS `keystore` backends to `unixd-secrets` (macOS Data Protection Keychain with local and iCloud `kSecAttrSynchronizable` sync and Developer ID verification; Linux `CREDENTIALS_DIRECTORY` and kernel `keyutils`) and deduplicate `unixd-mcp` onto `unixd-secrets` ([`b3a03f7`](https://github.com/victor-software-house/unixd/commit/b3a03f71d97230255952768c8de64d6f532a6089)).

## unixd 0.0.7

### Breaking

- Rebuild the workspace into modular leaf crates (`unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, `unixd-tokio`) behind the `unixd` facade under one unified workspace release, fixing audit defects and adding `RuntimeDir`, `ProtocolRange`, pluggable `FrameCodec`, buffered 64 KiB streams, async `RpcClient`, `InstallOptions::env`, and epoch-fenced `SecretStore` ([`16ad188`](https://github.com/victor-software-house/unixd/commit/16ad18851cff625d2059a31bbb8ce477bb2f04f6)).
