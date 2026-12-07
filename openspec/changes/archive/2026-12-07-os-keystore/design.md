# Design: shared persistent OS keystore in `unixd-secrets`

This design covers [UXD-013][tasks] and extends the [workspace contract][contract].

## 1. Crate placement and zero-async boundary

Persistent OS credential storage lives in [`unixd-secrets`][unixd-secrets] under `unixd_secrets::keystore`, re-exported through `unixd::secrets::keystore`.

1. `unixd-secrets` stays zero-Tokio and adds zero new crate dependencies: macOS uses `Security.framework` and `CoreFoundation` C FFI, Linux `CredentialsDir` uses `std::fs` and `rustix`, and Linux `KeyutilsKeystore` uses direct Linux `syscall` invocations (`add_key`, `keyctl`) on `x86_64` and `aarch64`.
2. Every secret read returns `SecretBox<String>` so callers never receive an unzeroized heap string by accident, and `KeystoreError` never embeds secret values or file contents in `Display` or `Debug`.
3. Async D-Bus Secret Service clients (such as `oo7`) remain out of `unixd-secrets` so `unixd` never pulls an async D-Bus stack or extra licenses into its zero-Tokio core. Tokio consumers can layer an async D-Bus backend in front of `unixd-secrets` when desired.

### Alternatives considered

- **Creating a ninth workspace crate `unixd-keyring`:** splits in-memory and persistent secret handling across two crates even though `unixd-mcp` already depends on `unixd-secrets` and `keystore` adds zero dependencies.
- **Wrapping `apple-native-keyring-store` or `oo7` inside `unixd-secrets`:** `apple-native-keyring-store` does not expose `kSecAttrSynchronizable` or strict Developer ID verification and pulls external dependencies, while `oo7` requires an async runtime (`tokio` or `async-io`) that violates `check:runtime-free` and expands `deny.toml`.

## 2. macOS Data Protection Keychain (`keystore::macos`)

1. **`MacosKeychain` and `KeychainOptions`:**
   - Uses `kSecClassGenericPassword` with `kSecUseDataProtectionKeychain = kCFBooleanTrue` on every `SecItemCopyMatching`, `SecItemAdd`, `SecItemUpdate`, and `SecItemDelete` call.
   - `KeychainSync::Local` (default) sets `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` and omits `kSecAttrSynchronizable`.
   - `KeychainSync::ICloud` sets `kSecAttrAccessibleAfterFirstUnlock` and sets `kSecAttrSynchronizable = kCFBooleanTrue` on reads, writes, updates, and deletes so iCloud Keychain queries match synchronized items.
   - Optional `access_group` sets `kSecAttrAccessGroup` when provided (leaving the binary's default entitlement access group when omitted, with no hardcoded Team ID).
   - Optional `label` sets `kSecAttrLabel` on `SecItemAdd`.
   - Never falls back to the Legacy Login Keychain or ad-hoc code signing.
2. **Developer ID verification (`is_developer_id_signed`):**
   - Moves the existing `SecCodeCopySelf` + Apple-anchored Developer ID requirement + hardened runtime + non-ad-hoc check from [`unixd-mcp`][unixd-mcp-macos] into `unixd_secrets::keystore::macos::is_developer_id_signed()`.
   - By default, `KeychainOptions::require_developer_id` is `true`, so `MacosKeychain` returns `KeystoreError::NotDeveloperIdSigned` on unsigned or ad-hoc binaries before calling `SecItem*`.
   - **Override and disable:** callers can pass `KeychainOptions::with_require_developer_id(false)` to attempt `Security.framework` calls directly (for example in custom-entitled test harnesses), and `KeychainOptions::with_sync(KeychainSync::ICloud)` switches from local-only to iCloud-synced items.
3. **`unixd-mcp` deduplication:**
   - [`crates/unixd-mcp/src/token/macos.rs`][unixd-mcp-macos] delegates Keychain CRUD and `is_developer_id_signed()` to `unixd_secrets::keystore::macos`, deleting `crates/unixd-mcp/src/token/macos_cf.rs` and keeping only the `LocalAuthentication` Objective-C shim in `unixd-mcp`.

### Alternatives considered

- **Using `kSecAttrSynchronizableAny` on all reads:** mixes local device-only tokens with iCloud-synced items under the same service/account pair and prevents `SecItemUpdate` from targeting one sync scope predictably.
- **Allowing Legacy Login Keychain fallback on unsigned binaries:** violates the workspace Apple signing policy and causes silent security downgrade and repeated macOS ACL prompts across updates.

## 3. Linux backends (`keystore::linux`)

1. **`CredentialsDir` (`systemd` `LoadCredential` / `LoadCredentialEncrypted`):**
   - Resolves `$CREDENTIALS_DIRECTORY` via `CredentialsDir::from_env()` or an explicit directory via `CredentialsDir::new(path)`.
   - Rejects empty names, path separators, NUL bytes, `.` and `..`, symlinks (`O_NOFOLLOW`), and non-regular files.
   - Caps reads at `DEFAULT_MAX_SECRET_BYTES` (`64 KiB`) before allocation; trims one trailing ASCII newline (`\r\n` or `\n`) and returns `SecretBox<String>`.
   - **Override and disable:** `CredentialsDir::with_max_bytes(limit)` overrides the byte cap (`0` disables the cap); read-only by nature (`set` and `delete` return `KeystoreError::Unavailable`).
2. **`KeyutilsKeystore` (Linux kernel keyring):**
   - Uses direct Linux kernel syscalls (`add_key`, `keyctl` with `KEYCTL_SEARCH`, `KEYCTL_READ`, and `KEYCTL_UNLINK`) on `x86_64` and `aarch64` against `KeyringTarget::User` (`KEY_SPEC_USER_KEYRING`, default) or `KeyringTarget::Session` (`KEY_SPEC_SESSION_KEYRING`), searching strictly the configured keyring with destination `0` so lookups never link keys as a side effect.
   - Encodes key descriptions as `<service>:<account>` (validating non-empty, NUL-free inputs), caps reads at `max_bytes` (default `64 KiB`), and maps `ENOKEY`/`EKEYEXPIRED`/`EKEYREVOKED` to `Ok(None)` on `get` and `Ok(false)` on `delete`, and `ENOSYS`/`EACCES`/`EPERM` to `KeystoreError::Unavailable`.
   - **Override and disable:** `KeyutilsKeystore::with_target(target)` selects user vs session keyring, and `KeyutilsKeystore::with_max_bytes(limit)` overrides or disables (`0`) the read cap.

### Alternatives considered

- **Linking `libkeyutils` via C FFI:** breaks static musl builds and adds a system library dependency.
- **Adding `linux-keyutils` crate:** pulls direct `libc` and `bitflags` workspace dependencies into `unixd-secrets` for three trivial kernel syscalls.

[tasks]: ../../../../tasks.yaml
[contract]: ../../../../docs/design/daemon-and-cache.md
[unixd-secrets]: ../../../../crates/unixd-secrets/src/lib.rs
[unixd-mcp-macos]: ../../../../crates/unixd-mcp/src/token/macos.rs
