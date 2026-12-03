# unixd-cache

Bounded, synchronous on-disk response cache with two freshness horizons, cross-process per-key locks, atomic writes, and symlink-safe private storage.

## What it provides

- Fresh and stale-if-error horizons per entry with explicit [`Policy`] provenance.
- Fixed transient failure matrix (`Failure::serves_stale`): timeout, network error, HTTP `429`, and HTTP `5xx`.
- Cross-process per-key exclusive locks (`Cache::lock` -> `KeyLock`) plus maintenance lock for `prune` and `clear`.
- Atomic crash-safe writes (`0600` files in `0700` `O_NOFOLLOW` directories with `CACHEDIR.TAG`).
- Human-friendly duration config deserialization (`30d`, `24h`, `10m`, `0s`) with zero extra dependencies and zero async runtime.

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
