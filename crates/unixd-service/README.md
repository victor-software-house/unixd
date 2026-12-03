# unixd-service

Service-manager unit installation (`launchd` on macOS, `systemd --user` on Linux) and verified stdin socket activation, with zero async runtime.

## Capabilities

- **Idempotent unit installation (`install`, `uninstall`):** writes `launchd` `LaunchAgent` plists or `systemd --user` `.socket`/`.service` pairs carrying the protocol version in their label and socket path.
- **Explicit environment and working directory (`InstallOptions`):** passes `EnvironmentVariables` (macOS) or `Environment=` (Linux), `WorkingDirectory`, and stdout/stderr log paths directly in the unit without `/usr/bin/env` wrappers.
- **Verified stdin adoption (`adopt_activated_listener`):** moves to `/`, lifts `RLIMIT_NOFILE`, adopts stdin safely, and verifies `0600` socket / `0700` user-owned directory permissions.

## Example

```rust,no_run
use std::path::Path;

use unixd_protocol::Protocol;
use unixd_service::{InstallOptions, Service};

let service = Service::new("my-daemon", Protocol::new(1));
let options = InstallOptions::new().env("PATH", "/usr/local/bin:/usr/bin");
unixd_service::install(&service, Path::new("/usr/local/bin/my-daemon"), &[], &options)?;
# Ok::<(), unixd_service::InstallError>(())
```

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-service).

## License

MIT.
