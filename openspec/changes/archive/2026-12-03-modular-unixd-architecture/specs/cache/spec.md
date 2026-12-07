## MODIFIED Requirements

### Requirement: No async runtime

`unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, and default `unixd` SHALL depend on no async runtime, and `cargo-deny` `wrappers` SHALL confine `tokio` and `tokio-util` exclusively to `unixd-tokio`.

#### Scenario: Dependency tree

- **WHEN** `mise run check:runtime-free` runs
- **THEN** `cargo tree --edges normal` contains no `tokio` in `unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, or default `unixd`

## ADDED Requirements

### Requirement: Single-pass cache lookup reusing shared OS primitives

`unixd-cache` SHALL reuse `unixd-os` for private directory checks, verified locks, `Clock`, and duration parsing, and SHALL accept a caller clock without `Arc<dyn Clock>` in public signatures. It SHALL decode stored entries in a single JSON pass using `&RawValue` before decoding the payload type.

#### Scenario: Newer-schema entry skips payload decode in single pass

- **WHEN** a cache opened at schema 1 reads an entry written at schema 2 whose payload shape differs from `T`
- **THEN** `Cache::lookup` inspects the header once, skips decoding `T`, and returns `Lookup::Miss`
