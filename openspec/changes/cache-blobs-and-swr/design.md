# Design

## 1. Content-Addressed Blobs with Metadata Sidecar

### Decision

Store binary payloads as immutable content-addressed files under `<root>/blobs/` (mode `0600`) referenced by a small JSON entry file at `<root>/entries/<key_digest>.json` carrying `{ blob_sha256, encoding, uncompressed_bytes, stored_bytes, validator }` alongside the standard freshness timestamps.

- Identity blobs live at `blobs/<sha256>.bin`, enabling direct zero-copy `File` reads via `CachedBlob::raw_path()`.
- LZ4-compressed blobs (when the `lz4` feature is enabled) live at `blobs/<sha256>.lz4` and decode through a streaming `CachedBlob::open()` reader or exact-capacity `CachedBlob::read_bytes()` helper.

### Alternatives Considered

1. **Single binary file with appended policy trailer (as in [`uv`][uv-cache]).** Rejected because in-place trailer updates risk torn reads for unlocked readers and prevent content deduplication across keys.
2. **Base64-encoding bytes inside JSON entries.** Rejected because base64 adds 33% storage overhead, forces full heap parsing, and prevents zero-copy streaming.
3. **Separate consumer-maintained blob store beside `unixd-cache`.** Rejected because each consumer would duplicate `0700`/`0600` checks, `CACHEDIR.TAG`, atomic staging, `.tmp` sweeps, and split LRU budgets.

### Crash Consistency and Barrier Durability

1. Add `sync_file_barrier(&File)` to [`unixd-os`][unixd-os] using `F_BARRIERFSYNC` on macOS (falling back to `sync_data`) and `sync_data` (`fdatasync`) on Linux. On Apple SSDs, barrier sync preserves atomic rename ordering while cutting 4 KiB write latency from ~4.8 ms (`F_FULLFSYNC`) to ~0.34 ms.
2. `KeyLock::store_reader` streams input into `<root>/blobs/.<key>.<pid>.tmp` guarded by `core::mem::DropGuard`, hashes uncompressed SHA-256 in `O(1)` memory, enforces `Limits::max_entry_bytes` before finishing, checks optional `expected_sha256`, calls `sync_file_barrier`, and renames atomically into `blobs/<sha256>.<ext>`.
3. Only after the blob file is durable does `KeyLock` atomically publish `<root>/entries/<key_digest>.json`. Unlocked readers never observe partial bytes.

## 2. Content-Type-Aware Adaptive Compression (`lz4` Feature)

### Decision

Gate compression behind an optional `lz4` Cargo feature on [`unixd-cache`][unixd-cache] using pure-Rust, zero-unsafe `lz4_flex` (MIT, ~4.5 GiB/s decode, ~1.2 GiB/s encode, ~4x JSON ratio, ~15–20 KiB binary size, zero C toolchain).

Expose `Compression::{Auto, None, Force}` (with `Auto` as the measured default when `lz4` is enabled, `None` to disable, and `Force` to override):

1. **Size floor (`< 1024 B`)**: always `Encoding::Identity` — tiny entries already fit inside one filesystem block.
2. **MIME and magic-byte denylist**: skip compression (`Encoding::Identity`) immediately for already-compressed formats: PNG, JPEG, WebP, GIF, AVIF/HEIF, JXL, ZIP, gzip, zstd, xz, bzip2, 7z, RAR, LZ4, `video/*`, `audio/*`, WOFF, and WOFF2. This preserves zero-copy `raw_path()` reads with zero wasted CPU.
3. **Adaptive savings gate (`stored_bytes <= uncompressed_bytes * 85 / 100`)**: for compressible text, JSON, TSV, or unknown binaries (such as uncompressed executables), compress with LZ4; if compression saves less than 15%, automatically store `Encoding::Identity` so reads never pay decode overhead for incompressible data.
4. **Self-describing entries**: each entry records its own `encoding`, so changing `Compression` affects only future writes.

### Alternatives Considered

1. **C `zstd` (`zstd-sys`).** Rejected because it requires `cc` (banned outside Objective-C shim crates in `unixd`), adds ~400–600 KiB to binaries, and slows small-entry decompression relative to `lz4_flex` (~1.2 GiB/s versus ~4.5 GiB/s).
2. **Pure-Rust `ruzstd` or `zstd-rs`.** Rejected for `unixd-cache` because `ruzstd` encoder lags C zstd in speed/ratio and `zstd-rs` lacks streaming `Read`/`Write` adapters needed by `store_reader` and `CachedBlob::open`.
3. **Unconditional compression on every blob.** Rejected because re-compressing PNG, JPEG, or ZIP wastes CPU and defeats zero-copy file streaming.

## 3. Validator Metadata, Zero-Rewrite Revalidation, and Unified GC

### Decision

1. Add optional `Validator { etag, last_modified, content_type }` (`#[serde(default, skip_serializing_if = "Option::is_none")]`) to entries and expose `KeyLock::revalidate(policy, validator)`.
2. For blob entries, `revalidate` confirms the referenced blob still exists, then atomically rewrites only the tiny metadata JSON in `entries/<key_digest>.json` without touching the blob inode. For JSON entries, `revalidate` preserves `&serde_json::value::RawValue` without deserializing `T`. Missing entries or missing blobs return `Error::NotFound`.
3. `Cache::usage` and `Cache::prune` count unique `stored_bytes` of referenced blobs plus metadata entry bytes under `Limits`. After evicting expired, unused, and LRU entries, `prune` deletes unreferenced files under `blobs/` older than a 60-second staging grace window plus orphaned `.tmp` files.

## 4. Deduplicated Background SWR in `unixd-tokio`

### Decision

Add `AsyncSingleFlight::trigger(key, work) -> bool` in [`unixd-tokio`][unixd-tokio-sf] sharing the exact flight map used by `run`: if `key` already has an active foreground or background flight, return `false`; otherwise register the key, spawn `work` with `DropGuard` cleanup, and return `true`. Callers enforce concurrency caps (`Semaphore`) and shutdown draining (`TaskTracker`) inside `work`.

[uv-cache]: https://docs.astral.sh/uv/concepts/cache/
[unixd-os]: ../../../../crates/unixd-os/src/private.rs
[unixd-cache]: ../../../../crates/unixd-cache/src/lib.rs
[unixd-tokio-sf]: ../../../../crates/unixd-tokio/src/single_flight.rs
