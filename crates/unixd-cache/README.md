# unixd-cache

Bounded, synchronous on-disk response cache for macOS and Linux CLIs and local daemons.

`unixd-cache` requires no async runtime and no background process.
Separate processes share one cache root safely through per-key file locks and atomic writes.

## Capabilities

- **Two freshness horizons:** serve fresh entries directly, and serve stale entries only when upstream fails with a transient error (timeout, network error, HTTP `429`, or HTTP `5xx`).
- **Cross-process locking:** per-key exclusive file locks prevent concurrent stampedes across processes, and a maintenance lock isolates `prune` and `clear`.
- **Crash-safe private storage:** atomic rename writes with `0600` files inside `0700` `O_NOFOLLOW` directories, `CACHEDIR.TAG`, and bounded size/age LRU pruning.
- **Zero-dependency duration config:** parses compact duration strings (`30d`, `24h`, `10m`, `0s`) directly in `Limits`.

## Example

```rust,no_run
use std::time::Duration;

use unixd_cache::{Cache, Key, Limits, Lookup, Policy};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let root = unixd_cache::default_root("my-cli").ok_or("no cache root")?;
let cache = Cache::open(root, 1, Limits::default())?;
let key = Key::builder("search").part("query", "rust")?.build();

let lock = cache.lock(&key)?;
if let Lookup::Miss = lock.lookup::<String>()? {
    lock.store(
        &String::from("result"),
        Policy::new(Duration::from_secs(60), Duration::from_secs(3600)),
    )?;
}
# Ok(())
# }
```

## Features

None.
`unixd-cache` is synchronous and pulls in no async runtime.

## Documentation

API reference on [docs.rs](https://docs.rs/unixd-cache).

## License

MIT.
