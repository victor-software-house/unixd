# Tasks

## 1. Template sync and barrier durability in `unixd-os`

- [x] 1.1 Update `.copier-answers.yml` to latest `v0.0.236` via `copier update --defaults` and add `lz4_flex` (`wrappers: [unixd-cache]`) to `deny_bans`.
  Verify: `mise run deny` and template drift check pass on the build host.
  - 2026-12-18: Updated `.copier-answers.yml` to `v0.0.236` with `lz4_flex` restricted to `unixd-cache` in `deny.toml`, resolved pre-existing `v0.0.236` structure and `rstest` pattern findings, and passed `mise run -c verify` on Linux.
- [x] 1.2 Add `sync_file_barrier` (`F_BARRIERFSYNC` on macOS, `sync_data` elsewhere) to [`crates/unixd-os/src/private.rs`][private-rs] and wire it into `unixd-cache` atomic publishes.
  Verify: `cargo test -p unixd-os -p unixd-cache` passes on Linux and macOS CI.
  - 2026-12-18: Implemented `sync_file_barrier` and `open_private_file` in `unixd-os`, wired them into `unixd-cache` atomic writes, and passed `unixd-os` and `unixd-cache` tests in `verify` on Linux.

## 2. Content-addressed blobs, adaptive `lz4` codec, and revalidation in `unixd-cache`

- [x] 2.1 Add `Validator`, `Encoding`, `Compression`, `Blob`, `Validated`, and optional blob/validator fields to [`crates/unixd-cache/src/entry.rs`][entry-rs] while preserving backward decoding of existing JSON entries.
  Verify: `cargo test -p unixd-cache` passes existing JSON cache tests on the build host.
  - 2026-12-18: Added additive `Validator`, `Validated`, and `BlobRef` metadata while preserving `Lookup<T>`, `Cached<T>`, `Prune`, and `Usage` semver layouts; all existing JSON cache tests pass.
- [x] 2.2 Add `crates/unixd-cache/src/blob/codec.rs` (MIME and magic-byte denylist, size floor, optional `lz4` feature with `lz4_flex` and 15% savings gate) and `crates/unixd-cache/src/blob.rs` (`store_bytes`, `store_reader`, `lookup_blob`, `revalidate`).
  Verify: declarative `rstest` suites pass both `--no-default-features` and `--features lz4` on the build host.
  - 2026-12-18: Added `blob.rs`, `blob/codec.rs`, `store/io.rs`, and `store/revalidate.rs`; `rstest` suites pass under both `--no-default-features` (63/63) and `--all-features` (156/156), compressing `sample.json` from 6676 B to 501 B (`2.6 µs` avg read).
- [x] 2.3 Extend [`crates/unixd-cache/src/prune.rs`][prune-rs] so `usage`, `prune`, and `clear` account for unique stored blob bytes, garbage-collect unreferenced blobs after the grace window, and sweep orphan `.tmp` files.
  Verify: `cargo test -p unixd-cache` passes shared-blob eviction, orphan sweep, and LRU cap tests on the build host.
  - 2026-12-18: Added reference-counted LRU eviction, unlocked live-entry scan, 60 s grace-window GC, orphan `.tmp` cleanup, and unified `usage`/`clear`; verified by deterministic `ManualClock` tests.

## 3. Background SWR trigger, facade, size proof, and full gate

- [x] 3.1 Implement `AsyncSingleFlight::trigger` in [`crates/unixd-tokio/src/single_flight.rs`][sf-rs] sharing the flight map with `run` and cleaning up via `DropGuard`.
  Verify: `cargo test -p unixd-tokio` passes coalescing tests between `trigger` + `trigger` and `trigger` + `run`.
  - 2026-12-18: Implemented `AsyncSingleFlight::trigger` sharing `spawn_flight` and `DropGuard` cleanup with `run`; verified trigger-trigger coalescing, `run` joining, re-entrancy, and panic recovery.
- [x] 3.2 Re-export new types from [`crates/unixd-cache/src/lib.rs`][cache-lib] and [`crates/unixd/src/lib.rs`][facade-lib], update [`docs/design/daemon-and-cache.md`][contract], record release `.text` size delta (`size -A`) for default vs `lz4`, and pass `mise run -c verify` + `mise run check:runtime-free` + `mise run check:features`.
  Verify: CI passes `verify`, `deny:advisories`, `semver`, and coverage floors on Linux and macOS.
  - 2026-12-18: Added `cache-lz4` feature and updated `size.rs`, `features.sh`, `size.sh`, and `daemon-and-cache.md`. Linux `verify` (156/156), `llvm-cov` (77.34% lines, 71.88% regions), and `.text` delta (`cache` 317,969 B vs `cache-lz4` 394,193 B) passed. PR opening next for macOS, advisories, and semver CI.

[private-rs]: ../../../crates/unixd-os/src/private.rs
[entry-rs]: ../../../crates/unixd-cache/src/entry.rs
[prune-rs]: ../../../crates/unixd-cache/src/prune.rs
[sf-rs]: ../../../crates/unixd-tokio/src/single_flight.rs
[cache-lib]: ../../../crates/unixd-cache/src/lib.rs
[facade-lib]: ../../../crates/unixd/src/lib.rs
[contract]: ../../../docs/design/daemon-and-cache.md
