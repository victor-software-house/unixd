# unixd

Per-user Unix-socket daemon runtime for macOS and Linux, with zero async runtime required by default.

A single `rustix::event::poll` thread multiplexes the listening socket, wakeups, `SIGINT`/`SIGTERM`, and connected clients over capped newline-delimited JSON.
Every accepted peer is checked for the same effective UID before any byte is read.

## Capabilities

- **Persistent sessions (`Mux`, `HubHandle`, `ReconnectingLink`):** long-lived bidirectional connections with an integer `Protocol(u32)` handshake, bounded per-client outbound queues, coalesced updates, slow-client eviction, and zero-polling reconnects.
- **One-shot RPC (`RpcServer`, `RpcClient`, `SingleFlight`):** bounded worker-pool request handling paired with synchronous single-flight deduplication.
- **Unified startup (`ListenerSource`, `Connector`, `AutoStart`):** service-manager socket activation via `launchd` or `systemd --user`, or hardened on-demand self-spawn behind verified `flock` locks (`start.lock` and `daemon.lock`) and atomic `0600` socket creation.
- **Idle hygiene:** configurable idle exit, bounded shutdown drain, and OS allocator trim when active work drops to zero.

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

| Feature | Adds | Pulls |
|:--|:--|:--|
| (default) | `Mux`, `ListenerSource`, `RpcServer`, `RpcClient`, `SingleFlight`, `Connector`, `AutoStart`, `ReconnectingLink` | `memchr`, `rustix`, `serde`, `serde_json`, `signal-hook` |
| `service` | `launchd` and `systemd --user` unit installation and removal | `plist` (macOS), `indoc` (Linux) |
| `secrets` | In-memory zeroized `SecretStore` with core-dump hardening (`RLIMIT_CORE=0`, `PR_SET_DUMPABLE=0`) | `secrecy` |
| `tokio` | `AsyncRpcHandler`, `serve_async`, and `AsyncSingleFlight` | `tokio`, `tokio-util` |

## Documentation

API reference on [docs.rs](https://docs.rs/unixd).

## License

MIT.
