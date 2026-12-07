---
unixd: minor
---

Add typed kernel `PeerIdentity`, policy-driven `PeerPolicy` / `authorize_peer` (with atomic macOS `LOCAL_PEERTOKEN` + Developer ID `SecCode` validation, fast UID-only checks, and `spawn_blocking` offload in `unixd-tokio`), `with_peer_policy` on `RpcServer`/`Mux`/`AsyncRpcServer`, and opt-in `deny_debugger_attach()` with debug-only `UNIXD_ALLOW_DEBUG=1` bypass.
