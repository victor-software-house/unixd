# Tasks: Rebuild `unixd` as a Modular 7-Crate Workspace

Compile, format, lint, and test tasks run in CI (`mise run verify`) rather than locally.

## 1. Foundation Crates and Unified Workspace ([PR #84][pr84])

- [x] 1.1 Unify root [`Cargo.toml`][cargo] at workspace version `0.0.6`, centralize `[workspace.dependencies]` with `default-features = false`, enable `print_stdout`, `print_stderr`, and full rustdoc lints, configure unified [`.config/ver.yaml`][ver], and configure `cargo-deny` `wrappers`.
  - Verified: [PR #84][pr84], [PR #88][pr88], and unified `.config/ver.yaml` (`ver check` + `ver check versions` green).
- [x] 1.2 Implement `crates/unixd-os` (`RuntimeDir`, `SocketKey`, `peer_uid`, atomic `0600` bind + host backlog, `verify_activated_socket`, `O_NOFOLLOW` private fs, verified `(dev, ino)` locks + non-leaking `wait_for_release`, hardened `SpawnSpec`, `kern.maxfilesperproc`, `harden_process`, `reclaim`, `Clock`, `Shutdown` RAII waker, `Duration` parser) with `tests/it/main.rs`.
  - Verified: [CI run `47037849837`][ci88] (`verify:lint`, `verify:test`, `verify:doc`, `check:runtime-free` green).
- [x] 1.3 Implement `crates/unixd-protocol` (`Protocol`, `ProtocolRange`, `Hello`/`HelloReply`/`Refusal`, RPC envelopes, `FrameCodec` with `NdjsonCodec` and `LengthPrefixedCodec`, 64 KiB `FrameStream`, `FrameBuffer`, `Limits`/`Lifecycle`) with `tests/it/main.rs`.
  - Verified: [CI run `47037849837`][ci88] (`verify:lint`, `verify:test`, `verify:doc`, `check:runtime-free` green).
- [x] 1.4 Migrate `crates/unixd-cache` onto `unixd-os` (removing duplicated OS/lock/duration code, single-pass `RawValue` lookup, direct `Clock` generic parameter).
  - Verified: [CI run `47037849837`][ci88] (all `unixd-cache` integration tests and `check:runtime-free` green).

## 2. Optional Leaf Crates ([PR #85][pr85])

- [x] 2.1 Implement `crates/unixd-service` (`launchd` and `systemd --user` with `InstallOptions::env` and `working_dir`, private dir checks, chained `plist::Error`, structured `InstallError::Command`, `adopt_activated_listener`) with `tests/it/main.rs`.
  - Verified: [PR #85][pr85], [PR #88][pr88], and [CI run `47037849837`][ci88].
- [x] 2.2 Implement `crates/unixd-secrets` (`SecretStore` with `Epoch` fencing, `put_if_current`, `remove_many`, injected `Clock`, condvar sweeper, `harden_process`, `#[doc(no_inline)]` re-exports) with `tests/it/main.rs`.
  - Verified: [PR #85][pr85], [PR #88][pr88], and [CI run `47037849837`][ci88].
- [x] 2.3 Implement `crates/unixd-tokio` (`AsyncRpcServer` taking `H` + `Shutdown` + `Semaphore` concurrency cap + `ProtocolRange`, native `AsyncRpcClient` with `AutoStart`, lock-safe `AsyncSingleFlight` with `DropGuard`, `AsyncFrameStream`) with `tests/it/main.rs`.
  - Verified: [PR #85][pr85], [PR #88][pr88], and [CI run `47037849837`][ci88].

## 3. Facade, Fixed Sync Engines, Size Gate, and Docs ([PR #88][pr88])

- [x] 3.1 Rebuild `crates/unixd` with tree-shaking features (`client`, `mux`, `rpc`, `service`, `secrets`, `cache`, `tokio`, `tracing`) and full regression tests in `tests/it/main.rs`. Fix `Mux` livelock and reusable poll buffers, lock-safe `HubHandle`, buffered `SessionClient`, owned `ReconnectingLink`, `DropGuard` `SingleFlight`, and `RpcServer` backpressure.
  - Verified: [CI run `47037849837`][ci88] (`check:features`, `check:runtime-free`, `verify:lint`, `verify:test`, `verify:doc`, `Package check` green).
- [x] 3.2 Add `document-features`, crate-root `## Quick start` doctests, `examples/size.rs`, `mise-tasks/check/size.sh`, updated [`docs/design/daemon-and-cache.md`][contract], [`README.md`][readme], crate READMEs, [`AGENTS.md`][agents], and unified `.changeset/unified-modular-unixd.md` (`unixd: patch!`).
  - Verified: [PR #88][pr88], [CI run `47037849837`][ci88], and unified workspace release PR.

[cargo]: ../../../../Cargo.toml
[ver]: ../../../../.config/ver.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
[readme]: ../../../../README.md
[agents]: ../../../../AGENTS.md
[pr84]: https://github.com/victor-software-house/unixd/pull/84
[pr85]: https://github.com/victor-software-house/unixd/pull/85
[pr88]: https://github.com/victor-software-house/unixd/pull/88
[ci88]: https://github.com/victor-software-house/unixd/actions/runs/47037849837
