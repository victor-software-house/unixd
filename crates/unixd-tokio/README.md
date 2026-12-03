# unixd-tokio

Tokio async RPC server, native async RPC client, lock-safe async single-flight deduplication, and async framed Unix streams over `unixd-os` and `unixd-protocol`.

## Capabilities

- **Bounded async RPC server (`AsyncRpcServer`):** accepts `unixd_os::shutdown::Shutdown`, negotiates `ProtocolRange`, caps concurrent handlers with a `tokio::sync::Semaphore`, drains under `Lifecycle::drain_timeout`, and reclaims heap pages on idle.
- **Native async RPC client (`AsyncRpcClient`):** non-blocking Tokio `UnixStream` one-shot RPC with peer-UID validation, single total deadline, and optional hardened `SpawnSpec` auto-start without wrapping sync calls in `spawn_blocking`.
- **Lock-safe `AsyncSingleFlight`:** evaluates caller work outside the internal map mutex and cleans up on drop/panic via `DropGuard`.
- **Async framing (`AsyncFrameStream`):** supports any `unixd_protocol::FrameCodec` (`NdjsonCodec` and `LengthPrefixedCodec`).

## Example

```rust,no_run
use std::os::unix::net::UnixListener;

use unixd_os::shutdown::Shutdown;
use unixd_protocol::{Failure, Lifecycle, Limits, Protocol};
use unixd_tokio::{AsyncRpcHandler, AsyncRpcServer};

struct Echo;

#[derive(Debug)]
struct Never;

impl std::fmt::Display for Never {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never")
    }
}

impl Failure for Never {
    fn code(&self) -> &str { "never" }
    fn retryable(&self) -> bool { false }
}

impl AsyncRpcHandler for Echo {
    type Request = String;
    type Response = String;
    type Error = Never;

    async fn handle(&self, req: String) -> Result<String, Never> {
        Ok(req)
    }
}

# async fn run(listener: UnixListener) -> Result<(), std::io::Error> {
let server = AsyncRpcServer::new(Echo, Protocol::new(1), Limits::default());
server.serve_std(listener, Lifecycle::default(), &Shutdown::new()).await
# }
```

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-tokio).

## License

MIT.
