## MODIFIED Requirements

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

## ADDED Requirements

### Requirement: Atomic socket creation and stale cleanup

`ListenerSource::Managed` SHALL bind its socket at mode `0600` atomically under a process-wide umask lock inside a `0700` user-owned directory and SHALL remove a stale socket only while holding `daemon.lock` after a probe connect returns `ConnectionRefused`.

#### Scenario: Stale socket after crash

- **WHEN** an orphaned socket file exists with no listening process and a new daemon starts with `ListenerSource::Managed`
- **THEN** the daemon verifies `ConnectionRefused`, removes the stale socket under `daemon.lock`, and binds a fresh `0600` socket
