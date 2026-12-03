//! Managed socket binding, atomic permissions, stale socket cleanup,
//! verified instance locks, and child-process `AutoStart` convergence.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fmt, fs, thread};

use unixd::{
    AutoStart, ConnectOutcome, Connector, Failure, Lifecycle, Limits, ListenerSource, Protocol,
    RpcClient, RpcHandler, RpcServer, Shutdown, StartupError,
};

const CHILD_SOCKET_ENV: &str = "UNIXD_TEST_MANAGED_DIR";

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxd-")
        .tempdir_in("/tmp")
        .unwrap()
}

struct Echo;

#[derive(Debug)]
struct Never;

impl fmt::Display for Never {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("never")
    }
}

impl Failure for Never {
    fn code(&self) -> &'static str {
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
        Ok(format!("echo:{request}"))
    }
}

#[test]
fn managed_socket_creates_private_dir_atomic_mode_and_prevents_second_instance() {
    let dir = short_tempdir();
    let runtime = dir.path().join("run");
    let bound = ListenerSource::Managed {
        dir: runtime.clone(),
        socket_name: "d.sock".to_owned(),
        detach: false,
        notify_ready: false,
    }
    .bind()
    .unwrap();

    let dir_mode = fs::metadata(&runtime).unwrap().permissions().mode() & 0o777;
    let sock_mode = fs::metadata(runtime.join("d.sock"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    let second = ListenerSource::Managed {
        dir: runtime.clone(),
        socket_name: "d.sock".to_owned(),
        detach: false,
        notify_ready: false,
    }
    .bind();
    assert!(matches!(second, Err(StartupError::AlreadyRunning)));

    drop(bound);
    assert!(
        !runtime.join("d.sock").exists(),
        "managed socket must be unlinked on clean drop"
    );
}

#[test]
fn managed_startup_removes_stale_socket_only_after_connection_refused() {
    let dir = short_tempdir();
    let runtime = dir.path().join("stale");
    fs::create_dir(&runtime).unwrap();
    let sock_path = runtime.join("d.sock");
    let orphan = UnixListener::bind(&sock_path).unwrap();
    drop(orphan);
    assert!(sock_path.exists());

    let bound = ListenerSource::Managed {
        dir: runtime,
        socket_name: "d.sock".to_owned(),
        detach: false,
        notify_ready: false,
    }
    .bind()
    .unwrap();
    assert!(sock_path.exists());
    drop(bound);
    assert!(!sock_path.exists());
}

#[test]
fn managed_startup_refuses_symlinked_runtime_dir() {
    let dir = short_tempdir();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = dir.path().join("link");
    symlink(&real, &link).unwrap();

    let result = ListenerSource::Managed {
        dir: link,
        socket_name: "d.sock".to_owned(),
        detach: false,
        notify_ready: false,
    }
    .bind();
    assert!(
        matches!(result, Err(StartupError::UnsafePath)),
        "expected UnsafePath for symlinked runtime dir, got {result:?}"
    );
}

/// Helper test that doubles as the spawned managed daemon when
/// `UNIXD_TEST_MANAGED_DIR` is set. Proves concurrent `AutoStart` clients
/// converge on one daemon behind `start.lock`.
#[test]
fn auto_start_converges_concurrent_clients_on_one_daemon() {
    if let Some(dir) = env::var_os(CHILD_SOCKET_ENV) {
        let dir = PathBuf::from(dir);
        let server = RpcServer::new(Arc::new(Echo), Protocol::new(1), Limits::default());
        server
            .serve(
                ListenerSource::Managed {
                    dir,
                    socket_name: "echo.sock".to_owned(),
                    detach: true,
                    notify_ready: true,
                },
                Lifecycle {
                    idle_timeout: Duration::from_millis(300),
                    drain_timeout: Duration::from_secs(1),
                    reclaim_on_idle: false,
                },
                &Shutdown::new(),
            )
            .unwrap();
        return;
    }

    let dir = short_tempdir();
    let runtime = dir.path().join("auto");
    let sock = runtime.join("echo.sock");
    let exe = env::current_exe().unwrap();

    // Pass runtime dir through environment via a small wrapper command? Instead
    // run our own test binary with `--exact` and `UNIXD_TEST_MANAGED_DIR` via
    // `/usr/bin/env`!
    let auto = AutoStart::new(
        "/usr/bin/env",
        [
            format!("{CHILD_SOCKET_ENV}={}", runtime.display()),
            exe.to_string_lossy().into_owned(),
            "--exact".to_owned(),
            "startup::auto_start_converges_concurrent_clients_on_one_daemon".to_owned(),
            "--nocapture".to_owned(),
        ],
    )
    .with_ready_timeout(Duration::from_secs(5));

    let client = RpcClient::new(&sock, Protocol::new(1))
        .with_deadline(Duration::from_secs(5))
        .with_auto_start(auto);

    let handles: Vec<_> = (0..4)
        .map(|i| {
            let client = client.clone();
            thread::spawn(move || {
                let msg = format!("req-{i}");
                let reply: String = client.call(&msg).unwrap();
                assert_eq!(reply, format!("echo:req-{i}"));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    // Wait for the managed daemon's short idle timeout to exit and unlink the
    // socket.
    let deadline = Instant::now() + Duration::from_secs(3);
    while sock.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !sock.exists(),
        "managed daemon should exit idle and unlink socket"
    );
    let _ = Connector::new(&sock, Protocol::new(1)).connect::<(), ()>(&(), |_, _| false);
    assert!(matches!(
        Connector::new(&sock, Protocol::new(1)).connect::<(), ()>(&(), |_, _| false),
        Err(_) | Ok(ConnectOutcome::Refused)
    ));
}
