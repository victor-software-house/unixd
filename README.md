# unixd

Two Rust library crates for per-user background daemons and bounded on-disk caching, with zero async runtime required by default.

| Crate | Owns | Default async runtime | Optional features |
|:--|:--|:--|:--|
| `unixd` | Single-threaded `rustix::event::poll` multiplexer, persistent bidirectional NDJSON sessions, one-shot RPC, synchronous `SingleFlight`, peer-UID auth, capped framing, socket activation and hardened self-spawn, `Connector`, `ReconnectingLink`, allocator trim | None | `service`, `secrets`, `tokio` |
| `unixd-cache` | Freshness horizons, stale-if-error matrix, cross-process per-key locks, atomic writes, `O_NOFOLLOW` safety, bounded LRU/size/age prune | None | None |

Read [`docs/design/daemon-and-cache.md`](docs/design/daemon-and-cache.md) for the full contract and [`docs/research/`](docs/research/) for historical measurements.

## Scope

macOS on Apple Silicon and Linux.
`unixd` supports both service-manager socket activation ([launchd][launchd] on macOS, [`systemd --user`][systemd] on Linux, with unit install behind the `service` feature) and hardened on-demand self-spawn behind verified kernel `flock` locks (`start.lock` and `daemon.lock`).

## License

MIT.

[launchd]: https://keith.github.io/xcode-man-pages/launchd.plist.5.html
[systemd]: https://www.freedesktop.org/software/systemd/man/latest/systemd.socket.html
