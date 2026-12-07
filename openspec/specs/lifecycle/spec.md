# lifecycle Specification

## Purpose

How a unixd daemon runs under its service manager: the stdin listener, unit install and uninstall, one drain path, and the idle exit.

## Requirements

### Requirement: The listener comes from stdin

`ListenerSource::Activated` SHALL change its working directory to `/`, adopt the listening socket from stdin with safe standard-library calls, and leave the socket file intact on exit.

#### Scenario: Client directory removed

- **WHEN** a client in a temporary directory triggers the first start, the directory is removed, and a second request arrives
- **THEN** the second request succeeds

#### Scenario: Socket remains after idle exit

- **WHEN** an activated daemon exits after `Lifecycle::idle_timeout`
- **THEN** the socket file still exists and the next connection starts a new daemon

### Requirement: Units install and uninstall idempotently

`unixd-service::install` SHALL support `InstallOptions::env` and `InstallOptions::working_dir` alongside log paths (`EnvironmentVariables` on `launchd` and `Environment=` on `systemd --user`), SHALL validate existing private directories without following symlinks, and SHALL preserve structured command and plist error causes.

#### Scenario: Round trip

- **WHEN** `service::install` runs twice, a client connects, `service::uninstall` runs, and `service::install` runs again
- **THEN** each connection is served and exactly one unit set for the label exists at the end

#### Scenario: Path too long

- **WHEN** the computed socket path exceeds the platform `sun_path` limit (103 bytes on macOS, 107 bytes on Linux)
- **THEN** `service::install` fails with `InstallError::SocketPathTooLong` and writes no file

#### Scenario: Installed unit carries explicit environment variables

- **WHEN** `InstallOptions` sets `env["PATH"] = "/usr/local/bin:/usr/bin"` and `service::install` renders the unit
- **THEN** the generated `launchd` plist includes `EnvironmentVariables` with `PATH`, and the generated `systemd` service includes `Environment="PATH=/usr/local/bin:/usr/bin"`

### Requirement: One drain path

The daemon SHALL stop accepting, wait up to `drain_timeout` for open
connections, abort what remains, and exit 0, for `SIGINT`, `SIGTERM`, a
shutdown request, and the idle timer alike.

#### Scenario: Signal during a request

- **WHEN** `SIGTERM` arrives while a handler is running and `drain_timeout` is 5 s
- **THEN** the handler's response is delivered and the daemon exits 0

#### Scenario: Idle timer waits for requests

- **WHEN** `idle_timeout` is 1 s and one request takes 3 s
- **THEN** the daemon does not exit before that request completes

### Requirement: Single-thread poll lifecycle with zero idle wakeups

`Mux` SHALL run accept, client I/O, `SIGINT`/`SIGTERM`, `Shutdown`, and `Lifecycle::idle_timeout` on one `rustix::event::poll` thread with reusable poll buffers, and SHALL NOT livelock when one client's socket returns `WouldBlock` while another client is idle. It SHALL raise macOS `RLIMIT_NOFILE` to `kern.maxfilesperproc` and bind sockets with the host listen backlog.

#### Scenario: Signal drain under hard deadline

- **WHEN** a running daemon receives `SIGTERM` while a client keeps an open connection
- **THEN** the daemon stops accepting new connections, drains open connections up to `Lifecycle::drain_timeout`, and exits cleanly

#### Scenario: Slow client beside idle client does not livelock Mux

- **WHEN** client A stops reading until its socket write buffer fills while client B stays connected and idle
- **THEN** `Mux` returns to `poll` without spinning, serves client B, and closes client A when its queue overflows

### Requirement: Bounded async RPC lifecycle sharing Shutdown

`unixd-tokio::AsyncRpcServer` SHALL accept `unixd_os::Shutdown`, cap concurrent handlers with a `tokio::sync::Semaphore` sized from `Limits::max_concurrent_rpc`, and drain active handlers under `Lifecycle::drain_timeout`.

#### Scenario: Concurrency cap bounds active async RPC handlers

- **WHEN** `Limits::max_concurrent_rpc` is 2 and 6 concurrent clients call `AsyncRpcClient::call`
- **THEN** at most 2 handler invocations execute simultaneously and all 6 clients receive their replies
