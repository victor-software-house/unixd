# Native socket activation and dual-slot upgrades

## Purpose

Define named `launch_activate_socket` and `LISTEN_FDNAMES` activation, macOS agent QoS and transactions, Login Items checks, and zero-downtime dual-slot handoff in `unixd-service` and `unixd`.

## ADDED Requirements

### Requirement: Named socket activation without hijacking stdin

`unixd-service` SHALL generate macOS plists with named `Sockets` dictionaries and no `inetdCompatibility`, and Linux `.socket` units with `FileDescriptorName=` and no `StandardInput=socket`.
`unixd-os` and `unixd` SHALL adopt named descriptors through `launch_activate_socket` on macOS and `LISTEN_PID` / `LISTEN_FDS` / `LISTEN_FDNAMES` on Linux, and verify `0600` mode inside a `0700` user directory.

#### Scenario: Daemon adopts two named sockets while keeping stdin closed

- **WHEN** a daemon starts under `launchd` or `systemd --user` with sockets named `rpc` and `mcp`
- **THEN** `ListenerSource::ActivatedNamed` returns both non-blocking `O_CLOEXEC` listeners without reading fd `0`

#### Scenario: Child processes do not inherit Linux activation variables

- **WHEN** a Linux daemon adopts sockets from `LISTEN_PID`, `LISTEN_FDS`, and `LISTEN_FDNAMES`
- **THEN** those environment variables are cleared before any handler or subprocess runs

### Requirement: macOS agent QoS, pressured exit, and activity transactions

`unixd-service` SHALL default macOS plists to `ProcessType = "Interactive"`, `EnablePressuredExit = true`, and `EnableTransactions = true`, with explicit builder overrides to change or disable each key.
`unixd` SHALL hold an `ActivityTransaction` (`xpc_transaction_begin` / `xpc_transaction_end` on macOS) whenever a request or active client session is in flight.

#### Scenario: Idle daemon allows clean launchd termination

- **WHEN** all active sessions close and all in-flight RPC calls finish on macOS
- **THEN** the last `ActivityTransaction` drops and calls `xpc_transaction_end`

### Requirement: Actionable Login Items approval errors

On macOS, when `launchctl bootstrap` leaves no socket, `unixd-service` SHALL check `SMAppService` status for legacy plist agents and return `InstallError::ApprovalRequired` if the user turned off the item.

#### Scenario: Disabled LaunchAgent reports Login Items approval error

- **WHEN** `unixd_service::install` runs while the agent is disabled in macOS Login Items
- **THEN** it fails with `InstallError::ApprovalRequired` naming the agent label

### Requirement: Zero-downtime dual-slot socket handoff

`unixd-service` SHALL support installing into an alternate slot (`slot-a` / `slot-b`), atomically swapping the active symlink via `rename(2)`, draining the old slot until idle or `drain_timeout`, and retiring it.

#### Scenario: Upgrade drains in-flight work without dropping new connections

- **WHEN** `upgrade_handoff` swaps from `slot-a` to `slot-b` while a request is running on `slot-a`
- **THEN** the in-flight request completes on `slot-a`, new clients connect to `slot-b`, and `slot-a` unloads after draining
