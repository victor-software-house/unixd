# unixd

Two library crates for per-user Unix-socket daemons and a bounded on-disk cache.
Library only; this repository ships no command.

Read [`docs/design/daemon-and-cache.md`](docs/design/daemon-and-cache.md) before writing code.
It is the contract, not a sketch.

This repo's queue is [`tasks.yaml`](tasks.yaml) (`UXD-###`), run with [qctl](https://github.com/victor-software-house/qctl) through `mise run q`.

## Layout

```text
Cargo.toml          # workspace root, no root package
crates/unixd/       # zero-Tokio poll daemon runtime (opt-in service, secrets, tokio features)
crates/unixd-cache/ # bounded on-disk cache policy, no async runtime
docs/design/
```

## Rules

1. **No async runtime in default `unixd` or `unixd-cache`.**
   Both default `unixd` and `unixd-cache` must stay free of Tokio (`mise run check:runtime-free` enforces this).
   Async RPC lives behind the opt-in `tokio` feature on `unixd`.
2. **`unsafe` is denied** at the workspace level, and every lint group is denied.
   Narrow platform FFI wrappers (`getpeereid`, allocator trim) carry item-level `#[expect(unsafe_code, reason = "...")]` and `// SAFETY:` comments.
3. **Both startup models stay clean and separated.**
   `ListenerSource::Activated` adopts a `launchd` or `systemd --user` socket from stdin and never unlinks it; `ListenerSource::Managed` binds an atomic `0600` socket under a verified `(dev, ino)` `flock` lock and cleans up stale sockets only after `ConnectionRefused`.
4. **No credential, path, or peer identity in a log line, an error, or a cache key.**
   Every accepted connection verifies same-UID peer credentials before reading a single byte.
5. **Always open PRs.**
   Never push to `main`.
   Branch `type/short-desc`.
   Never `--no-verify`.
6. **Verification is named per change.**
   A behaviour claim carries the check that proves it.

## Development

The repository setup comes from the shared Copier template (`project: rust-crate`, `layout: workspace`): `.copier-answers.yml` records its tag and answers.
Take a new tag with `copier update --defaults` and check `git diff --check` before committing.

`mise.toml` pins stable `1.100.0` for build, lint, and test, and `nightly-2026-11-01` for `rustfmt.toml` and `doc`.
`mise-tasks/check/features.sh` checks every feature tier (`default`, `service`, `secrets`, `tokio`, and `--all-features`), and `mise-tasks/check.toml` enforces `check:runtime-free`.
`mise run verify` is the offline gate.

## Release

`.github/workflows/release.yml` calls verctl's reusable release workflow on every push to `main`: it publishes each version commit not yet released, then opens or updates the Version PR on `verctl/release/main`.
Only the operator merges the Version PR, so no release happens on its own.

## Changes

Plan a behaviour or contract change as an OpenSpec change in `openspec/changes/<name>/` before writing code.
`openspec/config.yaml` holds this repository's context and rules, and `mise run specs` checks the change.
