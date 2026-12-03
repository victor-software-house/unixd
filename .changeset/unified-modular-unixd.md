---
"unixd": patch!
---

Rebuild the workspace into modular leaf crates (`unixd-os`, `unixd-protocol`, `unixd-cache`, `unixd-service`, `unixd-secrets`, `unixd-tokio`) behind the `unixd` facade under one unified workspace release, fixing audit defects and adding `RuntimeDir`, `ProtocolRange`, pluggable `FrameCodec`, buffered 64 KiB streams, async `RpcClient`, `InstallOptions::env`, and epoch-fenced `SecretStore`.
