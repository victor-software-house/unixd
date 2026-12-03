# unixd

Two independent Rust libraries for local per-user background daemons and bounded on-disk caching on macOS and Linux.

Neither crate pulls in an async runtime by default.
A CLI can use `unixd-cache` directly with no daemon, a daemon can use `unixd` with no disk cache, or both can share the same cache root so daemon and direct calls return identical results.

## Crates

| Crate | Role | Async runtime | Docs |
|:--|:--|:--|:--|
| [`unixd`](crates/unixd/README.md) | Per-user Unix-socket daemon runtime | None by default | [docs.rs](https://docs.rs/unixd) |
| [`unixd-cache`](crates/unixd-cache/README.md) | Bounded on-disk response cache | None | [docs.rs](https://docs.rs/unixd-cache) |

The two crates version independently because `unixd` does not depend on `unixd-cache` at runtime.

## `unixd`

A single `rustix::event::poll` thread multiplexes the listening socket, wakeups, `SIGINT`/`SIGTERM`, and connected clients over capped newline-delimited JSON.
Every accepted peer is verified against the same effective UID before any byte is read.

- **Persistent sessions (`Mux`, `HubHandle`, `ReconnectingLink`):** long-lived bidirectional connections with an integer `Protocol(u32)` handshake, bounded outbound queues, coalesced updates, slow-client eviction, and zero-polling reconnects.
- **One-shot RPC (`RpcServer`, `RpcClient`, `SingleFlight`):** bounded worker-pool request handling paired with synchronous single-flight deduplication.
- **Two startup modes (`ListenerSource`, `Connector`, `AutoStart`):** service-manager socket activation via [launchd][launchd] or [`systemd --user`][systemd], or hardened on-demand self-spawn behind verified `flock` locks (`start.lock` and `daemon.lock`) and atomic `0600` socket creation.
- **Idle hygiene:** configurable idle exit, bounded shutdown drain, and OS allocator trim when active work drops to zero.

### Features

| Feature | Adds | Pulls |
|:--|:--|:--|
| (default) | `Mux`, `ListenerSource`, `RpcServer`, `RpcClient`, `SingleFlight`, `Connector`, `AutoStart`, `ReconnectingLink` | `memchr`, `rustix`, `serde`, `serde_json`, `signal-hook` |
| `service` | `launchd` and `systemd --user` unit installation and removal | `plist` (macOS), `indoc` (Linux) |
| `secrets` | In-memory zeroized `SecretStore` with core-dump hardening (`RLIMIT_CORE=0`, `PR_SET_DUMPABLE=0`) | `secrecy` |
| `tokio` | `AsyncRpcHandler`, `serve_async`, and `AsyncSingleFlight` | `tokio`, `tokio-util` |

## `unixd-cache`

A synchronous, filesystem-backed cache built for CLIs and local daemons that share one store safely across processes.

- **Two freshness horizons:** serve fresh entries without hitting upstream, and serve stale entries only when upstream fails with a transient error (timeout, network error, HTTP `429`, or HTTP `5xx`).
- **Cross-process locking:** per-key exclusive file locks prevent stampedes across separate processes, and a maintenance lock isolates `prune` and `clear`.
- **Crash-safe private storage:** atomic rename writes with `0600` files inside `0700` `O_NOFOLLOW` directories, `CACHEDIR.TAG`, and bounded size/age LRU pruning.
- **Zero-dependency duration config:** parses compact duration strings (`30d`, `24h`, `10m`, `0s`) directly in `Limits`.

## Adding to a project

```sh
cargo add unixd
cargo add unixd-cache
```

Enable optional daemon capabilities only when needed:

```sh
cargo add unixd --features service,secrets
```

## Documentation

- [`crates/unixd/README.md`](crates/unixd/README.md): daemon API overview and minimal RPC server example.
- [`crates/unixd-cache/README.md`](crates/unixd-cache/README.md): cache API overview and lookup/store example.
- [`docs/design/daemon-and-cache.md`](docs/design/daemon-and-cache.md): full architecture contract, wire protocol, and invariants.
- [`docs/research/`](docs/research/): historical design benchmarks and measurements.

## Platform support

macOS on Apple Silicon and Linux.

## License

MIT.

[launchd]: https://keith.github.io/xcode-man-pages/launchd.plist.5.html
[systemd]: https://www.freedesktop.org/software/systemd/man/latest/systemd.socket.html
