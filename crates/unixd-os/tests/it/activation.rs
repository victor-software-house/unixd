//! Named socket activation, activity transactions, and stale-binary detection.

use std::path::Path;
use std::{env, process};

use unixd_os::activation::{ActivationError, activate_named_sockets};
use unixd_os::activity::ActivityTransaction;
use unixd_os::identity::{BinaryStatus, check_process_binary};

#[test]
fn activity_transaction_balances_active_count_on_drop() {
    let base = ActivityTransaction::active_count();
    {
        let first = ActivityTransaction::begin();
        assert!(ActivityTransaction::active_count() > base);
        let second = ActivityTransaction::begin();
        assert!(ActivityTransaction::active_count() >= base + 2);
        drop(first);
        assert!(ActivityTransaction::active_count() > base);
        drop(second);
    }
    assert_eq!(ActivityTransaction::active_count(), base);
}

#[test]
fn check_process_binary_reports_current_stale_and_unknown() {
    let self_pid = process::id();
    let self_exe = env::current_exe().unwrap();
    assert_eq!(
        check_process_binary(self_pid, Some(&self_exe)),
        BinaryStatus::Current
    );
    assert_eq!(check_process_binary(self_pid, None), BinaryStatus::Current);

    let mismatch = check_process_binary(self_pid, Some(Path::new("/bin/sh")));
    assert!(
        matches!(mismatch, BinaryStatus::Stale { reason: _ }),
        "expected Stale for mismatched expected path, got {mismatch:?}"
    );

    assert_eq!(check_process_binary(u32::MAX, None), BinaryStatus::Unknown);
}

#[test]
fn activate_named_sockets_handles_empty_and_non_activated_process() {
    assert!(activate_named_sockets(&[]).unwrap().is_empty());
    let err = activate_named_sockets(&["rpc"]).unwrap_err();
    assert!(
        matches!(err, ActivationError::NotActivated),
        "expected NotActivated outside service manager, got {err:?}"
    );
}

#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "child process sets LISTEN_PID to its own PID before calling activate_named_sockets"
)]
fn run_linux_named_activation_child() {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;

    // SAFETY: single-threaded child test process setting LISTEN_PID before
    // adopting descriptors via `activate_named_sockets`.
    unsafe {
        env::set_var("LISTEN_PID", process::id().to_string());
    }
    let adopted = activate_named_sockets(&["rpc", "mcp"]).unwrap();
    assert_eq!(adopted.len(), 2, "expected both rpc and mcp descriptors");
    assert_eq!(adopted[0].name, "rpc", "first adopted socket name");
    assert_eq!(adopted[1].name, "mcp", "second adopted socket name");

    // All LISTEN_* variables must be cleared so child processes never inherit
    // them.
    assert!(
        env::var_os("LISTEN_PID").is_none(),
        "LISTEN_PID must be cleared after adoption"
    );
    assert!(
        env::var_os("LISTEN_FDS").is_none(),
        "LISTEN_FDS must be cleared after adoption"
    );
    assert!(
        env::var_os("LISTEN_FDNAMES").is_none(),
        "LISTEN_FDNAMES must be cleared after adoption"
    );

    // Both listeners must be non-blocking and accept connections.
    assert_eq!(
        adopted[0].listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "rpc listener must be non-blocking"
    );
    assert_eq!(
        adopted[1].listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "mcp listener must be non-blocking"
    );

    let rpc_path = adopted[0]
        .listener
        .local_addr()
        .unwrap()
        .as_pathname()
        .unwrap()
        .to_path_buf();
    let mcp_path = adopted[1]
        .listener
        .local_addr()
        .unwrap()
        .as_pathname()
        .unwrap()
        .to_path_buf();
    let _c1 = UnixStream::connect(&rpc_path).unwrap();
    let _c2 = UnixStream::connect(&mcp_path).unwrap();
    let _ = adopted[0].listener.accept().unwrap();
    let _ = adopted[1].listener.accept().unwrap();

    // Requesting an absent name fails with SocketNotFound.
    let missing = activate_named_sockets(&["missing"]).unwrap_err();
    assert!(
        matches!(missing, ActivationError::SocketNotFound(ref n) if n == "missing"),
        "absent socket name must return SocketNotFound, got {missing:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    unsafe_code,
    reason = "simulates systemd sd_listen_fds descriptor inheritance on fds 3 and 4 in a subprocess"
)]
fn linux_named_activation_adopts_multiple_fds_clears_env_and_preserves_stdin() {
    use std::ffi::c_int;
    use std::io;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    use unixd_os::private::ensure_private_dir;
    use unixd_os::socket::bind_private_socket;

    const CHILD_MARKER: &str = "UNIXD_TEST_NAMED_ACTIVATE_CHILD";
    const F_DUPFD: c_int = 0;
    const F_SETFD: c_int = 2;

    unsafe extern "C" {
        fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    if env::var_os(CHILD_MARKER).is_some() {
        run_linux_named_activation_child();
        return;
    }

    let dir = tempfile::Builder::new()
        .prefix("uxa-")
        .tempdir_in("/tmp")
        .unwrap();
    let run_dir = dir.path().join("run");
    ensure_private_dir(&run_dir).unwrap();
    let rpc_listener = bind_private_socket(&run_dir.join("rpc.sock")).unwrap();
    let mcp_listener = bind_private_socket(&run_dir.join("mcp.sock")).unwrap();
    let rpc_raw = rpc_listener.as_raw_fd();
    let mcp_raw = mcp_listener.as_raw_fd();

    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "activation::linux_named_activation_adopts_multiple_fds_clears_env_and_preserves_stdin",
        "--nocapture",
    ])
    .stdin(Stdio::null())
    .env(CHILD_MARKER, "1")
    .env("LISTEN_FDS", "2")
    .env("LISTEN_FDNAMES", "rpc:mcp");

    let place_fds = move || -> io::Result<()> {
        // SAFETY: async-signal-safe `fcntl(F_DUPFD)` duplicates the open rpc
        // listener fd.
        let safe_rpc = unsafe { fcntl(rpc_raw, F_DUPFD, 10) };
        if safe_rpc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: async-signal-safe `fcntl(F_DUPFD)` duplicates the open mcp
        // listener fd.
        let safe_mcp = unsafe { fcntl(mcp_raw, F_DUPFD, 11) };
        if safe_mcp < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: async-signal-safe `dup2` places the rpc listener on fd 3.
        if unsafe { dup2(safe_rpc, 3) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: async-signal-safe `dup2` places the mcp listener on fd 4.
        if unsafe { dup2(safe_mcp, 4) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: async-signal-safe `fcntl(F_SETFD)` clears `FD_CLOEXEC` on fd
        // 3.
        if unsafe { fcntl(3, F_SETFD, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: async-signal-safe `fcntl(F_SETFD)` clears `FD_CLOEXEC` on fd
        // 4.
        if unsafe { fcntl(4, F_SETFD, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: `place_fds` calls only async-signal-safe POSIX fcntl/dup2
    // syscalls.
    unsafe {
        cmd.pre_exec(place_fds);
    }

    let status = cmd.status().unwrap();
    assert!(
        status.success(),
        "named activation child test failed with {status}"
    );
}
