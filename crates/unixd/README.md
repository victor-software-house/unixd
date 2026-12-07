# unixd

Per-user Unix-socket daemon runtime and workspace facade for macOS and Linux, with zero async runtime required by default.

A single native kernel `Poller` thread (`kqueue(2)` on macOS, `epoll(7)` on Linux) multiplexes the listening socket, wakeups, `SIGINT`/`SIGTERM`, and connected clients over capped frames.
Every accepted peer is checked against the configured `PeerPolicy` before any byte is read.

## Capabilities

- **Persistent sessions (`mux`):** single-threaded `kqueue`/`epoll` `Mux`, lock-safe `HubHandle` with slot-keyed coalescing, `ProtocolRange` negotiation, structured `Refusal`, buffered 64 KiB `SessionClient`, hardened `AutoStart`, and owned `ReconnectingLink`.
- **One-shot RPC (`rpc`):** backpressure-bounded `RpcServer`, blocking `RpcClient`, and `DropGuard`-backed `SingleFlight`.
- **Thin clients (`client`):** `Connector`, `AutoStart`, `SessionClient`, `ReconnectingLink`, and `RpcClient` with zero server code.
- **Composable leaves (`service`, `secrets`, `cache`, `tokio`):** opt-in `launchd`/`systemd` unit install with `env`, epoch-fenced zeroized `SecretStore`, bounded on-disk `unixd-cache`, and `Semaphore`-bounded `unixd-tokio` async RPC.

## Example

```rust,no_run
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

let server = RpcServer::new(Echo, Protocol::new(1), Limits::default());
server.serve(
    ListenerSource::activated_named("Listener"),
    Lifecycle::default(),
    &Shutdown::new(),
)?;
# Ok::<(), unixd::StartupError>(())
```

## Features

| Feature | Adds | Pulls |
|:--|:--|:--|
| `client` | `Connector`, `AutoStart`, `SessionClient`, `ReconnectingLink`, `RpcClient` | `unixd-os`, `unixd-protocol` |
| `mux` (default) | `Mux`, `HubHandle`, `SessionHandler`, `ListenerSource` | `client` (`unixd-os::events::Poller`) |
| `rpc` (default) | `RpcServer`, `RpcHandler`, `SingleFlight`, `ListenerSource` | `client` (`unixd-os::events::Poller`) |
| `service` | `launchd` and `systemd --user` units with `env` and verified stdin activation | `unixd-service` (`plist` / `indoc`) |
| `secrets` | Epoch-fenced zeroized `SecretStore` with core-dump hardening | `unixd-secrets` (`secrecy`) |
| `cache` | Bounded on-disk stale-if-error response cache | `unixd-cache` (`sha2`, `tempfile`) |
| `tokio` | `Semaphore`-bounded `AsyncRpcServer`, native `AsyncRpcClient`, `AsyncSingleFlight` | `unixd-tokio` (`tokio`, `tokio-util`) |
| `tracing` | Structured `<component>.<op>.<state>` events | `tracing` |

## Documentation

API reference on [docs.rs](https://docs.rs/unixd).

## License

MIT.
