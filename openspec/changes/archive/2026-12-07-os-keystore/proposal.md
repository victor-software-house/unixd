# Proposal

## Motivation

`unixd-secrets` currently provides only the in-memory `SecretStore<S, C>`.
Every consumer that needs persistent per-user secrets on macOS or Linux must duplicate OS credential FFI or pull heavy third-party keyring crates:

1. [`unixd-mcp`][unixd-mcp-token] carries 540 lines of macOS `Security.framework` and `CoreFoundation` FFI (`token/macos.rs` and `token/macos_cf.rs`) for Data Protection Keychain storage and `SecCodeCopySelf` Developer ID verification, hardcoded to local-only (`ThisDeviceOnly`) items.
2. External Rust daemon and CLI consumers need the same audited pure-Rust Data Protection Keychain backend with optional iCloud Keychain synchronization (`kSecAttrSynchronizable`) and zero Legacy Login Keychain or ad-hoc signing fallbacks. They also need matching zero-Tokio Linux backends (`$CREDENTIALS_DIRECTORY` and kernel `keyutils`).

Centralizing persistent OS keystores inside [`unixd-secrets`][unixd-secrets] eliminates FFI duplication across `unixd-mcp` and downstream tools while keeping `unixd-secrets` free of async runtimes and external FFI crates.

This change belongs to [UXD-013][tasks].

## Changes

1. Add a zero-Tokio `keystore` module to [`unixd-secrets`][unixd-secrets] defining the `Keystore` trait, secret-free `KeystoreError`, and zeroized `SecretBox<String>` reads.
2. Implement `keystore::macos::MacosKeychain` using direct `Security.framework` and `CoreFoundation` C FFI supporting `KeychainSync::Local` (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`) and `KeychainSync::ICloud` (`kSecAttrSynchronizable = kCFBooleanTrue`, `kSecAttrAccessibleAfterFirstUnlock`), optional `access_group` and `label`, and `is_developer_id_signed()` fail-closed verification with no Legacy Login Keychain or ad-hoc fallback.
3. Implement `keystore::linux::CredentialsDir` (`$CREDENTIALS_DIRECTORY/<name>` with `O_NOFOLLOW | O_NONBLOCK` path safety and configurable read cap) and `keystore::linux::KeyutilsKeystore` (pure Linux `add_key` / `keyctl` syscalls for `x86_64` and `aarch64`, zero external crates).
4. Migrate [`unixd-mcp`][unixd-mcp-token] to call `unixd_secrets::keystore::macos` directly, deleting `crates/unixd-mcp/src/token/macos_cf.rs` and the duplicated `SecItem*` and `SecCodeCopySelf` bindings from `crates/unixd-mcp/src/token/macos.rs`.
5. Re-export `keystore` through `unixd::secrets` and update [`docs/design/daemon-and-cache.md`][contract] and `AGENTS.md`.

## Capabilities

### New Capabilities

- `os-keystore`: zero-Tokio persistent OS credential stores in `unixd-secrets` covering macOS Data Protection Keychain (local and iCloud-synced) and Linux `CREDENTIALS_DIRECTORY` plus kernel `keyutils`.

## Impact

1. Code: `crates/unixd-secrets`, `crates/unixd-mcp`, `crates/unixd`, `docs/design/daemon-and-cache.md`, `AGENTS.md`.
2. Dependencies: zero new crate dependencies and zero Tokio outside `unixd-tokio`; `check:runtime-free` and `deny.toml` remain unchanged.
3. Compatibility: additive public API on `unixd-secrets` and `unixd`; preserves existing `SecretStore` and `unixd-mcp` `TokenStore` behavior.

[unixd-mcp-token]: ../../../../crates/unixd-mcp/src/token.rs
[unixd-secrets]: ../../../../crates/unixd-secrets/src/lib.rs
[tasks]: ../../../../tasks.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
