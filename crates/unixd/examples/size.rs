//! Minimal release-size probe exercising each `unixd` feature tier so LTO
//! keeps what the tier adds for `check:size`.

use std::hint::black_box;

use unixd::{Protocol, RpcClient, RuntimeDir, SocketKey};

fn main() {
    let dir = RuntimeDir::from_process("size-probe");
    let key = SocketKey::builder().part("tier", "client").build();
    let sock = dir.socket_for(&key, "d.sock");
    let client = RpcClient::new(&sock, Protocol::new(1));
    let _ = black_box(client.call::<String, String>(&String::from("ping")));

    #[cfg(feature = "cache")]
    {
        use unixd::cache::{Cache, Key, KeyBuilder, Limits, default_root};

        if let Some(root) = default_root("size-probe")
            && let Ok(cache) = Cache::open(&root, 1, Limits::default())
            && let Ok(key) = Key::builder("probe").part("k", "v").map(KeyBuilder::build)
        {
            let _ = black_box(cache.lookup_blob(&key));
            #[cfg(feature = "cache-lz4")]
            {
                use std::time::Duration;

                use unixd::cache::{BlobOptions, Compression, Policy};

                if let Ok(lock) = cache.lock(&key) {
                    let opts = BlobOptions::new().with_compression(Compression::Auto);
                    let _ = black_box(lock.store_bytes(
                        b"probe payload",
                        Policy::new(Duration::from_mins(1), Duration::from_mins(5)),
                        opts,
                    ));
                }
            }
        }
    }
    #[cfg(feature = "service")]
    {
        use unixd::service::Service;

        let svc = Service::new("size-probe", Protocol::new(1));
        let _ = black_box(svc.label());
    }
    #[cfg(feature = "secrets")]
    {
        use unixd::{SecretLimits, SecretStore};

        let _ = black_box(SecretStore::<String>::new(SecretLimits::default()));
    }
    #[cfg(feature = "mcp")]
    {
        use std::io;

        use unixd::mcp::{BridgeConfig, HttpLimits, run_stdio_bridge};

        let cfg = BridgeConfig::new(&sock).with_limits(HttpLimits::default());
        let _ = black_box(run_stdio_bridge(&cfg, io::empty(), io::sink()));
    }
    #[cfg(feature = "tokio")]
    {
        use unixd::AsyncRpcClient;

        let async_client = AsyncRpcClient::new(&sock, Protocol::new(1));
        let _ = black_box(async_client);
    }
}
