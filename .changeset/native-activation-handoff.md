---
unixd: patch
unixd-os: patch
unixd-service: patch
---

Replace legacy stdin socket activation with named `launch_activate_socket` (macOS) and `LISTEN_FDS` / `LISTEN_FDNAMES` (Linux) adoption, add macOS `ProcessType` / `EnablePressuredExit` / `EnableTransactions` (`ActivityTransaction`) and an Objective-C `SMAppService` shim, and add dual-slot `upgrade_handoff` with atomic symlink `rename(2)` and stale-binary detection.
