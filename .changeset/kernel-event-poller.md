---
unixd: minor
---

Add native kernel `Poller` (`kqueue`/`kevent64` on macOS, `epoll`/`signalfd`/`inotify`/`pidfd_open` on Linux) with persistent socket readiness, native signal delivery, debounced atomic-rename file watching, child process exit notifications, and macOS `EVFILT_MEMORYSTATUS` memory pressure reclaim callbacks; switch `Mux` and `RpcServer` onto `Poller`, add `Lifecycle::reclaim_on_pressure`, and remove `signal-hook`.
