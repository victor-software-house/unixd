## ADDED Requirements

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
