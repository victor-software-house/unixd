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
        let _ = black_box(unixd::cache::default_root("size-probe"));
    }
    #[cfg(feature = "service")]
    {
        let svc = unixd::service::Service::new("size-probe", Protocol::new(1));
        let _ = black_box(svc.label());
    }
    #[cfg(feature = "secrets")]
    {
        let _ = black_box(unixd::SecretStore::<String>::new(
            unixd::SecretLimits::default(),
        ));
    }
    #[cfg(feature = "tokio")]
    {
        let async_client = unixd::AsyncRpcClient::new(&sock, Protocol::new(1));
        let _ = black_box(async_client);
    }
}
