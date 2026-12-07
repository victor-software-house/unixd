# Persistent OS keystore (`unixd-secrets`)

## Purpose

Define zero-Tokio persistent OS credential backends in `unixd-secrets` for macOS Data Protection Keychain and Linux credential stores, reused by `unixd-mcp` and downstream tools.

## ADDED Requirements

### Requirement: Common zeroized Keystore interface

`unixd-secrets::keystore` SHALL expose a synchronous `Keystore` trait (`label`, `get`, `set`, `delete`) returning `SecretBox<String>` and a `#[non_exhaustive]` `KeystoreError` whose `Display` and `Debug` output never contains secret values.
Empty or NUL-containing service or account identifiers SHALL return `KeystoreError::InvalidInput`.

#### Scenario: Invalid empty service or account is rejected without touching the OS

- **WHEN** a caller invokes `get`, `set`, or `delete` with an empty `service`, empty `account`, or a string containing `\0`
- **THEN** the backend returns `Err(KeystoreError::InvalidInput)` without invoking OS APIs

### Requirement: macOS Data Protection Keychain without Legacy or ad-hoc fallback

`unixd-secrets::keystore::macos` SHALL provide `MacosKeychain`, `KeychainOptions`, `KeychainSync` (`Local` and `ICloud`), and `is_developer_id_signed()` via direct `Security.framework` and `CoreFoundation` C FFI with zero external crates.
Every query SHALL set `kSecUseDataProtectionKeychain = kCFBooleanTrue` and SHALL never fall back to the Legacy Login Keychain or ad-hoc signing.

#### Scenario: Unsigned macOS binary fails closed on Data Protection Keychain access

- **WHEN** an unsigned or ad-hoc signed macOS test binary calls `MacosKeychain::new(KeychainOptions::default()).get("com.example.tool", "api-key")`
- **THEN** the call returns `Err(KeystoreError::NotDeveloperIdSigned)` without touching the Legacy Login Keychain

### Requirement: macOS local and iCloud Keychain sync modes

`KeychainSync::Local` SHALL write with `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` and omit `kSecAttrSynchronizable`.
`KeychainSync::ICloud` SHALL set `kSecAttrSynchronizable = kCFBooleanTrue` on reads, writes, updates, and deletes and write with `kSecAttrAccessibleAfterFirstUnlock`.

#### Scenario: iCloud sync option targets synchronizable Data Protection attributes

- **WHEN** a caller constructs `KeychainOptions::new(KeychainSync::ICloud).with_access_group("TEAM.com.example.tool")`
- **THEN** `MacosKeychain` targets `kSecUseDataProtectionKeychain = true`, `kSecAttrSynchronizable = true`, `kSecAttrAccessibleAfterFirstUnlock`, and `kSecAttrAccessGroup`

### Requirement: Linux CREDENTIALS_DIRECTORY reader

`unixd-secrets::keystore::linux` SHALL provide `CredentialsDir` for reading `$CREDENTIALS_DIRECTORY/<name>` with single-component filename validation, `O_NOFOLLOW` symlink rejection, trailing newline trimming, and a configurable byte cap (default `65536` bytes, `0` disables).

#### Scenario: CredentialsDir rejects path traversal and symlinks

- **WHEN** `CredentialsDir::new(&dir).get("service", "../secret")` or `get("service", "link")` (where `link` is a symlink) runs on Linux
- **THEN** traversal returns `Err(KeystoreError::InvalidInput)` and symlink reads fail without following the target

#### Scenario: CredentialsDir reads bounded credential into SecretBox

- **WHEN** `$CREDENTIALS_DIRECTORY/api-key` contains `"token-value\n"` within the configured byte cap
- **THEN** `CredentialsDir::get("service", "api-key")` returns `Ok(Some(secret))` exposing `"token-value"` and rejecting payloads exceeding `max_bytes`

### Requirement: Linux kernel keyutils backend

`unixd-secrets::keystore::linux` SHALL provide `KeyutilsKeystore` using direct Linux `add_key` and `keyctl` (`KEYCTL_SEARCH`, `KEYCTL_READ`, `KEYCTL_UNLINK`) syscalls (`x86_64` and `aarch64`) against `KeyringTarget::User` or `KeyringTarget::Session` with configurable read cap, bounded retry on concurrent payload growth, and zero external crates.

#### Scenario: KeyutilsKeystore maps missing keys to None and restricted syscalls to Unavailable

- **WHEN** `KeyutilsKeystore::new().get("service", "missing-account")` runs on Linux
- **THEN** it returns `Ok(None)` when the key does not exist or `Err(KeystoreError::Unavailable)` when the container blocks keyring syscalls

### Requirement: Single Security.framework implementation across workspace

`unixd-mcp` SHALL delegate macOS Data Protection Keychain CRUD and `is_developer_id_signed()` to `unixd-secrets::keystore::macos` and SHALL remove its duplicate `CoreFoundation` and `SecItem*` FFI bindings.
`unixd-secrets` and `unixd-mcp` SHALL remain free of `tokio`.

#### Scenario: unixd-mcp token store uses unixd-secrets without duplicate FFI

- **WHEN** `mise run verify` and `mise run check:runtime-free` run on Linux and macOS CI
- **THEN** all `unixd-secrets` and `unixd-mcp` tests pass with zero duplicate `SecItem*` FFI in `unixd-mcp` and zero `tokio` edges in `unixd-secrets` or `unixd-mcp`
