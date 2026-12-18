# Proposal

## Motivation

`unixd-cache` currently stores only JSON-serialized values inside `entries/<digest>.json`, flushes each write with full `sync_all` (`F_FULLFSYNC` on macOS, ~4.8 ms per file), and supports freshness horizons without validator metadata or zero-copy revalidation.
Downstream daemon and CLI consumers face four general limitations:

1. Caching binary artifacts (images, archives, executables, or raw responses) inside JSON entries bloats disk usage by 33% to 200% and forces full `serde_json` serialization. Consumers instead duplicate atomic staging, `CACHEDIR.TAG`, size budgets, and LRU pruning in ad-hoc blob stores.
2. Storing raw JSON, text, and uncompressed binaries without adaptive compression wastes disk space, while blindly compressing PNG, JPEG, or ZIP payloads wastes CPU and breaks zero-copy file reads.
3. Revalidating a stale entry after an HTTP `304 Not Modified` response currently rewrites the entire payload file just to extend `fresh_until_ms` and `stale_until_ms`. Production caches such as [`uv`][uv-cache] and [`nginx`][nginx-cache] update only lightweight metadata on `304`.
4. [`AsyncSingleFlight`][unixd-tokio-sf] coalesces foreground callers via `run`, but async gateways implementing Stale-While-Revalidate (SWR) also need a deduplicated background trigger sharing the same flight map.

Addressing all four gaps inside [`unixd-os`][unixd-os], [`unixd-cache`][unixd-cache], and [`unixd-tokio`][unixd-tokio] gives every consumer one fast, bounded, content-aware storage and coalescing layer while keeping `unixd-cache` runtime-free.

This change belongs to [UXD-016][tasks].

## Changes

1. Add `sync_file_barrier` (`F_BARRIERFSYNC` on macOS, `sync_data` elsewhere) to [`unixd-os`][unixd-os] and use it for atomic cache publishes (~14x faster on Apple SSDs).
2. Add optional HTTP validator metadata (`Validator { etag, last_modified, content_type }`) and zero-payload-rewrite `KeyLock::revalidate(policy, validator)` to [`unixd-cache`][unixd-cache].
3. Add content-addressed binary blob storage (`blobs/<sha256>.*`) to [`unixd-cache`][unixd-cache] via `KeyLock::store_bytes`, `KeyLock::store_reader`, and `Cache::lookup_blob`, with optional feature-gated adaptive LZ4 compression (`lz4` feature via pure-Rust `lz4_flex`) that skips tiny and already-compressed formats for zero-copy reads.
4. Extend `Cache::usage`, `Cache::prune`, and `Cache::clear` to account for stored blob bytes under `Limits` and garbage-collect unreferenced blobs safely.
5. Add `AsyncSingleFlight::trigger` to [`unixd-tokio`][unixd-tokio], re-export new types through [`unixd`][unixd-facade], and update [`docs/design/daemon-and-cache.md`][contract].

## Capabilities

### Modified Capabilities

- `cache`: adds content-addressed blobs, optional adaptive `lz4` compression, validator metadata, zero-rewrite `revalidate`, barrier fsync, and unified blob garbage collection in `unixd-cache`.
- `coalescing`: adds deduplicated non-blocking background triggering on `AsyncSingleFlight` in `unixd-tokio`.

## Impact

1. Code: `crates/unixd-os`, `crates/unixd-cache`, `crates/unixd-tokio`, `crates/unixd`, `docs/design/daemon-and-cache.md`.
2. Dependencies: zero new default dependencies; optional `lz4` feature on `unixd-cache` adds pure-Rust MIT `lz4_flex` restricted to `unixd-cache` via `cargo-deny` `wrappers`. `unixd-cache` remains free of Tokio (`mise run check:runtime-free`).
3. Template & size: updates `.copier-answers.yml` via `copier update --defaults` to latest `v0.0.236` with `lz4_flex` `wrappers`, and records release `.text` size before and after for default and `lz4` tiers.

[uv-cache]: https://docs.astral.sh/uv/concepts/cache/
[nginx-cache]: https://nginx.org/en/docs/http/ngx_http_proxy_module.html#proxy_cache_revalidate
[unixd-os]: ../../../../crates/unixd-os/src/private.rs
[unixd-cache]: ../../../../crates/unixd-cache/src/lib.rs
[unixd-tokio]: ../../../../crates/unixd-tokio/src/lib.rs
[unixd-tokio-sf]: ../../../../crates/unixd-tokio/src/single_flight.rs
[unixd-facade]: ../../../../crates/unixd/src/lib.rs
[tasks]: ../../../../tasks.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
