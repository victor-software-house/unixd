//! Dual-slot zero-downtime upgrade handoff tests.

use std::{
    fs,
    io::{ErrorKind, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use tempfile::Builder;
use unixd_service::{
    HandoffOptions, InstallError, Protocol, Service, Slot, SlotController, active_slot,
    atomic_swap_symlink, upgrade_handoff,
};

struct SlotInstance {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    accept_drained: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    slow_entered: Arc<(Mutex<bool>, Condvar)>,
    slow_release: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SlotInstance {
    fn start(dir: &Path, slot: Slot) -> Self {
        let socket = dir.join(format!("demo-{}.sock", slot.suffix()));
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let accept_drained = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let slow_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let slow_release = Arc::new((Mutex::new(false), Condvar::new()));

        let tag = slot.suffix().to_owned();
        let stop_bg = Arc::clone(&stop);
        let drained_bg = Arc::clone(&accept_drained);
        let in_flight_bg = Arc::clone(&in_flight);
        let entered_bg = Arc::clone(&slow_entered);
        let release_bg = Arc::clone(&slow_release);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        in_flight_bg.fetch_add(1, Ordering::AcqRel);
                        let worker_tag = tag.clone();
                        let worker_in_flight = Arc::clone(&in_flight_bg);
                        let worker_entered = Arc::clone(&entered_bg);
                        let worker_release = Arc::clone(&release_bg);
                        workers.push(thread::spawn(move || {
                            let mut cmd = [0_u8; 1];
                            if stream.read_exact(&mut cmd).is_ok() {
                                if cmd[0] == b'S' {
                                    {
                                        let mut flag = worker_entered
                                            .0
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner);
                                        *flag = true;
                                        drop(flag);
                                        worker_entered.1.notify_all();
                                    }
                                    let mut rel = worker_release
                                        .0
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner);
                                    while !*rel {
                                        rel = worker_release
                                            .1
                                            .wait(rel)
                                            .unwrap_or_else(PoisonError::into_inner);
                                    }
                                    drop(rel);
                                    let _ =
                                        stream.write_all(format!("{worker_tag}-slow").as_bytes());
                                } else {
                                    let _ = stream.write_all(worker_tag.as_bytes());
                                }
                            }
                            worker_in_flight.fetch_sub(1, Ordering::AcqRel);
                        }));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            drained_bg.store(true, Ordering::Release);
            for worker in workers {
                let _ = worker.join();
            }
        });

        Self {
            socket,
            stop,
            accept_drained,
            in_flight,
            slow_entered,
            slow_release,
            handle: Some(handle),
        }
    }

    fn wait_for_slow_entry(&self) {
        let mut flag = self
            .slow_entered
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while !*flag {
            flag = self
                .slow_entered
                .1
                .wait(flag)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(flag);
    }

    fn release_slow(&self) {
        let mut rel = self
            .slow_release
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *rel = true;
        drop(rel);
        self.slow_release.1.notify_all();
    }
}

struct TestController {
    dir: PathBuf,
    slot_a: Option<SlotInstance>,
    slot_b: Option<SlotInstance>,
}

impl TestController {
    fn slot_mut(&mut self, slot: Slot) -> &mut Option<SlotInstance> {
        match slot {
            Slot::A => &mut self.slot_a,
            Slot::B => &mut self.slot_b,
        }
    }
}

impl SlotController for TestController {
    fn prepare_and_start(&mut self, slot: Slot) -> Result<PathBuf, InstallError> {
        let instance = SlotInstance::start(&self.dir, slot);
        let socket = instance.socket.clone();
        *self.slot_mut(slot) = Some(instance);
        Ok(socket)
    }

    fn request_drain(&mut self, slot: Slot) -> Result<(), InstallError> {
        if let Some(instance) = self.slot_mut(slot).as_ref() {
            instance.stop.store(true, Ordering::Release);
            let release = Arc::clone(&instance.slow_release);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(40));
                let mut rel = release.0.lock().unwrap_or_else(PoisonError::into_inner);
                *rel = true;
                drop(rel);
                release.1.notify_all();
            });
        }
        Ok(())
    }

    fn is_drained(&mut self, slot: Slot) -> Result<bool, InstallError> {
        Ok(self.slot_mut(slot).as_ref().is_none_or(|instance| {
            instance.accept_drained.load(Ordering::Acquire)
                && instance.in_flight.load(Ordering::Acquire) == 0
        }))
    }

    fn retire(&mut self, slot: Slot) -> Result<(), InstallError> {
        if let Some(mut instance) = self.slot_mut(slot).take() {
            instance.stop.store(true, Ordering::Release);
            instance.release_slow();
            if let Some(handle) = instance.handle.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&instance.socket);
        }
        Ok(())
    }
}

#[test]
fn slot_helpers_and_atomic_symlink_swap_work() {
    assert_eq!(Slot::A.other(), Slot::B);
    assert_eq!(Slot::B.other(), Slot::A);
    assert_eq!(Slot::A.suffix(), "slot-a");
    assert_eq!(Slot::B.suffix(), "slot-b");
    assert_eq!(
        Slot::from_path(Path::new("/tmp/demo-slot-a-v1.sock")),
        Some(Slot::A)
    );
    assert_eq!(
        Slot::from_path(Path::new("/tmp/demo-slot-b-v1.sock")),
        Some(Slot::B)
    );
    assert_eq!(Slot::from_path(Path::new("/tmp/demo-v1.sock")), None);

    let base = Service::new("demo", Protocol::new(1));
    assert_eq!(base.name(), "demo");
    assert_eq!(base.protocol(), Protocol::new(1));
    assert_eq!(base.for_slot(Slot::A).label(), "demo-slot-a-v1");
    assert_eq!(base.for_slot(Slot::B).label(), "demo-slot-b-v1");

    let dir = Builder::new().prefix("uxh-").tempdir_in("/tmp").unwrap();
    let link = dir.path().join("demo.sock");
    assert_eq!(active_slot(&link).unwrap(), None);

    let target_a = dir.path().join("demo-slot-a.sock");
    let target_b = dir.path().join("demo-slot-b.sock");
    atomic_swap_symlink(&link, &target_a).unwrap();
    assert_eq!(active_slot(&link).unwrap(), Some(Slot::A));
    atomic_swap_symlink(&link, &target_b).unwrap();
    assert_eq!(active_slot(&link).unwrap(), Some(Slot::B));
}

#[test]
fn upgrade_handoff_drains_in_flight_slot_a_while_new_clients_hit_slot_b() {
    let dir = Builder::new().prefix("uxh-").tempdir_in("/tmp").unwrap();
    let symlink_path = dir.path().join("demo.sock");
    let options = HandoffOptions::new()
        .with_drain_timeout(Duration::from_secs(5))
        .with_poll_interval(Duration::from_millis(10));

    let mut controller = TestController {
        dir: dir.path().to_path_buf(),
        slot_a: None,
        slot_b: None,
    };

    // Initial install activates Slot A.
    let first = upgrade_handoff(&symlink_path, &mut controller, &options).unwrap();
    assert_eq!(first.previous_slot, None);
    assert_eq!(first.active_slot, Slot::A);
    assert!(first.drained_cleanly);

    // Launch a slow in-flight request on Slot A.
    let slow_symlink = symlink_path.clone();
    let slow_client = thread::spawn(move || {
        let mut stream = UnixStream::connect(&slow_symlink).unwrap();
        stream.write_all(b"S").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    });
    controller.slot_a.as_ref().unwrap().wait_for_slow_entry();

    // Continuously hammer the active symlink while upgrading from Slot A -> B.
    let stop_hammer = Arc::new(AtomicBool::new(false));
    let hammer_stop_bg = Arc::clone(&stop_hammer);
    let hammer_symlink = symlink_path.clone();
    let hammer = thread::spawn(move || {
        let mut seen_a = 0_usize;
        let mut seen_b = 0_usize;
        while !hammer_stop_bg.load(Ordering::Acquire) {
            let mut stream = UnixStream::connect(&hammer_symlink).unwrap();
            stream.write_all(b"F").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            match reply.as_str() {
                "slot-a" => seen_a += 1,
                "slot-b" => seen_b += 1,
                other => assert_eq!(other, "slot-a", "unexpected slot reply"),
            }
            thread::sleep(Duration::from_millis(2));
        }
        (seen_a, seen_b)
    });

    // Perform zero-downtime upgrade to Slot B while slow request runs on Slot
    // A.
    let second = upgrade_handoff(&symlink_path, &mut controller, &options).unwrap();
    assert_eq!(second.previous_slot, Some(Slot::A));
    assert_eq!(second.active_slot, Slot::B);
    assert!(second.drained_cleanly);
    assert_eq!(active_slot(&symlink_path).unwrap(), Some(Slot::B));

    // Give the continuous client thread a moment to hit Slot B after swap.
    thread::sleep(Duration::from_millis(30));
    stop_hammer.store(true, Ordering::Release);
    let (_, seen_b) = hammer.join().unwrap();
    assert!(seen_b > 0, "new clients should route to Slot B after swap");

    // In-flight slow request on Slot A completed cleanly.
    assert_eq!(slow_client.join().unwrap(), "slot-a-slow");

    // Cleanly retire Slot B.
    controller.retire(Slot::B).unwrap();
}
