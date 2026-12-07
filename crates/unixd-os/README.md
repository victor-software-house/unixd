# unixd-os

Safe Unix OS primitives shared across the `unixd` workspace, with zero async runtime and zero JSON dependency.

## Capabilities

- **Runtime paths (`runtime`):** `RuntimeDir` and `SocketKey` derive per-user socket paths from `$XDG_RUNTIME_DIR`, Apple's per-user temp dir, or `TMPDIR`, falling back automatically to `/tmp/<app>-<uid>/<hash>` when `sun_path` would overflow, plus socket discovery.
- **Private sockets and files (`socket`, `private`, `identity`):** atomic `0600` socket creation with host listen backlog, verified activated stdin sockets, `O_NOFOLLOW` `0700`/`0600` filesystem helpers, and peer-UID verification.
- **Verified locks (`lock`):** `(dev, ino)`-verified `InstanceLock`, `StartLock`, and auto-unlinking `KeyLockGuard`, plus non-leaking bounded `wait_for_release`.
- **Hardened child spawn (`process`):** explicit `EnvPolicy`, `setsid`, `ETXTBSY` retries, `poll`-bounded readiness pipe, stderr capture on early exit, and child reaping.
- **Native kernel event loop (`events`):** `Poller` multiplexes persistent socket readiness (`kqueue` on macOS, `epoll` on Linux) and native `SIGINT`/`SIGTERM` delivery (`EVFILT_SIGNAL`/`signalfd`). It also supports debounced atomic-rename file watches (`O_EVTONLY` + `EVFILT_VNODE`/`inotify`), child exit notifications (`EVFILT_PROC`/`pidfd_open`), and macOS `EVFILT_MEMORYSTATUS` memory pressure reclaim callbacks.
- **Process hygiene (`hardening`, `memory`, `clock`, `shutdown`, `duration`):** core-dump hardening, opt-in macOS `PT_DENY_ATTACH`, macOS `kern.maxfilesperproc` `RLIMIT_NOFILE` lift, OS allocator trim, deterministic `Clock` / `ManualClock`, RAII `Shutdown`, and zero-dependency duration parsing.

## Example

```rust,no_run
use unixd_os::runtime::{RuntimeDir, SocketKey};

let dir = RuntimeDir::from_process("my-cli");
let key = SocketKey::builder().part("profile", "default").build();
let socket = dir.socket_for(&key, "daemon.sock");
assert!(!socket.as_os_str().is_empty());
```

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-os).

## License

MIT.
