# Tasks: Overhaul `unixd`

## 1. Template, Workspace, and OpenSpec Setup

- [x] 1.1 Update Copier template to `v0.0.171`, regenerate mise locks, and register `UXD-010` in [`tasks.yaml`][tasks].
  - 2026-12-03 UTC: landed in [PR #80][pr-80] ([`080b60c`][merge-80]); verified by [CI run `47005065006`][ci-run] (`Static checks`, `Template`).
- [x] 1.2 Update root [`Cargo.toml`][cargo], [`.config/ver.yaml`][ver], and `check:runtime-free` to cover both `unixd-cache` and default `unixd`.
  - 2026-12-03 UTC: `check:runtime-free`, `deny`, and all strict workspace lints passed in [CI run `47005065006`][ci-run].

## 2. Modularize `unixd-cache`

- [x] 2.1 Split `unixd-cache` into `store.rs`, `entry.rs`, `prune.rs`, `limits.rs`, `key.rs`, `policy.rs`, `private.rs`, and `error.rs` under 500 non-test lines each, replacing `humantime-serde` with a zero-dependency duration parser.
  - 2026-12-03 UTC: `check:structure` and all `unixd-cache` tests passed in [CI run `47005065006`][ci-run].

## 3. Rebuild `unixd` Zero-Tokio Core and Opt-In Features

- [x] 3.1 Implement `sys.rs`, `memory.rs`, `socket.rs`, `lock.rs`, `limits.rs`, `wire.rs`, and `frame.rs` with peer-UID checks, atomic `0600` socket bind, verified `(dev, ino)` flocks, and zero `#[serde(flatten)]`.
  - 2026-12-03 UTC: verified by `verify:lint` and `verify:test` (58 tests across 4 binaries) in [CI run `47005065006`][ci-run].
- [x] 3.2 Implement `signal.rs`, `startup.rs`, `mux.rs`, and `client.rs` (`ListenerSource`, `Mux`, `SessionHandler`, `HubHandle`, `SessionClient`, `Connector` with `AutoStart`, and `ReconnectingLink`).
  - 2026-12-03 UTC: `mux`, `startup`, and `ReconnectingLink` integration suites passed in [CI run `47005065006`][ci-run].
- [x] 3.3 Implement `rpc.rs` (`RpcHandler`, `RpcServer`, `RpcClient`, synchronous `SingleFlight`) and opt-in features `service` (`service.rs`), `secrets` (`secrets.rs`), and `tokio` (`async_rpc.rs`).
  - 2026-12-03 UTC: `check:features` (all 6 tiers), `verify:test`, `verify:doc`, and `Publish checks` passed in [CI run `47005065006`][ci-run].

## 4. Docs, Changesets, and CI Verification

- [x] 4.1 Update [`docs/design/daemon-and-cache.md`][contract], [`AGENTS.md`][agents], crate READMEs, and add `patch!` changeset fragments for `unixd` and `unixd-cache`.
  - 2026-12-03 UTC: [PR #80][pr-80] passed [CI run `47005065006`][ci-run], [merge-queue run `47005383229`][mq-run], and Kody review (`0` open findings), and merged at [`080b60c`][merge-80].

[tasks]: ../../../../tasks.yaml
[cargo]: ../../../../Cargo.toml
[ver]: ../../../../.config/ver.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
[agents]: ../../../../AGENTS.md
[pr-80]: https://github.com/victor-software-house/unixd/pull/80
[merge-80]: https://github.com/victor-software-house/unixd/commit/080b60c2899164e147d44e221ac2bf3c15290bee
[ci-run]: https://github.com/victor-software-house/unixd/actions/runs/47005065006
[mq-run]: https://github.com/victor-software-house/unixd/actions/runs/47005383229
