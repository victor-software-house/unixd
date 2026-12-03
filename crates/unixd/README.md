# unixd

Zero-Tokio per-user Unix-socket daemon runtime supporting both persistent bidirectional NDJSON sessions and one-shot RPC, over either service-manager socket activation or hardened self-spawn.

## What it provides

- **Single-threaded `rustix::event::poll` multiplexer (`Mux`):** persistent bidirectional sessions, bounded per-client outbound queues, slow-client eviction, coalesced snapshot updates, idle exit with OS allocator reclamation, and signal drain (`SIGINT`/`SIGTERM`) with zero async runtime.
- **Unified startup (`ListenerSource`):** both service-manager stdin activation (`launchd` / `systemd --user`) and hardened self-spawn behind verified `(dev, ino)` `flock` locks, atomic `0600` socket creation, and readiness pipes.
- **Protocol handshake and client links (`Connector`, `ReconnectingLink`):** integer `Protocol(u32)` version check (`Hello` / `Welcome` / `Refused`), safe upgrade of older daemons without fighting newer ones, and zero-polling reconnecting links.
- **One-shot RPC and coalescing (`RpcServer`, `RpcClient`, `SingleFlight`):** bounded worker-pool RPC and synchronous `Mutex`/`Condvar` single-flight deduplication.
- **Opt-in features:** `service` (`launchd`/`systemd` unit install), `secrets` (zeroized `SecretStore` with `RLIMIT_CORE=0` / `PR_SET_DUMPABLE=0`), and `tokio` (async RPC server and async single-flight).

## Example

```rust,no_run
use std::sync::Arc;

use unixd::{
    Failure, Lifecycle, Limits, ListenerSource, Protocol, RpcHandler, RpcServer, Shutdown,
};

struct Echo;

#[derive(Debug)]
struct Never;

impl std::fmt::Display for Never {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never")
    }
}

impl Failure for Never {
    fn code(&self) -> &str {
        "never"
    }

    fn retryable(&self) -> bool {
        false
    }
}

impl RpcHandler for Echo {
    type Request = String;
    type Response = String;
    type Error = Never;

    fn handle(&self, request: String) -> Result<String, Never> {
        Ok(request)
    }
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let server = RpcServer::new(Arc::new(Echo), Protocol::new(1), Limits::default());
server.serve(
    ListenerSource::Activated,
    Lifecycle::default(),
    &Shutdown::new(),
)?;
# Ok(())
# }
```

## Features

- `default`: zero async runtime; includes `Mux`, `ListenerSource`, `Connector`, `ReconnectingLink`, `RpcServer`, `RpcClient`, and `SingleFlight`.
- `service`: `launchd` and `systemd --user` unit installation and removal.
- `secrets`: in-memory zeroized `SecretStore` with core-dump hardening.
- `tokio`: optional async RPC server and `AsyncSingleFlight`.

## Documentation

API reference on [docs.rs](https://docs.rs/unixd).

## License

MIT.
