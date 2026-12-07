# unixd

Eight cohesive Rust library crates for per-user background daemons, single-daemon Streamable HTTP MCP routing, and bounded on-disk caching, with no async runtime required by default.
Library only; this repository ships no binary command.

Read [`docs/design/daemon-and-cache.md`](docs/design/daemon-and-cache.md) before writing code.
It defines the workspace contract.

This repo's queue is [`tasks.yaml`](tasks.yaml) (`UXD-###`), run with [qctl](https://github.com/victor-software-house/qctl) through `mise run q`.

## Layout

```text
Cargo.toml               # virtual workspace root, centralized deps and strict lints
crates/unixd-os/         # safe OS primitives: RuntimeDir, SocketKey, Poller, PeerPolicy, named activation, ActivityTransaction, locks, SpawnSpec, hardening, Clock, Shutdown, Duration
crates/unixd-protocol/   # ProtocolRange, envelopes, pluggable FrameCodec, 64 KiB FrameStream, FrameBuffer, Limits
crates/unixd-cache/      # bounded on-disk stale-if-error cache over unixd-os (no async runtime)
crates/unixd-service/    # launchd and systemd --user named activation, SMAppService bundled agents, and dual-slot upgrade_handoff
crates/unixd-secrets/    # epoch-fenced zeroized SecretStore with Clock injection and core-dump hardening
crates/unixd-mcp/        # zero-Tokio Streamable HTTP MCP over UDS, shared loopback router, Data Protection Keychain tokens, and stdio bridge
crates/unixd-tokio/      # sole Tokio crate: Semaphore-bounded AsyncRpcServer, AsyncRpcClient, AsyncSingleFlight
crates/unixd/            # bare facade + sync Mux, HubHandle, RpcServer, RpcClient, Connector, ReconnectingLink, SingleFlight
docs/design/
```

## Rules

1. **Zero async runtime outside `unixd-tokio`.**
   `unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, `unixd-mcp`, and default `unixd` must never depend on Tokio, and no crate in the workspace may depend on `signal-hook`.
   `cargo-deny` `wrappers` and `mise run check:runtime-free` enforce these boundaries.
2. **`unsafe` is denied** at the workspace level; isolated OS FFI wrappers carry item-level `#[expect(unsafe_code, reason = "...")]` and `// SAFETY:` comments inside `unixd-os`, `unixd-service`, and `unixd-mcp`.
   Every lint group is denied, including `print_stdout` and `print_stderr`.
   Do not relax a lint to merge a change.
3. **Unified startup, no mixed modes.**
   `ListenerSource::ActivatedNamed` adopts and verifies named `0600` sockets in a `0700` user-owned directory from [launchd][launchd] (`launch_activate_socket`) or [`systemd --user`][systemd] (`LISTEN_FDNAMES`) without reading stdin.
   `ListenerSource::Managed` binds an atomic `0600` socket with host listen backlog under a verified `(dev, ino)` `daemon.lock`.
   Never combine both on one listener.
4. **No credential, path, or peer identity in a log line, an error, or a cache key.**
   Cache identity is about what was fetched, never who asked or how it will be rendered.
5. **Always open PRs.**
   Never push to `main`.
   Branch `type/short-desc`.
   Never `--no-verify`.
6. **Verification is named per change.**
   A behaviour claim carries the check that proves it.

## Development

The repository setup comes from the shared Copier template (`project: rust-crate`, `layout: workspace`): `.copier-answers.yml` records its tag and answers.
Take a new tag with `copier update --defaults` and check `git diff --check` before committing.

`mise.toml` pins stable 1.100.0 for build, lint, and test, and `nightly-2026-11-18` for `rustfmt.toml`'s unstable options and `doc` (building rustdoc as docs.rs does); `rust-toolchain.toml` and `rust-version` match the stable pin.
`mise-tasks/check/features.sh` verifies every crate and feature tier alone and combined; `mise-tasks/check.toml` runs `check:runtime-free`; `mise-tasks/check/size.sh` measures `.text` per `unixd` tier on `linux-x64`.
Pull request CI verifies Linux (`verify:lint`, `verify:test`, `verify:doc`, `Coverage`) on `ubuntu-26.04` and runs `verify:macos` on `macos-26`.

```sh
mise run format
mise run lint
mise run test
mise run verify
```

Lints are denied, not warned.
`mise run verify` is the gate.

## Release

`.config/ver.yaml` configures `verctl` (`prerelease: rc`).
`.github/workflows/release.yml` calls verctl's reusable release workflow on every push to `main`: it publishes each version commit not yet released in topological crate order, then opens or updates the Version PR on `verctl/release/main`.

## Changes

Plan a behaviour or contract change as an OpenSpec change in `openspec/changes/<name>/` before writing code.
`openspec/config.yaml` stores this repository's context and rules, and `openspec validate <name>` checks the change.

[launchd]: https://keith.github.io/xcode-man-pages/launchd.plist.5.html
[systemd]: https://www.freedesktop.org/software/systemd/man/latest/systemd.socket.html
