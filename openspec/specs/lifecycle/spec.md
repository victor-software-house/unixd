# lifecycle Specification

## Purpose

How a unixd daemon runs under its service manager: the stdin listener, unit install and uninstall, one drain path, and the idle exit.

## Requirements

### Requirement: The listener comes from stdin

`ListenerSource::Activated` SHALL change its working directory to `/`, adopt the listening socket from stdin with safe standard-library calls, and leave the socket file intact on exit.

#### Scenario: Client directory removed

- **WHEN** a client in a temporary directory triggers the first start, the directory is removed, and a second request arrives
- **THEN** the second request succeeds

#### Scenario: Socket survives idle exit

- **WHEN** an activated daemon exits after `Lifecycle::idle_timeout`
- **THEN** the socket file still exists and the next connection starts a new daemon

### Requirement: Units install and uninstall idempotently

Under the optional `service` feature, `service::install` SHALL write units for `launchd` (with explicit stdout and stderr paths) or `systemd --user` (with explicit restart limits and `daemon-reload` before enable/restart), and `service::uninstall` SHALL remove only that service's files.

#### Scenario: Round trip

- **WHEN** `service::install` runs twice, a client connects, `service::uninstall` runs, and `service::install` runs again
- **THEN** each connection is served and exactly one unit set for the label exists at the end

#### Scenario: Path too long

- **WHEN** the computed socket path exceeds the platform `sun_path` limit (103 bytes on macOS, 107 bytes on Linux)
- **THEN** `service::install` fails with `InstallError::SocketPathTooLong` and writes no file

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

`Mux` SHALL run accept, client I/O, `SIGINT`/`SIGTERM` signal pipe handling, shutdown requests, and `Lifecycle::idle_timeout` on one `rustix::event::poll` thread without Tokio, and SHALL call `memory::reclaim` on idle when `Lifecycle::reclaim_on_idle` is enabled.

#### Scenario: Signal drain under hard deadline

- **WHEN** a running daemon receives `SIGTERM` while a client holds an open connection
- **THEN** the daemon stops accepting new connections, drains open connections up to `Lifecycle::drain_timeout`, and exits cleanly
