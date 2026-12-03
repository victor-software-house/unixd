# Native peer identity and process hardening

## Purpose

Define TOCTOU-free peer credential checks, macOS Security.framework code signing validation, and opt-in debugger attach denial in `unixd-os`.

## ADDED Requirements

### Requirement: Full kernel peer identity extraction

`unixd-os::identity` SHALL return `PeerIdentity` (`uid`, `gid`, `pid`, and platform-native metadata) for any accepted Unix stream socket.
On macOS it SHALL read `LOCAL_PEERTOKEN` (`audit_token_t`), `LOCAL_PEERPID`, and `proc_pidpath`.
On Linux it SHALL read `SO_PEERCRED`, optional `SO_PEERPIDFD`, and `/proc/<pid>/exe`.

#### Scenario: Connected local client resolves UID, GID, PID, and executable path

- **WHEN** a local process connects to a `unixd` Unix listener and `peer_identity(&stream)` runs
- **THEN** `PeerIdentity` reports the peer's effective UID, GID, PID, and canonical executable path

### Requirement: Policy-driven peer authorization with macOS code signing

`unixd-os::identity` SHALL evaluate `PeerPolicy` before reading any frame from a client socket.
On macOS, signing policies SHALL resolve the peer via `SecCodeCopyGuestWithAttributes` using `kSecGuestAttributeAudit` (from `LOCAL_PEERTOKEN`) and verify validity, Team ID, signing identifier, or CDHash via `SecCodeCheckValidity` and `SecCodeCopySigningInformation`.

#### Scenario: Peer failing Team ID policy is closed before reading

- **WHEN** a same-UID process with a different Team ID connects to a listener configured with `PeerPolicy::RequireTeamId`
- **THEN** the listener closes the socket with zero bytes read and zero bytes written

### Requirement: Opt-in macOS debugger attach protection

`unixd-os::hardening` SHALL expose `deny_debugger_attach()`, which calls `ptrace(PT_DENY_ATTACH, 0, 0, 0)` on macOS.
Only builds compiled with `cfg(debug_assertions)` or the opt-in `allow-debug` feature SHALL honor `UNIXD_ALLOW_DEBUG=1` as a bypass; release builds SHALL ignore it.
`harden_process()` SHALL keep `RLIMIT_CORE = 0` without calling `PT_DENY_ATTACH` implicitly.

#### Scenario: Debug bypass env var skips PT_DENY_ATTACH in debug builds only

- **WHEN** `UNIXD_ALLOW_DEBUG=1` is set and `deny_debugger_attach()` runs in a debug build on macOS
- **THEN** the call returns `Ok(())` without blocking a debugger, while a release build without `allow-debug` still applies `PT_DENY_ATTACH`
