# Tasks

## 1. Template sync and barrier durability in `unixd-os`

- [ ] 1.1 Update `.copier-answers.yml` to latest `v0.0.236` via `copier update --defaults` and add `lz4_flex` (`wrappers: [unixd-cache]`) to `deny_bans`.
  Verify: `mise run deny` and template drift check pass on the build host.
- [ ] 1.2 Add `sync_file_barrier` (`F_BARRIERFSYNC` on macOS, `sync_data` elsewhere) to [`crates/unixd-os/src/private.rs`][private-rs] and wire it into `unixd-cache` atomic publishes.
  Verify: `cargo test -p unixd-os -p unixd-cache` passes on Linux and macOS CI.

## 2. Content-addressed blobs, adaptive `lz4` codec, and revalidation in `unixd-cache`

- [ ] 2.1 Add `Validator`, `Encoding`, `Compression`, `CachedBlob`, and optional blob/validator fields to [`crates/unixd-cache/src/entry.rs`][entry-rs] while preserving backward decoding of existing JSON entries.
  Verify: `cargo test -p unixd-cache` passes existing JSON cache tests on the build host.
- [ ] 2.2 Add `crates/unixd-cache/src/codec.rs` (MIME + magic-byte denylist, size floor, optional `lz4` feature with `lz4_flex` and 15% savings gate) and `crates/unixd-cache/src/blob.rs` (`store_bytes`, `store_reader`, `lookup_blob`, `revalidate`).
  Verify: declarative `rstest` suites pass both `--no-default-features` and `--features lz4` on the build host.
- [ ] 2.3 Extend [`crates/unixd-cache/src/prune.rs`][prune-rs] so `usage`, `prune`, and `clear` account for unique stored blob bytes, garbage-collect unreferenced blobs after the grace window, and sweep orphan `.tmp` files.
  Verify: `cargo test -p unixd-cache` passes shared-blob eviction, orphan sweep, and LRU cap tests on the build host.

## 3. Background SWR trigger, facade, size proof, and full gate

- [ ] 3.1 Implement `AsyncSingleFlight::trigger` in [`crates/unixd-tokio/src/single_flight.rs`][sf-rs] sharing the flight map with `run` and cleaning up via `DropGuard`.
  Verify: `cargo test -p unixd-tokio` passes coalescing tests between `trigger` + `trigger` and `trigger` + `run`.
- [ ] 3.2 Re-export new types from [`crates/unixd-cache/src/lib.rs`][cache-lib] and [`crates/unixd/src/lib.rs`][facade-lib], update [`docs/design/daemon-and-cache.md`][contract], record release `.text` size delta (`size -A`) for default vs `lz4`, and pass `mise run -c verify` + `mise run check:runtime-free` + `mise run check:features`.
  Verify: CI passes `verify`, `deny:advisories`, `semver`, and coverage floors on Linux and macOS.

[private-rs]: ../../../../crates/unixd-os/src/private.rs
[entry-rs]: ../../../../crates/unixd-cache/src/entry.rs
[prune-rs]: ../../../../crates/unixd-cache/src/prune.rs
[sf-rs]: ../../../../crates/unixd-tokio/src/single_flight.rs
[cache-lib]: ../../../../crates/unixd-cache/src/lib.rs
[facade-lib]: ../../../../crates/unixd/src/lib.rs
[contract]: ../../../../docs/design/daemon-and-cache.md
