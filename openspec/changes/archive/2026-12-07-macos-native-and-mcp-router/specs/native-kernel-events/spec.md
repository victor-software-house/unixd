# Native kernel event loop and pressure hooks

## Purpose

Define the zero-Tokio `kqueue(2)` and `epoll(7)` event loop, kernel signal handling, file watching, process watching, and macOS memory pressure reclamation in `unixd-os` and `unixd`.

## ADDED Requirements

### Requirement: Native kqueue and epoll readiness poller

`unixd-os::events::Poller` SHALL use `kqueue(2)` on macOS and `epoll(7)` on Linux with persistent fd registration and early peer hangup (`EV_EOF` / `EPOLLRDHUP`).
`unixd` `Mux` SHALL run on `Poller` without rebuilding a `poll(2)` array on every wakeup.

#### Scenario: Peer half-close surfaces immediately

- **WHEN** a connected client closes its socket while `Mux` waits on `Poller`
- **THEN** `Poller` delivers a hangup event on that token and `Mux` removes the client cleanly

### Requirement: Kernel-native signal delivery

`Poller` SHALL watch `SIGTERM` and `SIGINT` through `EVFILT_SIGNAL` on macOS and `signalfd(2)` on Linux so `unixd` no longer depends on `signal-hook`.

#### Scenario: SIGTERM triggers graceful drain

- **WHEN** a running `unixd` daemon receives `SIGTERM`
- **THEN** `Poller` wakes immediately and begins draining open connections

### Requirement: Atomic-rename file watching with O_EVTONLY and inotify

`Poller` SHALL watch a config file and its parent folder using `O_EVTONLY` + `EVFILT_VNODE` on macOS and `inotify(7)` on Linux, coalescing bursts with a configurable debounce (default `50 ms`, `0s` disables).

#### Scenario: Editor atomic rename triggers one reload event

- **WHEN** a process writes `config.toml.tmp` and renames it over `config.toml`
- **THEN** the watcher re-arms on the new inode and emits one change event after the debounce window

### Requirement: Process exit and macOS memory pressure events

`Poller` SHALL support watching a peer or parent PID exit (`EVFILT_PROC` `NOTE_EXIT` on macOS, `pidfd_open(2)` on Linux).
On macOS, `Poller` SHALL register `EVFILT_MEMORYSTATUS` (when `reclaim_on_pressure` is `true`, the default) and call `unixd_os::memory::reclaim()` on warn or critical pressure.

#### Scenario: Memory pressure hook can be disabled

- **WHEN** a server configures `Lifecycle::reclaim_on_pressure = false`
- **THEN** `Poller` does not register `EVFILT_MEMORYSTATUS`
