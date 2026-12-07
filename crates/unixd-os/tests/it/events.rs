//! Integration tests for `unixd_os::events::Poller` covering persistent socket
//! readiness and early hangup, atomic-rename file watching, child process exit
//! watching, kernel signal delivery, and macOS memory-pressure registration.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::process::{self, Command};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use unixd_os::events::{Event, EventKind, Interest, KernelSignal, Poller, Token, WatchOptions};

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("uxe-")
        .tempdir_in("/tmp")
        .unwrap()
}

#[test]
fn poller_delivers_read_write_and_early_peer_hangup() {
    let mut poller = Poller::new().unwrap();
    let (mut a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    b.set_nonblocking(true).unwrap();

    let tok_a = Token::new(10);
    poller.register(a.as_fd(), tok_a, Interest::READ).unwrap();

    let mut events: Vec<Event> = Vec::new();
    assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);

    // Writing to peer `b` wakes `a` as readable.
    b.write_all(b"ping").unwrap();
    let n = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(n >= 1, "expected readable event");
    assert!(events.iter().any(|ev| {
        ev.token == tok_a && matches!(ev.kind, EventKind::Io(r) if r.readable && !r.error)
    }));

    let mut buf = [0_u8; 4];
    a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");

    // Reregistering WRITE surfaces writable readiness.
    poller
        .reregister(a.as_fd(), tok_a, Interest::READ_WRITE)
        .unwrap();
    let _ = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(
        events
            .iter()
            .any(|ev| { ev.token == tok_a && matches!(ev.kind, EventKind::Io(r) if r.writable) })
    );

    // Dropping peer `b` immediately surfaces hangup (`EV_EOF` / `EPOLLRDHUP`).
    poller.reregister(a.as_fd(), tok_a, Interest::READ).unwrap();
    drop(b);
    let _ = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(
        events
            .iter()
            .any(|ev| { ev.token == tok_a && matches!(ev.kind, EventKind::Io(r) if r.hangup) }),
        "expected hangup event on peer close, got {events:?}"
    );

    poller.deregister(a.as_fd()).unwrap();
}

#[test]
fn poller_watches_atomic_rename_with_debounce_and_rearms_on_new_inode() {
    let dir = short_tempdir();
    let target = dir.path().join("config.toml");
    let tmp1 = dir.path().join("config.toml.tmp1");
    let tmp2 = dir.path().join("config.toml.tmp2");
    crate::common::write_bytes(&target, b"version = 1\n");

    let mut poller = Poller::new().unwrap();
    let tok = Token::new(42);
    let watch_id = poller
        .watch_file(
            &target,
            tok,
            WatchOptions::default().with_debounce(Duration::from_millis(60)),
        )
        .unwrap();

    // Burst: write temp file and atomically rename over `config.toml` -> ONE
    // debounced `FileChanged` event after the debounce window.
    crate::common::write_bytes(&tmp1, b"version = 2\n");
    fs::rename(&tmp1, &target).unwrap();

    let mut events = Vec::new();
    let start = Instant::now();
    let n = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(n, 1, "expected one coalesced FileChanged, got {events:?}");
    assert_eq!(
        events[0],
        Event {
            token: tok,
            kind: EventKind::FileChanged,
        }
    );
    assert!(
        start.elapsed() >= Duration::from_millis(40),
        "debounce returned too early: {:?}",
        start.elapsed()
    );

    // Second atomic rename verifies the watcher re-armed on the replaced inode.
    crate::common::write_bytes(&tmp2, b"version = 3\n");
    fs::rename(&tmp2, &target).unwrap();
    let n2 = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(n2, 1, "expected second FileChanged after re-arm");
    assert_eq!(events[0].kind, EventKind::FileChanged);

    poller.unwatch_file(watch_id);

    // Zero debounce delivers changes immediately without sleeping.
    let instant_tok = Token::new(43);
    let id2 = poller
        .watch_file(
            &target,
            instant_tok,
            WatchOptions::default().with_debounce(Duration::ZERO),
        )
        .unwrap();
    crate::common::write_bytes(&target, b"version = 4\n");
    let n3 = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(n3 >= 1);
    assert!(
        events
            .iter()
            .any(|ev| { ev.token == instant_tok && ev.kind == EventKind::FileChanged })
    );
    poller.unwatch_file(id2);
}

#[test]
fn poller_watches_child_process_exit_and_kernel_signals() {
    let mut poller = Poller::new().unwrap();
    let mut second_poller = Poller::new().unwrap();
    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 0.08"])
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let proc_tok = Token::new(77);
    poller.watch_process(child_pid, proc_tok).unwrap();

    let mut events = Vec::new();
    let n = poller
        .wait(&mut events, Some(Duration::from_secs(3)))
        .unwrap();
    let _ = child.wait();
    assert!(n >= 1);
    assert!(
        events.iter().any(|ev| {
            ev.token == proc_tok && ev.kind == EventKind::ProcessExited { pid: child_pid }
        }),
        "expected ProcessExited for pid {child_pid}, got {events:?}"
    );

    // Kernel-native SIGTERM delivery reaches every active Poller watching it.
    poller
        .watch_signals(&[KernelSignal::Int, KernelSignal::Term])
        .unwrap();
    second_poller.watch_signals(&[KernelSignal::Term]).unwrap();
    let self_pid = Pid::from_raw(i32::try_from(process::id()).unwrap()).unwrap();
    kill_process(self_pid, Signal::TERM).unwrap();
    let n_sig = poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(n_sig >= 1);
    assert!(
        events
            .iter()
            .any(|ev| ev.kind == EventKind::Signal(KernelSignal::Term)),
        "expected SIGTERM event on first poller, got {events:?}"
    );

    let mut second_events = Vec::new();
    let n_sig2 = second_poller
        .wait(&mut second_events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(n_sig2 >= 1);
    assert!(
        second_events
            .iter()
            .any(|ev| ev.kind == EventKind::Signal(KernelSignal::Term)),
        "expected SIGTERM event on second poller, got {second_events:?}"
    );
}

#[test]
fn poller_memory_pressure_registration_matches_platform() {
    let mut poller = Poller::new().unwrap();
    assert!(!poller.is_watching_memory_pressure());
    let registered = poller.watch_memory_pressure(Token::new(500)).unwrap();
    #[cfg(target_os = "macos")]
    {
        assert!(registered);
        assert!(poller.is_watching_memory_pressure());
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(!registered);
        assert!(!poller.is_watching_memory_pressure());
    }
}
