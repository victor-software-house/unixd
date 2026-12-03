# Changelog

## unixd 0.0.7

### Breaking

- Rebuild the workspace into modular leaf crates (`unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, `unixd-tokio`) behind the `unixd` facade under one unified workspace release, fixing audit defects and adding `RuntimeDir`, `ProtocolRange`, pluggable `FrameCodec`, buffered 64 KiB streams, async `RpcClient`, `InstallOptions::env`, and epoch-fenced `SecretStore` ([`16ad188`](https://github.com/victor-software-house/unixd/commit/16ad18851cff625d2059a31bbb8ce477bb2f04f6)).
