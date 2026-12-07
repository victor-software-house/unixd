use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Event, EventKind, Interest, MemoryPressureLevel, Poller, Token};

#[test]
fn interest_bitmask_combines_read_and_write() {
    let mut interest = Interest::READ;
    assert!(interest.contains_read());
    assert!(!interest.contains_write());
    interest |= Interest::WRITE;
    assert_eq!(interest, Interest::READ_WRITE);
    assert!(interest.contains_read());
    assert!(interest.contains_write());
}

#[test]
fn memory_pressure_dispatch_invokes_callback_and_emits_event() {
    let mut poller = Poller::new().expect("create poller");
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    poller.on_memory_pressure(move |level| {
        if level == MemoryPressureLevel::Critical {
            seen_cb.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut events: Vec<Event> = Vec::new();
    poller.dispatch_memory_pressure(Token::new(99), MemoryPressureLevel::Critical, &mut events);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    assert_eq!(
        events,
        vec![Event {
            token: Token::new(99),
            kind: EventKind::MemoryPressure(MemoryPressureLevel::Critical),
        }]
    );
}
