# activation Specification

## Purpose

How a unixd daemon starts: the platform service manager owns the socket, hands it over on standard input, and starts the daemon on demand.

## Requirements

### Requirement: The service manager starts the daemon

`unixd` SHALL support service-manager activation through `ListenerSource::Activated` and hardened self-spawn through `ListenerSource::Managed`, and SHALL NOT combine both modes on one listener.

#### Scenario: First connection on macOS

- **WHEN** the LaunchAgent is bootstrapped with `launchctl bootstrap gui/$(id -u)` and no daemon process is running
- **AND** a client connects to the socket and sends one request
- **THEN** launchd starts the daemon and the client receives a response

#### Scenario: First connection on Linux

- **WHEN** the socket unit is started with `systemctl --user enable --now unixd-example.socket` and the service is inactive
- **AND** a client connects to the socket and sends one request
- **THEN** systemd starts the service and the client receives a response

#### Scenario: Hardened self-spawn behind verified flocks

- **WHEN** a client configured with `AutoStart` connects to an unavailable managed socket
- **THEN** the client acquires `start.lock`, spawns the daemon in `/`, waits for its `ready` line, and connects to a single daemon holding a verified `daemon.lock`

### Requirement: The socket arrives on standard input

unixd SHALL take its listening socket from standard input with safe standard
library calls, and SHALL NOT use `unsafe` to adopt a descriptor.

#### Scenario: Adopting the listener

- **WHEN** the daemon starts under launchd with `inetdCompatibility` `Wait = true`, or under systemd with `StandardInput=socket`
- **THEN** `stdin().as_fd().try_clone_to_owned()` yields a descriptor that converts to a listening `UnixListener`

### Requirement: Idle exit keeps the socket

unixd SHALL stop accepting before an idle exit, SHALL NOT unlink the socket
path, and the next connection SHALL start a new daemon.

#### Scenario: Relaunch after idle

- **WHEN** the daemon exits after an idle timeout of 5 seconds
- **AND** a client connects 15 seconds later
- **THEN** the connection is not refused, and a new daemon process answers it

### Requirement: Atomic socket creation and stale cleanup

`ListenerSource::Managed` SHALL bind its socket at mode `0600` atomically under a process-wide umask lock inside a `0700` user-owned directory and SHALL remove a stale socket only while holding `daemon.lock` after a probe connect returns `ConnectionRefused`.

#### Scenario: Stale socket after crash

- **WHEN** an orphaned socket file exists with no listening process and a new daemon starts with `ListenerSource::Managed`
- **THEN** the daemon verifies `ConnectionRefused`, removes the stale socket under `daemon.lock`, and binds a fresh `0600` socket
