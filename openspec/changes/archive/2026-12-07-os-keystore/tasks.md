# Tasks: shared persistent OS keystore in `unixd-secrets`

Tracked as [UXD-013][tasks].
Compile, format, lint, and test checks run in PR CI on Linux and macOS runners.

## 1. Core `keystore` module (`unixd-secrets`)

- [x] 1.1 Add `keystore` trait, `KeystoreError`, input validation, and `unixd::secrets` re-exports in [`unixd-secrets`][unixd-secrets] and [`unixd`][unixd-crate].
  Verify: unit tests prove empty and NUL-containing identifiers return `KeystoreError::InvalidInput` and `Display`/`Debug` never leak secrets.
- [x] 1.2 Implement `keystore::macos` (`MacosKeychain`, `KeychainOptions`, `KeychainSync::Local`, `KeychainSync::ICloud`, `is_developer_id_signed`, CoreFoundation wrappers) in `crates/unixd-secrets/src/keystore/macos.rs` and `macos_cf.rs` with zero external crates and zero Legacy Login Keychain fallback.
  Verify: macOS CI verifies compilation, `is_developer_id_signed() == false` in unsigned test binaries, fail-closed `KeystoreError::NotDeveloperIdSigned`, and attribute builder behavior.
- [x] 1.3 Implement `keystore::linux` (`CredentialsDir` and `KeyutilsKeystore` via direct Linux syscalls on `x86_64` and `aarch64`) in `crates/unixd-secrets/src/keystore/credentials_dir.rs` and `linux.rs`.
  Verify: Linux CI tests prove `CredentialsDir` reads, trims, rejects symlinks/traversal/oversized files, and exercises `KeyutilsKeystore` round-trip or clean `Unavailable` handling.

## 2. Deduplicate `unixd-mcp` and update docs

- [x] 2.1 Refactor [`crates/unixd-mcp/src/token/macos.rs`][unixd-mcp-macos] and [`crates/unixd-mcp/src/token.rs`][unixd-mcp-token] to delegate Keychain CRUD and `is_developer_id_signed()` to `unixd_secrets::keystore::macos`, deleting `crates/unixd-mcp/src/token/macos_cf.rs`.
  Verify: all existing `unixd-mcp` token and router tests pass on Linux and macOS CI with zero duplicate `SecItem*` FFI.
- [x] 2.2 Update [`docs/design/daemon-and-cache.md`][contract], `AGENTS.md`, and add a patch changeset for `unixd`.
  Verify: `mise run specs`, `mise run check:runtime-free`, `mise run check:features`, and PR `verify / Verify` pass on Linux and macOS CI.

[tasks]: ../../../../tasks.yaml
[unixd-secrets]: ../../../../crates/unixd-secrets/src/lib.rs
[unixd-crate]: ../../../../crates/unixd/src/lib.rs
[unixd-mcp-macos]: ../../../../crates/unixd-mcp/src/token/macos.rs
[unixd-mcp-token]: ../../../../crates/unixd-mcp/src/token.rs
[contract]: ../../../../docs/design/daemon-and-cache.md
