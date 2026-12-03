# Tasks: Rebuild `unixd` as a Modular 7-Crate Workspace

Compile, format, lint, and test tasks run in CI (`mise run verify`) rather than locally.

## 1. Foundation Crates and Unified Workspace (PR 1)

- [ ] 1.1 Unify root [`Cargo.toml`][cargo] at workspace version `0.0.6`, centralize `[workspace.dependencies]` with `default-features = false`, enable `print_stdout`, `print_stderr`, and full rustdoc lints, configure unified [`.ctl/ver.yaml`][ver] and root `CHANGELOG.md`, and configure `cargo-deny` `wrappers`.
  - Verify: `mise run deny`, `mise run check:versions`, and `mise run lint:toml` pass.
- [ ] 1.2 Implement `crates/unixd-os` (`RuntimeDir`, `SocketKey`, `peer_uid`, atomic `0600` bind + host backlog, `verify_activated_socket`, `O_NOFOLLOW` private fs, verified `(dev, ino)` locks + non-leaking `wait_for_release`, hardened `ChildSpawn`, `kern.maxfilesperproc`, `harden_process`, `reclaim`, `Clock`, `Shutdown` RAII waker, `Duration` parser) with `tests/it/main.rs`.
  - Verify: `verify:lint`, `verify:test`, `verify:doc`, and `check:runtime-free` pass in CI.
- [ ] 1.3 Implement `crates/unixd-protocol` (`Protocol`, `ProtocolRange`, `Hello`/`HelloReply`/`Refusal`, RPC envelopes, `FrameCodec` with `NdjsonCodec` and `LengthPrefixedCodec`, 64 KiB `FrameStream`, `FrameBuffer`, `Limits`/`Lifecycle`) with `tests/it/main.rs`.
  - Verify: `verify:lint`, `verify:test`, `verify:doc`, and `check:runtime-free` pass in CI.
- [ ] 1.4 Migrate `crates/unixd-cache` onto `unixd-os` (removing duplicated OS/lock/duration code, single-pass `RawValue` lookup, direct `Clock` generic parameter).
  - Verify: all `unixd-cache` integration tests and `check:runtime-free` pass in CI.

## 2. Optional Leaf Crates (PR 2)

- [ ] 2.1 Implement `crates/unixd-service` (`launchd` and `systemd --user` with `InstallOptions::env` and `working_dir`, private dir checks, chained `plist::Error`, structured `InstallError::Command`, `adopt_activated_listener`) with `tests/it/main.rs`.
  - Verify: `verify:lint`, `verify:test`, `verify:doc`, and `check:runtime-free` pass in CI.
- [ ] 2.2 Implement `crates/unixd-secrets` (`SecretStore` with `Epoch` fencing, `put_if_current`, `remove_many`, injected `Clock`, condvar sweeper, `harden_process`, `#[doc(no_inline)]` re-exports) with `tests/it/main.rs`.
  - Verify: `verify:lint`, `verify:test`, `verify:doc`, and `check:runtime-free` pass in CI.
- [ ] 2.3 Implement `crates/unixd-tokio` (`AsyncRpcServer` taking `H` + `Shutdown` + `Semaphore` concurrency cap + `ProtocolRange`, native `AsyncRpcClient` with `AutoStart`, lock-safe `AsyncSingleFlight` with `DropGuard`, `AsyncFrameStream`) with `tests/it/main.rs`.
  - Verify: `verify:lint`, `verify:test`, `verify:doc`, and `cargo-deny` `wrappers` pass in CI.

## 3. Facade, Fixed Sync Engines, Size Gate, and Docs (PR 3)

- [ ] 3.1 Rebuild `crates/unixd` with tree-shaking features (`client`, `mux`, `rpc`, `service`, `secrets`, `cache`, `tokio`, `tracing`), fixing `Mux` livelock and reusable poll buffers, lock-safe `HubHandle`, buffered `SessionClient`, owned `ReconnectingLink`, `DropGuard` `SingleFlight`, and `RpcServer` backpressure, with full regression tests in `tests/it/main.rs`.
  - Verify: `check:features`, `check:runtime-free`, `verify:lint`, `verify:test`, `verify:doc`, and `Publish checks` pass in CI.
- [ ] 3.2 Add `document-features`, crate-root `## Quick start` doctests, `ReadmeDoctests`, `examples/size.rs`, `mise-tasks/check/size.sh`, updated [`docs/design/daemon-and-cache.md`][contract], [`README.md`][readme], crate READMEs, [`AGENTS.md`][agents], and `.changeset/modular-unixd.md` (`unixd: patch!`).
  - Verify: `mise run check:docs`, `mise run check:size`, `mise run verify`, and Kody review (`0` open findings) pass in CI.

[cargo]: ../../../Cargo.toml
[ver]: ../../../.ctl/ver.yaml
[contract]: ../../../docs/design/daemon-and-cache.md
[readme]: ../../../README.md
[agents]: ../../../AGENTS.md
