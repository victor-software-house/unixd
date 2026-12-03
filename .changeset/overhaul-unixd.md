---
unixd: patch!
unixd-cache: patch!
---

Overhaul `unixd` onto a zero-Tokio `rustix::event::poll` multiplexer supporting persistent bidirectional sessions, one-shot RPC, both socket activation and hardened self-spawn, and opt-in `service`, `secrets`, and `tokio` features; modularize `unixd-cache` and remove `humantime-serde`.
