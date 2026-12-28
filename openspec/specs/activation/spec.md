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
- **THEN** the client acquires `start.lock`, spawns the daemon in `/`, waits for its `ready` line, and connects to a single daemon with a verified `daemon.lock`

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

`ListenerSource::Managed` SHALL bind its socket at mode `0600` inside a verified `0700` user-owned `O_NOFOLLOW` directory without mutating the process-wide `umask`.
Linux SHALL pre-set `0600` via `fchmod` before `bind`, and macOS SHALL tighten the entry via `fchmodat` with `AT_SYMLINK_NOFOLLOW` before `listen`.
The daemon SHALL remove a stale socket only under `daemon.lock` after a probe connect returns `ConnectionRefused`.

#### Scenario: Stale socket after crash

- **WHEN** an orphaned socket file exists with no listening process and a new daemon starts with `ListenerSource::Managed`
- **THEN** the daemon verifies `ConnectionRefused`, removes the stale socket under `daemon.lock`, and binds a fresh `0600` socket

### Requirement: Runtime directory and socket path budgeting

`unixd-os` SHALL provide `RuntimeDir` and `SocketKey` that derive per-user socket paths from `$XDG_RUNTIME_DIR`, Apple's per-user temporary directory, or `TMPDIR`, and list active sockets in that directory. They SHALL fall back automatically to `/tmp/<app>-<uid>/<hash>` when the resulting path would exceed the platform `sun_path` limit (103 bytes on macOS, 107 bytes on Linux).

#### Scenario: Long runtime directory falls back inside sun_path budget

- **WHEN** `RuntimeEnv` supplies a 110-byte `XDG_RUNTIME_DIR` and `RuntimeDir::resolve("demo", &env)` resolves a socket path
- **THEN** the returned socket path sits under `/tmp/demo-<uid>/` and its byte length is within the platform `sun_path` limit

### Requirement: Verified activated stdin socket

`ListenerSource::Activated` and `unixd-service::adopt_activated_listener` SHALL verify that the adopted stdin descriptor is a listening Unix socket with mode `0600` or stricter inside a `0700` user-owned directory, refusing world- or group-accessible listeners.

#### Scenario: World-readable activated socket is refused

- **WHEN** a listener bound at mode `0644` is passed to `verify_activated_socket`
- **THEN** verification fails with `StartupError::UnsafePath`

### Requirement: Hardened child spawn for self-starting daemons

`AutoStart` SHALL launch managed daemons through `unixd_os::process::ChildSpawn` with explicit `EnvPolicy`, `setsid`, `ETXTBSY` retries, a `poll`-bounded readiness pipe honoring the caller's deadline, stderr capture on early exit, and child reaping so neither zombies nor reader threads leak.

#### Scenario: Failing child reports exit status and stderr without leaking a zombie

- **WHEN** an `AutoStart` command exits immediately with status 2 and writes `"bad config"` to stderr
- **THEN** `spawn_and_wait` returns an error containing the exit status and `"bad config"`, reaps the child, and leaves no background reader thread running
