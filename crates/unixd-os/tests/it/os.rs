use std::{
    env,
    fs::{self, File, Permissions},
    io::{Error as IoError, ErrorKind, Read as _},
    os::unix::{
        fs::{PermissionsExt as _, symlink},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rstest::rstest;
use tempfile::{Builder, TempDir};
use unixd_os::{
    activation::ActivationError,
    clock::{Clock, ManualClock},
    duration,
    hardening::{deny_debugger_attach, harden_process, raise_nofile_limit},
    identity::{PeerAuthError, PeerPolicy, authorize_peer, own_uid, peer_identity, peer_uid},
    lock::{InstanceLock, KeyLockGuard, LockError, wait_for_release, wait_for_socket_closed},
    memory,
    private::{PathError, ensure_private_dir, sync_file_barrier},
    process::{EnvPolicy, SpawnError, SpawnSpec, spawn_and_wait_ready},
    runtime::{MAX_SOCKET_PATH, RuntimeDir, RuntimeEnv, SocketKey},
    shutdown::Shutdown,
    socket::{
        SocketProbe, bind_private_socket, host_listen_backlog, probe_socket,
        verify_activated_socket,
    },
};

use crate::common::{create_dir_with_mode, write_bytes};

fn short_tempdir() -> TempDir {
    Builder::new().prefix("uxo-").tempdir_in("/tmp").unwrap()
}

#[test]
fn runtime_dir_falls_back_inside_sun_path_budget_and_lists_sockets() {
    let long_xdg = PathBuf::from(format!("/{}", "a".repeat(110)));
    let env = RuntimeEnv {
        xdg_runtime_dir: Some(long_xdg),
        tmpdir: PathBuf::from("/tmp"),
        euid: 501,
    };
    let dir = RuntimeDir::resolve("demo", &env);
    let key = SocketKey::builder()
        .part("profile", "work")
        .optional_part("extra", Some("v1"))
        .build();
    let sock = dir.socket_for(&key, "daemon.sock");
    assert!(
        sock.as_os_str().len() <= MAX_SOCKET_PATH,
        "socket path {} exceeded {MAX_SOCKET_PATH}",
        sock.display()
    );
    assert!(
        sock.to_str()
            .is_some_and(|text| text.starts_with("/tmp/demo-501-")),
        "unexpected fallback socket path: {}",
        sock.display()
    );

    // Part order does not change the digest, and length prefixing distinguishes
    // boundaries.
    let key_a = SocketKey::builder().part("a", "bc").part("d", "e").build();
    let key_b = SocketKey::builder().part("d", "e").part("a", "bc").build();
    let key_c = SocketKey::builder().part("ab", "c").part("d", "e").build();
    assert_eq!(key_a, key_b);
    assert_ne!(key_a, key_c);

    // Listing sockets finds only matching Unix sockets in sorted order.
    let tmp = short_tempdir();
    let rt_env = RuntimeEnv {
        xdg_runtime_dir: Some(tmp.path().to_path_buf()),
        tmpdir: PathBuf::from("/tmp"),
        euid: own_uid(),
    };
    let rt = RuntimeDir::resolve("app", &rt_env);
    ensure_private_dir(rt.path()).unwrap();
    let _l1 = bind_private_socket(&rt.socket("b-demo.sock")).unwrap();
    let _l2 = bind_private_socket(&rt.socket("a-demo.sock")).unwrap();
    write_bytes(&rt.path().join("not-a-socket-demo.sock"), b"nope");
    let listed = rt.list_sockets("demo.sock").unwrap();
    assert_eq!(
        listed,
        vec![rt.socket("a-demo.sock"), rt.socket("b-demo.sock")]
    );
}

#[test]
fn duration_parser_handles_compound_units_and_rejects_bad_input() {
    assert_eq!(duration::parse("0s").unwrap(), Duration::ZERO);
    assert_eq!(
        duration::parse("500ms").unwrap(),
        Duration::from_millis(500)
    );
    assert_eq!(duration::parse("1h30m").unwrap(), Duration::from_mins(90));
    assert_eq!(
        duration::parse("14d").unwrap(),
        Duration::from_hours(14 * 24)
    );
    assert_eq!(
        duration::parse("").unwrap_err().to_string(),
        "duration must not be empty"
    );
    assert_eq!(
        duration::parse("10").unwrap_err().to_string(),
        "duration value is missing a unit"
    );
    assert_eq!(
        duration::parse("10w").unwrap_err().to_string(),
        "unknown duration unit `w`; expected d, h, m, s, ms, us, or ns"
    );
    assert_eq!(
        duration::parse("99999999999999999999d")
            .unwrap_err()
            .to_string(),
        "duration number is out of range"
    );

    #[cfg(feature = "serde")]
    {
        #[derive(serde::Deserialize)]
        struct Cfg {
            #[serde(deserialize_with = "unixd_os::duration::deserialize")]
            idle: Duration,
        }
        let parsed: Cfg = serde_json::from_str(r#"{"idle":"15m"}"#).unwrap();
        assert_eq!(parsed.idle, Duration::from_mins(15));
    }
}

#[test]
fn bind_private_socket_sets_0600_backlog_and_verify_activated_rejects_open_modes() {
    assert!(host_listen_backlog() >= 128);
    let tmp = short_tempdir();
    let dir = tmp.path().join("run");
    ensure_private_dir(&dir).unwrap();
    let sock = dir.join("d.sock");
    assert_eq!(probe_socket(&sock).unwrap(), SocketProbe::Absent);

    let listener = bind_private_socket(&sock).unwrap();
    let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(probe_socket(&sock).unwrap(), SocketProbe::Live);
    verify_activated_socket(&listener).unwrap();

    // Widening socket permissions causes activated verification to fail.
    fs::set_permissions(&sock, Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        verify_activated_socket(&listener),
        Err(PathError::UnsafePath)
    ));
    fs::set_permissions(&sock, Permissions::from_mode(0o600)).unwrap();

    // Widening parent directory permissions also fails verification.
    fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        verify_activated_socket(&listener),
        Err(PathError::UnsafePath)
    ));

    drop(listener);
    assert_eq!(probe_socket(&sock).unwrap(), SocketProbe::Stale);

    // Peer UID on UnixStream pair matches own_uid.
    let (a, _b) = UnixStream::pair().unwrap();
    assert_eq!(peer_uid(&a).unwrap(), own_uid());

    // Symlinked listener socket fails bind check on ensure_private_dir.
    let link = tmp.path().join("link");
    symlink(&dir, &link).unwrap();
    assert!(matches!(
        ensure_private_dir(&link),
        Err(PathError::UnsafePath)
    ));

    // Confirm raw UnixListener with open permissions also fails.
    let raw_dir = tmp.path().join("open");
    create_dir_with_mode(&raw_dir, 0o755);
    let raw_listener = UnixListener::bind(raw_dir.join("raw.sock")).unwrap();
    assert!(matches!(
        verify_activated_socket(&raw_listener),
        Err(PathError::UnsafePath)
    ));
}

#[derive(Clone, Copy, Debug)]
enum ParentEntry {
    Directory,
    Symlink,
}

#[rstest]
#[case::world_readable(0o755, ParentEntry::Directory)]
#[case::group_readable(0o750, ParentEntry::Directory)]
#[case::symlink_parent(0o700, ParentEntry::Symlink)]
fn bind_private_socket_rejects_unsafe_parent_directories(
    #[case] mode: u32,
    #[case] entry: ParentEntry,
) {
    let tmp = short_tempdir();
    let target = tmp.path().join("target");
    create_dir_with_mode(&target, mode);
    let parent = match entry {
        ParentEntry::Directory => target,
        ParentEntry::Symlink => {
            let link = tmp.path().join("link");
            symlink(&target, &link).unwrap();
            link
        }
    };
    let err = bind_private_socket(&parent.join("d.sock")).unwrap_err();
    assert!(
        matches!(err, PathError::UnsafePath),
        "expected UnsafePath for mode {mode:#o} entry={entry:?}, got {err:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum InvalidSocketPath {
    FileParent,
    MissingParent,
    EmptyPath,
}

#[rstest]
#[case::file_parent(InvalidSocketPath::FileParent)]
#[case::missing_parent(InvalidSocketPath::MissingParent)]
#[case::empty_path(InvalidSocketPath::EmptyPath)]
fn bind_private_socket_rejects_invalid_paths(#[case] case: InvalidSocketPath) {
    let tmp = short_tempdir();
    let err = match case {
        InvalidSocketPath::FileParent => {
            let file_parent = tmp.path().join("not-a-dir");
            write_bytes(&file_parent, b"file");
            bind_private_socket(&file_parent.join("d.sock")).unwrap_err()
        }
        InvalidSocketPath::MissingParent => {
            bind_private_socket(&tmp.path().join("absent").join("d.sock")).unwrap_err()
        }
        InvalidSocketPath::EmptyPath => bind_private_socket(Path::new("")).unwrap_err(),
    };
    match case {
        InvalidSocketPath::FileParent => assert!(
            matches!(err, PathError::UnsafePath),
            "expected UnsafePath for {case:?}, got {err:?}"
        ),
        InvalidSocketPath::MissingParent => assert!(
            matches!(err, PathError::Io(ref io_err) if io_err.kind() == ErrorKind::NotFound),
            "expected NotFound Io error for {case:?}, got {err:?}"
        ),
        InvalidSocketPath::EmptyPath => assert!(
            matches!(err, PathError::Io(ref io_err) if io_err.kind() == ErrorKind::InvalidInput),
            "expected InvalidInput Io error for {case:?}, got {err:?}"
        ),
    }
}

#[test]
fn probe_socket_rejects_non_socket_and_propagates_io_errors() {
    let tmp = short_tempdir();
    let regular = tmp.path().join("regular");
    write_bytes(&regular, b"not-a-socket");

    assert!(matches!(probe_socket(&regular), Err(PathError::UnsafePath)));
    assert!(matches!(
        probe_socket(&regular.join("child.sock")),
        Err(PathError::Io(_))
    ));
}

#[test]
fn bind_private_socket_never_perturbs_concurrent_dir_creation() {
    let tmp = short_tempdir();
    let sock_dir = tmp.path().join("run");
    ensure_private_dir(&sock_dir).unwrap();
    let done = AtomicBool::new(false);

    thread::scope(|scope| {
        let binder = scope.spawn(|| {
            let mut count = 0_usize;
            while !done.load(Ordering::Relaxed) || count < 40 {
                let sock = sock_dir.join(format!("s-{count}.sock"));
                let listener = bind_private_socket(&sock).expect("bind private socket");
                let mode = fs::symlink_metadata(&sock)
                    .expect("stat bound socket")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);
                drop(listener);
                fs::remove_file(&sock).expect("remove socket");
                count += 1;
            }
        });

        for _ in 0..200 {
            let dir = short_tempdir();
            let mode = fs::symlink_metadata(dir.path())
                .expect("stat tempdir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode & 0o700,
                0o700,
                "concurrent tempdir lost owner rwx bits (mode {mode:#o})"
            );
            ensure_private_dir(&dir.path().join("child")).expect("create child inside tempdir");
        }

        done.store(true, Ordering::Relaxed);
        binder.join().expect("binder thread finished cleanly");
    });
}

#[test]
fn locks_enforce_exclusivity_and_wait_for_release_exits_cleanly() {
    let tmp = short_tempdir();
    let lock_path = tmp.path().join("daemon.lock");
    let held = InstanceLock::try_acquire(&lock_path).unwrap();
    assert!(matches!(
        InstanceLock::try_acquire(&lock_path),
        Err(LockError::AlreadyHeld)
    ));

    // Release from another thread; wait_for_release returns true promptly.
    let release_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        drop(held);
    });
    let released = wait_for_release(&lock_path, Instant::now() + Duration::from_secs(2)).unwrap();
    assert!(released);
    release_thread.join().unwrap();

    // KeyLockGuard deletes its file on Drop.
    let key_lock = tmp.path().join("k.lock");
    {
        let _guard = KeyLockGuard::lock_exclusive(&key_lock).unwrap();
        assert!(key_lock.exists());
        assert!(
            KeyLockGuard::try_lock_exclusive(&key_lock)
                .unwrap()
                .is_none()
        );
    }
    assert!(!key_lock.exists());
}

#[test]
fn spawn_and_wait_ready_handles_ready_early_exit_and_timeout() {
    // 1. Happy path prints ready.
    let ok_spec = SpawnSpec::new("/bin/sh", ["-c", "echo ready"])
        .env("UNIXD_OS_TEST", "1")
        .with_ready_timeout(Duration::from_secs(2));
    spawn_and_wait_ready(&ok_spec, None).unwrap();

    // 2. Early exit captures status and stderr and reaps the child.
    let fail_spec = SpawnSpec::new("/bin/sh", ["-c", "echo bad config >&2; exit 2"])
        .with_ready_timeout(Duration::from_secs(2));
    let err = spawn_and_wait_ready(&fail_spec, None).unwrap_err();
    let SpawnError::ExitedEarly {
        argv: _,
        status,
        stderr,
    } = err
    else {
        panic!("expected ExitedEarly, got {err:?}");
    };
    assert!(status.contains('2'), "status: {status}");
    assert_eq!(stderr, "bad config");

    // 3. Timeout kills and reaps a stuck child while preserving stderr.
    let slow_spec = SpawnSpec {
        env_policy: EnvPolicy::InheritRemoving(vec!["UNUSED_VAR".into()]),
        ..SpawnSpec::new("/bin/sh", ["-c", "echo starting >&2; sleep 10"])
            .with_ready_timeout(Duration::from_millis(120))
    };
    let err = spawn_and_wait_ready(&slow_spec, None).unwrap_err();
    let SpawnError::TimedOut { argv: _, stderr } = err else {
        panic!("expected TimedOut, got {err:?}");
    };
    assert_eq!(stderr, "starting");
}

#[test]
fn shutdown_raii_wakers_fire_without_deadlock_and_drop_cleanly() {
    let shutdown = Shutdown::new();
    let (mut rx, tx) = UnixStream::pair().unwrap();
    rx.set_nonblocking(true).unwrap();
    tx.set_nonblocking(true).unwrap();

    let dropped_guard = shutdown.register_callback(|| panic!("dropped guard must never fire"));
    drop(dropped_guard);

    let fired = Arc::new(AtomicBool::new(false));
    let fired_cb = Arc::clone(&fired);
    let shutdown_cb = shutdown.clone();
    let _cb_guard = shutdown.register_callback(move || {
        // Re-entering Shutdown inside callback must not deadlock.
        assert!(shutdown_cb.is_requested());
        fired_cb.store(true, Ordering::SeqCst);
    });
    let _pipe_guard = shutdown.register_pipe(tx);

    shutdown.request();
    assert!(fired.load(Ordering::SeqCst));
    let mut byte = [0_u8; 1];
    assert_eq!(rx.read(&mut byte).unwrap(), 1);
}

#[test]
fn clock_hardening_and_reclaim_work() {
    let clock = ManualClock::new(1_000);
    assert_eq!(clock.now_ms(), 1_000);
    clock.advance(Duration::from_secs(5));
    assert_eq!(clock.now_ms(), 6_000);
    assert!(raise_nofile_limit().unwrap() >= 256);
    harden_process().unwrap();
    deny_debugger_attach().unwrap();
    memory::reclaim();
}

#[test]
fn peer_identity_and_policy_authorization_verify_local_peers_and_reject_mismatches() {
    let tmp = short_tempdir();
    let sock = tmp.path().join("peer.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let _client = UnixStream::connect(&sock).unwrap();
    let (accepted, _) = listener.accept().unwrap();

    let identity = peer_identity(&accepted).unwrap();
    assert_eq!(identity.uid, own_uid());
    assert_eq!(identity.pid, Some(process::id()));
    let current_exe = env::current_exe().unwrap();
    let expected_exe = fs::canonicalize(&current_exe).unwrap_or(current_exe);
    let actual_exe = identity
        .executable_path
        .as_ref()
        .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone()));
    assert_eq!(actual_exe, Some(expected_exe));

    #[cfg(target_os = "macos")]
    assert!(identity.audit_token.is_some());

    authorize_peer(&accepted, &PeerPolicy::SameUid).unwrap();
    authorize_peer(&accepted, &PeerPolicy::Uid(own_uid())).unwrap();

    let uid_err = authorize_peer(&accepted, &PeerPolicy::Uid(u32::MAX - 1)).unwrap_err();
    assert!(matches!(uid_err, PeerAuthError::UidRejected));
    assert!(!uid_err.to_string().contains(&own_uid().to_string()));
}

#[rstest]
#[case::team_id("team_id")]
#[case::signing_id("signing_id")]
#[case::entitlement("entitlement")]
#[case::cdhash("cdhash")]
fn peer_signing_policy_rejects_unsigned_local_peer(#[case] policy_kind: &str) {
    let tmp = short_tempdir();
    let sock = tmp.path().join("peer-sign.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let _client = UnixStream::connect(&sock).unwrap();
    let (accepted, _) = listener.accept().unwrap();

    let signing_policy = match policy_kind {
        "team_id" => PeerPolicy::RequireTeamId("TEAM000000".to_owned()),
        "signing_id" => PeerPolicy::RequireSigningId {
            team_id: "TEAM000000".to_owned(),
            signing_id: "com.example.invalid".to_owned(),
        },
        "entitlement" => PeerPolicy::RequireEntitlement {
            team_id: "TEAM000000".to_owned(),
            entitlement: "com.apple.security.app-sandbox".to_owned(),
        },
        _ => PeerPolicy::RequireCdHash(vec![0_u8; 20]),
    };
    let err = authorize_peer(&accepted, &signing_policy).unwrap_err();
    #[cfg(target_os = "macos")]
    assert!(matches!(err, PeerAuthError::CodeSignatureRejected));
    #[cfg(not(target_os = "macos"))]
    assert!(matches!(err, PeerAuthError::UnsupportedPolicy));
    assert!(!err.to_string().contains(&process::id().to_string()));
}

#[test]
fn spawn_error_display_formats_stderr() {
    let argv = vec!["demo".to_owned(), "serve".to_owned()];
    let exited_bare = SpawnError::ExitedEarly {
        argv: argv.clone(),
        status: "exit status: 1".to_owned(),
        stderr: String::new(),
    };
    assert_eq!(
        exited_bare.to_string(),
        "`demo serve` exited before ready (exit status: 1)"
    );
    let exited_with_stderr = SpawnError::ExitedEarly {
        argv: argv.clone(),
        status: "exit status: 1".to_owned(),
        stderr: "bind failed".to_owned(),
    };
    assert_eq!(
        exited_with_stderr.to_string(),
        "`demo serve` exited before ready (exit status: 1): bind failed"
    );
    let timed_out_bare = SpawnError::TimedOut {
        argv: argv.clone(),
        stderr: String::new(),
    };
    assert_eq!(
        timed_out_bare.to_string(),
        "`demo serve` did not become ready in time"
    );
    let timed_out_with_stderr = SpawnError::TimedOut {
        argv,
        stderr: "waiting for socket".to_owned(),
    };
    assert_eq!(
        timed_out_with_stderr.to_string(),
        "`demo serve` did not become ready in time: waiting for socket"
    );
}

#[test]
fn sync_file_barrier_flushes_written_file() {
    use std::io::Write as _;

    let dir = short_tempdir();
    let path = dir.path().join("barrier.bin");
    let mut file = File::create(&path).unwrap();
    file.write_all(b"barrier payload").unwrap();
    sync_file_barrier(&file).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"barrier payload");
}

#[test]
fn wait_helpers_and_error_sources_cover_missing_and_open_paths() {
    use std::error::Error as _;

    let dir = short_tempdir();
    let priv_dir = dir.path().join("priv");
    ensure_private_dir(&priv_dir).unwrap();
    let missing_lock = priv_dir.join("missing.lock");
    assert!(wait_for_release(&missing_lock, Instant::now() + Duration::from_millis(50)).unwrap());

    let sock_path = priv_dir.join("wait.sock");
    let listener = bind_private_socket(&sock_path).unwrap();
    assert!(!wait_for_socket_closed(
        &sock_path,
        Instant::now() + Duration::from_millis(15)
    ));
    drop(listener);
    assert!(wait_for_socket_closed(
        &sock_path,
        Instant::now() + Duration::from_millis(50)
    ));

    let lock_io = LockError::Io(IoError::new(ErrorKind::PermissionDenied, "denied"));
    assert!(lock_io.source().is_some());
    let act_io = ActivationError::Io(IoError::new(ErrorKind::InvalidInput, "bad"));
    assert!(act_io.source().is_some());
}
