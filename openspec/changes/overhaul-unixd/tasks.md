# Tasks: Overhaul `unixd`

## 1. Template, Workspace, and OpenSpec Setup

- [ ] 1.1 Update Copier template to `v0.0.170`, regenerate mise locks, and register `UXD-010` in [`tasks.yaml`][tasks].
  - Verify: `mise run lint:toml && mise run lint:mise-layout && mise run specs && mise run specs:budget`.
- [ ] 1.2 Move workspace crates to `unixd/` and `unixd-cache/`, update root [`Cargo.toml`][cargo], [`.ctl/ver.yaml`][ver], and `check:runtime-free` to cover both `unixd-cache` and default `unixd`.
  - Verify: `mise run check:runtime-free` and `mise run deny` pass in CI.

## 2. Modularize `unixd-cache`

- [ ] 2.1 Split `unixd-cache` into `store.rs`, `entry.rs`, `prune.rs`, `limits.rs`, `key.rs`, `policy.rs`, `private.rs`, and `error.rs` under 500 non-test lines each, replacing `humantime-serde` with a zero-dependency duration parser.
  - Verify: `mise run check:structure` and `unixd-cache` `tests/it/main.rs` pass in CI.

## 3. Rebuild `unixd` Zero-Tokio Core and Opt-In Features

- [ ] 3.1 Implement `sys.rs`, `memory.rs`, `socket.rs`, `lock.rs`, `limits.rs`, `wire.rs`, and `frame.rs` with peer-UID checks, atomic `0600` socket bind, verified `(dev, ino)` flocks, and zero `#[serde(flatten)]`.
  - Verify: unit and integration tests for framing caps, peer-UID rejection, atomic socket permissions, and lock verification pass in CI.
- [ ] 3.2 Implement `signal.rs`, `startup.rs`, `mux.rs`, and `client.rs` (`ListenerSource`, `Mux`, `SessionHandler`, `HubHandle`, `SessionClient`, `Connector` with `AutoStart`, and `ReconnectingLink`).
  - Verify: integration tests cover persistent push, coalescing, slow-client drop, `Hello`/`Refused` protocol upgrade and newer-daemon backoff, self-spawn convergence, idle exit with allocator trim, and `SIGTERM` drain in CI.
- [ ] 3.3 Implement `rpc.rs` (`RpcHandler`, `RpcServer`, `RpcClient`, synchronous `SingleFlight`) and opt-in features `service` (`service.rs`), `secrets` (`secrets.rs`), and `tokio` (`async_rpc.rs`).
  - Verify: `mise run check:features` passes every feature tier alone and combined, and `tests/it/main.rs` passes all RPC, coalescing, cache-equivalence, secret-hardening, service-unit, and async tests in CI.

## 4. Docs, Changesets, and CI Verification

- [ ] 4.1 Update [`docs/design/daemon-and-cache.md`][contract], [`AGENTS.md`][agents], crate READMEs, and add `patch!` changeset fragments for `unixd` and `unixd-cache`.
  - Verify: `mise run verify` (all shards + `deny:advisories`) passes cleanly in GitHub Actions CI.

[tasks]: ../../../tasks.yaml
[cargo]: ../../../Cargo.toml
[ver]: ../../../.ctl/ver.yaml
[contract]: ../../../docs/design/daemon-and-cache.md
[agents]: ../../../AGENTS.md
