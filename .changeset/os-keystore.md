---
"unixd": patch
---

Add zero-Tokio persistent OS `keystore` backends to `unixd-secrets` (macOS Data Protection Keychain with local and iCloud `kSecAttrSynchronizable` sync and Developer ID verification; Linux `CREDENTIALS_DIRECTORY` and kernel `keyutils`) and deduplicate `unixd-mcp` onto `unixd-secrets`.
