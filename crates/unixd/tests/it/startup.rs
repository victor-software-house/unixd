//! Managed socket binding, atomic permissions, stale socket cleanup,
//! verified instance locks, and child-process `AutoStart` convergence.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{env, fmt, fs, thread};

use unixd::{
    AutoStart, ConnectError, ConnectOutcome, Connector, Failure, Lifecycle, Limits, ListenerSource,
    Protocol, ReadyNotify, RpcClient, RpcHandler, RpcServer, Shutdown, StartupError,
};

const CHILD_SOCKET_ENV: &str = "UNIXD_TEST_MANAGED_DIR";

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxs-")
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
    let run_dir = dir.path().join("run");
    let bound = ListenerSource::Managed {
        dir: run_dir.clone(),
        socket_name: "daemon.sock".to_owned(),
        detach: false,
        ready_notify: ReadyNotify::None,
    }
    .bind()
    .unwrap();

    let sock_path = bound.owned_socket().unwrap().to_path_buf();
    let dir_mode = fs::symlink_metadata(&run_dir).unwrap().permissions().mode() & 0o777;
    let sock_mode = fs::symlink_metadata(&sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    let second = ListenerSource::Managed {
        dir: run_dir.clone(),
        socket_name: "daemon.sock".to_owned(),
        detach: false,
        ready_notify: ReadyNotify::None,
    }
    .bind();
    assert!(matches!(second, Err(StartupError::AlreadyRunning)));

    drop(bound);
    assert!(!sock_path.exists());

    // Orphaned stale socket is cleaned up safely under daemon.lock.
    let stale = UnixListener::bind(&sock_path).unwrap();
    drop(stale);
    assert!(sock_path.exists());
    let rebound = ListenerSource::Managed {
        dir: run_dir,
        socket_name: "daemon.sock".to_owned(),
        detach: false,
        ready_notify: ReadyNotify::None,
    }
    .bind()
    .unwrap();
    assert!(sock_path.exists());
    drop(rebound);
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
        ready_notify: ReadyNotify::None,
    }
    .bind();
    assert!(
        matches!(result, Err(StartupError::UnsafePath)),
        "expected UnsafePath for symlinked runtime dir, got {result:?}"
    );
}

#[test]
fn auto_start_converges_concurrent_clients_on_one_daemon() {
    if let Some(dir) = env::var_os(CHILD_SOCKET_ENV) {
        let dir = PathBuf::from(dir);
        let server = RpcServer::new(Echo, Protocol::new(1), Limits::default());
        server
            .serve(
                ListenerSource::Managed {
                    dir,
                    socket_name: "auto.sock".to_owned(),
                    detach: false,
                    ready_notify: ReadyNotify::Stdout,
                },
                Lifecycle {
                    idle_timeout: Duration::from_millis(400),
                    drain_timeout: Duration::from_secs(1),
                    reclaim_on_idle: false,
                    reclaim_on_pressure: false,
                },
                &Shutdown::new(),
            )
            .unwrap();
        return;
    }

    let dir = short_tempdir();
    let run_dir = dir.path().join("auto");
    let sock = run_dir.join("auto.sock");
    let exe = env::current_exe().unwrap();
    let auto = AutoStart::new(
        &exe,
        [
            "--exact",
            "startup::auto_start_converges_concurrent_clients_on_one_daemon",
            "--nocapture",
        ],
    )
    .env(CHILD_SOCKET_ENV, run_dir.as_os_str())
    .with_runtime_dir(&run_dir)
    .with_ready_timeout(Duration::from_secs(5));

    let mut handles = Vec::new();
    for i in 0..4 {
        let s = sock.clone();
        let a = auto.clone();
        handles.push(thread::spawn(move || {
            let client = RpcClient::new(&s, Protocol::new(1))
                .with_deadline(Duration::from_secs(8))
                .with_auto_start(a);
            let reply: String = client.call(&format!("req-{i}")).unwrap();
            assert_eq!(reply, format!("echo:req-{i}"));
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while sock.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(30));
    }
    assert!(!sock.exists());

    assert!(matches!(
        Connector::new(&sock, Protocol::new(1))
            .connect::<String, u64>(&"x".to_owned(), |_, _| false),
        Err(ConnectError::Unavailable)
    ));
    let _ = ConnectOutcome::<u64>::Rejected {
        code: String::new(),
        message: String::new(),
    };
}

#[test]
fn named_activation_source_reports_not_activated_outside_service_manager() {
    let single = ListenerSource::activated_named("rpc").bind();
    assert!(
        matches!(single, Err(StartupError::NotActivated)),
        "expected NotActivated for ActivatedNamed, got {single:?}"
    );
    let set = ListenerSource::bind_named_set(&["rpc", "mcp"]);
    assert!(
        matches!(set, Err(StartupError::NotActivated)),
        "expected NotActivated for bind_named_set, got {set:?}"
    );
}
