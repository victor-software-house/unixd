//! Synchronous `SingleFlight` deduplication, error sharing, and `DropGuard`
//! cleanup on leader unwind.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use unixd::{FlightError, SingleFlight};

#[test]
fn ten_concurrent_calls_share_one_execution() {
    let group = Arc::new(SingleFlight::<String, usize, &'static str>::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(10));

    let mut handles = Vec::new();
    for _ in 0..10 {
        let g = Arc::clone(&group);
        let r = Arc::clone(&runs);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            g.run(&"same".to_owned(), || {
                thread::sleep(Duration::from_millis(60));
                Ok(r.fetch_add(1, Ordering::SeqCst) + 1)
            })
            .unwrap()
        }));
    }
    for handle in handles {
        assert_eq!(handle.join().unwrap(), 1);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn shared_failure_and_unwind_drop_guard_do_not_poison_later_calls() {
    let group = Arc::new(SingleFlight::<String, &'static str, &'static str>::new());
    let err = group
        .run(&"fail".to_owned(), || Err("timeout"))
        .unwrap_err();
    assert!(matches!(err, FlightError::Failed(msg) if *msg == "timeout"));

    // Leader unwinds: waiting follower receives Panicked and flight map is
    // cleaned.
    let g_leader = Arc::clone(&group);
    let started = Arc::new(Barrier::new(2));
    let started_leader = Arc::clone(&started);
    let leader = thread::spawn(move || {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = g_leader.run(
                &"boom".to_owned(),
                || -> Result<&'static str, &'static str> {
                    started_leader.wait();
                    thread::sleep(Duration::from_millis(30));
                    panic!("simulated panic");
                },
            );
        }));
    });
    started.wait();
    let follower_err = group.run(&"boom".to_owned(), || Ok("never")).unwrap_err();
    leader.join().unwrap();
    assert!(matches!(follower_err, FlightError::Panicked));

    // Subsequent call on the same key runs cleanly.
    let recovered = group.run(&"boom".to_owned(), || Ok("ok")).unwrap();
    assert_eq!(recovered, "ok");
}
