# unixd

A modular Rust workspace for local per-user background daemons and bounded on-disk caching on macOS and Linux.

No crate in the default dependency graph pulls in an async runtime or `signal-hook`.
Thin clients link only `unixd-os` and `unixd-protocol` (no server threads, no Tokio), while daemons opt into only the leaf crates they need through the `unixd` facade or by depending on leaves directly.

## Crates

| Crate | Role | Async runtime | Docs |
|:--|:--|:--|:--|
| [`unixd`](crates/unixd/README.md) | Facade plus sync `Mux`, `RpcServer`, `RpcClient`, `Connector`, `ReconnectingLink`, `SingleFlight` | None by default | [docs.rs](https://docs.rs/unixd) |
| [`unixd-os`](crates/unixd-os/README.md) | `RuntimeDir`, `SocketKey`, `Poller`, `PeerPolicy`, named activation, `ActivityTransaction`, private sockets and files, verified locks, `SpawnSpec`, hardening, `Clock`, `Shutdown`, `Duration` | None | [docs.rs](https://docs.rs/unixd-os) |
| [`unixd-protocol`](crates/unixd-protocol/README.md) | `ProtocolRange`, externally-tagged envelopes, `FrameCodec` (`Ndjson`, `LengthPrefixed`), 64 KiB `FrameStream`, `FrameBuffer`, `Limits` | None | [docs.rs](https://docs.rs/unixd-protocol) |
| [`unixd-cache`](crates/unixd-cache/README.md) | Bounded on-disk response cache with two freshness horizons and cross-process key locks | None | [docs.rs](https://docs.rs/unixd-cache) |
| [`unixd-service`](crates/unixd-service/README.md) | `launchd` and `systemd --user` named socket activation, `SMAppService` bundled agents, and dual-slot `upgrade_handoff` | None | [docs.rs](https://docs.rs/unixd-service) |
| [`unixd-secrets`](crates/unixd-secrets/README.md) | In-memory zeroized `SecretStore` with epoch fencing and core-dump hardening | None | [docs.rs](https://docs.rs/unixd-secrets) |
| [`unixd-mcp`](crates/unixd-mcp/README.md) | Streamable HTTP MCP over Unix sockets, shared loopback router with `Host`/`Origin`/bearer defenses, and stateless stdio bridge | None | [docs.rs](https://docs.rs/unixd-mcp) |
| [`unixd-tokio`](crates/unixd-tokio/README.md) | `Semaphore`-bounded `AsyncRpcServer`, native `AsyncRpcClient`, lock-safe `AsyncSingleFlight`, `AsyncFrameStream` | Tokio | [docs.rs](https://docs.rs/unixd-tokio) |

Dependency boundaries are enforced mechanically by `cargo-deny` `wrappers` and `mise run check:runtime-free`.

## Picking a profile

| Consumer shape | Cargo dependency | What it pulls |
|:--|:--|:--|
| Thin sync client | `unixd = { default-features = false, features = ["client"] }` | `unixd-os`, `unixd-protocol` (no server loops) |
| Persistent push session daemon | `unixd = { default-features = false, features = ["mux"] }` | Single-threaded `kqueue`/`epoll` `Mux`, `HubHandle`, `Connector`, `AutoStart`, `ReconnectingLink` |
| Sync one-shot RPC daemon | `unixd = { default-features = false, features = ["rpc"] }` | Bounded worker-pool `RpcServer`, `RpcClient`, `SingleFlight` |
| Async secret or broker daemon | `unixd = { default-features = false, features = ["tokio", "service", "secrets"] }` | `AsyncRpcServer`, `AsyncRpcClient`, `AsyncSingleFlight`, `launchd`/`systemd`, `SecretStore` |
| Single-daemon Streamable HTTP MCP tool or router | `unixd = { default-features = false, features = ["mcp"] }` | `unixd-mcp`, `unixd-secrets`, `unixd-os` (zero Tokio) |
| Direct CLI disk cache (no daemon) | `unixd-cache` | `unixd-os`, `sha2`, `serde`, `serde_json`, `tempfile` |

## Adding to a project

```sh
cargo add unixd
```

For a thin client with no server or signal dependencies:

```sh
cargo add unixd --no-default-features --features client
```

For an async socket-activated daemon with cache and service install:

```sh
cargo add unixd --no-default-features --features tokio,service,cache
```

## Documentation

- [`crates/unixd/README.md`](crates/unixd/README.md): facade overview, feature table, and minimal server example.
- [`docs/design/daemon-and-cache.md`](docs/design/daemon-and-cache.md): full architecture contract, wire envelopes, and invariants.
- [`docs/research/`](docs/research/): historical design benchmarks and measurements.

## Platform support

macOS on Apple Silicon and Linux.

## License

MIT.
