//! Synchronous `SingleFlight` deduplication, error sharing, and panic safety.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use unixd::{FlightError, SingleFlight};

#[test]
fn ten_concurrent_calls_share_one_execution() {
    let group = Arc::new(SingleFlight::<String, usize, String>::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Barrier::new(10));

    let handles: Vec<_> = (0..10)
        .map(|_| {
            let group = Arc::clone(&group);
            let runs = Arc::clone(&runs);
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                gate.wait();
                group
                    .run(&"same-key".to_owned(), || {
                        let count = runs.fetch_add(1, Ordering::SeqCst) + 1;
                        thread::sleep(Duration::from_millis(80));
                        Ok(count)
                    })
                    .unwrap()
            })
        })
        .collect();

    for handle in handles {
        assert_eq!(handle.join().unwrap(), 1);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn distinct_keys_run_concurrently() {
    let group = Arc::new(SingleFlight::<String, String, String>::new());
    let both_inside = Arc::new(Barrier::new(2));

    let g1 = Arc::clone(&group);
    let b1 = Arc::clone(&both_inside);
    let t1 = thread::spawn(move || {
        g1.run(&"k1".to_owned(), || {
            b1.wait();
            Ok("v1".to_owned())
        })
        .unwrap()
    });
    let g2 = Arc::clone(&group);
    let b2 = Arc::clone(&both_inside);
    let t2 = thread::spawn(move || {
        g2.run(&"k2".to_owned(), || {
            b2.wait();
            Ok("v2".to_owned())
        })
        .unwrap()
    });

    assert_eq!(t1.join().unwrap(), "v1");
    assert_eq!(t2.join().unwrap(), "v2");
}

#[test]
fn shared_failure_and_panic_do_not_poison_later_calls() {
    let group = Arc::new(SingleFlight::<String, String, String>::new());
    let err = group
        .run(&"fail".to_owned(), || Err("timeout".to_owned()))
        .unwrap_err();
    assert!(matches!(err, FlightError::Failed(msg) if *msg == "timeout"));

    let panicked = group
        .run(&"panic".to_owned(), || -> Result<String, String> {
            panic!("boom");
        })
        .unwrap_err();
    assert!(matches!(panicked, FlightError::Panicked));

    let recovered = group
        .run(&"panic".to_owned(), || Ok("ok".to_owned()))
        .unwrap();
    assert_eq!(recovered, "ok");
}
