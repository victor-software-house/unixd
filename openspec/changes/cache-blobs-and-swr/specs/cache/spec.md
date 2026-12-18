# cache Delta Specification

## ADDED Requirements

### Requirement: Content-addressed binary blobs share the bounded cache

`unixd-cache` SHALL store binary payloads as immutable files under `<root>/blobs/` (mode `0600`) referenced by metadata entries in `<root>/entries/<key_digest>.json` through `KeyLock::store_bytes`, `KeyLock::store_reader`, and `Cache::lookup_blob`, publishing files with barrier durability (`sync_file_barrier`).

#### Scenario: Streamed blob verifies digest and deduplicates

- **WHEN** two distinct keys store identical byte streams through `KeyLock::store_reader` with an expected SHA-256 digest
- **THEN** one immutable file exists under `<root>/blobs/`, both keys resolve as `Lookup::Fresh` via `Cache::lookup_blob`, and a mismatched expected digest returns an error without creating a blob or entry

#### Scenario: Oversized blob stream aborts without persisting

- **WHEN** `Limits::max_entry_bytes` is 1024 and `KeyLock::store_reader` receives 2048 bytes
- **THEN** the store returns `Stored::TooLarge`, no blob file is committed, and no temporary file remains in `<root>/blobs/`

### Requirement: Content-type-aware adaptive compression behind `lz4` feature

When compiled with the optional `lz4` feature and `Compression::Auto`, `unixd-cache` SHALL store tiny (`< 1024 B`) and already-compressed formats as `Encoding::Identity` for zero-copy `raw_path()` reads, SHALL compress compressible payloads with `Encoding::Lz4` when compression saves at least 15%, and SHALL honor explicit `Compression::None` and `Compression::Force` overrides.

#### Scenario: JSON compresses while PNG stays identity for zero-copy reads

- **WHEN** a caller stores a 16 KiB JSON payload and a 16 KiB PNG payload with `Compression::Auto`
- **THEN** the JSON blob stores with `Encoding::Lz4` at reduced `stored_bytes` and round-trips identically through `CachedBlob::open()`, while the PNG blob stores with `Encoding::Identity` and returns `Some(&Path)` from `CachedBlob::raw_path()`

#### Scenario: Incompressible binary falls back to identity

- **WHEN** a caller stores 16 KiB of high-entropy random bytes with `Compression::Auto`
- **THEN** the savings gate stores the blob with `Encoding::Identity` so reads incur zero decompression overhead

### Requirement: Validator metadata and zero-rewrite revalidation

`unixd-cache` SHALL store optional HTTP validator metadata (`etag`, `last_modified`, `content_type`) on entries and SHALL expose `KeyLock::revalidate` to update freshness horizons and validator metadata without rewriting the referenced blob file.

#### Scenario: Revalidate extends blob horizon without rewriting blob

- **WHEN** a stale blob entry is revalidated via `KeyLock::revalidate` with a new `Policy` and updated `etag`
- **THEN** subsequent `Cache::lookup_blob` returns `Lookup::Fresh` with the updated `etag` while the blob file inode and modification time remain unchanged

#### Scenario: Revalidate rejects missing blob

- **WHEN** a key's blob file was deleted externally and the caller invokes `KeyLock::revalidate`
- **THEN** `KeyLock::revalidate` returns an error so the caller performs a full upstream fetch

### Requirement: Unified usage accounting and blob garbage collection

`Cache::usage`, `Cache::prune`, and `Cache::clear` SHALL account for unique stored blob bytes alongside entry metadata under `Limits`, and `Cache::prune` SHALL remove unreferenced blobs older than its staging grace window and orphaned blob `.tmp` files.

#### Scenario: Evicting last referencing entry frees blob bytes

- **WHEN** two keys reference the same blob, one key is evicted by LRU prune, and then the second key expires and is pruned
- **THEN** the blob remains readable after the first prune and is deleted by the second prune, reducing `Cache::usage().bytes` accordingly
