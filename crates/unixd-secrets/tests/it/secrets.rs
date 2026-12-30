use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rustix::process::{Resource, getrlimit};
use unixd_secrets::{ManualClock, SecretBox, SecretLimits, SecretStore, Zeroize};

struct TrackedSecret {
    value: String,
    zeroed: Arc<AtomicBool>,
}

impl Zeroize for TrackedSecret {
    fn zeroize(&mut self) {
        self.value.zeroize();
        self.zeroed.store(true, Ordering::SeqCst);
    }
}

#[test]
fn secret_store_hardens_process_expires_deterministically_and_fences_epochs() {
    let clock = Arc::new(ManualClock::new(10_000));
    let store = SecretStore::with_clock(
        SecretLimits {
            idle: Duration::from_mins(1),
            max_age: Duration::from_mins(3),
            sweep_every: Duration::ZERO,
        },
        Arc::clone(&clock),
    )
    .unwrap();

    let core = getrlimit(Resource::Core);
    assert_eq!(core.current, Some(0));
    assert_eq!(core.maximum, Some(0));

    let zeroed = Arc::new(AtomicBool::new(false));
    let secret = SecretBox::new(Box::new(TrackedSecret {
        value: "top-secret-token".to_owned(),
        zeroed: Arc::clone(&zeroed),
    }));
    store.put("API_KEY", secret);

    let debug_text = format!("{store:?}");
    assert!(!debug_text.contains("top-secret-token"));
    assert_eq!(
        store.get("API_KEY", |s| s.value.clone()),
        Some("top-secret-token".to_owned())
    );

    // Advance within idle window, keep reading until max_age fires.
    clock.advance(Duration::from_secs(50));
    assert!(store.get("API_KEY", |_| ()).is_some());
    clock.advance(Duration::from_secs(50));
    assert!(store.get("API_KEY", |_| ()).is_some());
    clock.advance(Duration::from_secs(90));
    assert!(store.get("API_KEY", |_| ()).is_none());
    assert!(zeroed.load(Ordering::SeqCst));

    // Epoch fencing rejects stale foreground write-back after remove_many and
    // clear.
    let e0 = store.epoch();
    let e1 = store.remove_many(["TOKEN_A", "TOKEN_B"]);
    assert!(e1 > e0);
    assert!(!store.put_if_current(
        "TOKEN_A",
        SecretBox::new(Box::new(TrackedSecret {
            value: "stale".to_owned(),
            zeroed: Arc::new(AtomicBool::new(false)),
        })),
        e0,
    ));
    assert!(store.get("TOKEN_A", |_| ()).is_none());

    // Unrelated key is still writable at e0.
    assert!(store.put_if_current(
        "TOKEN_C",
        SecretBox::new(Box::new(TrackedSecret {
            value: "fresh".to_owned(),
            zeroed: Arc::new(AtomicBool::new(false)),
        })),
        e0,
    ));

    // Full clear fences every key for earlier epochs.
    let e2 = store.clear();
    assert!(e2 > e1);
    assert!(!store.put_if_current(
        "TOKEN_D",
        SecretBox::new(Box::new(TrackedSecret {
            value: "stale-after-clear".to_owned(),
            zeroed: Arc::new(AtomicBool::new(false)),
        })),
        e1,
    ));
    assert!(store.is_empty());
}

#[cfg(feature = "serde")]
#[test]
fn secret_limits_deserialize_friendly_durations_and_reject_unknown() {
    let limits: SecretLimits =
        serde_json::from_str(r#"{"idle":"5m","max_age":"1h","sweep_every":"30s"}"#).unwrap();
    assert_eq!(limits.idle, Duration::from_mins(5));
    assert_eq!(limits.max_age, Duration::from_hours(1));
    assert_eq!(limits.sweep_every, Duration::from_secs(30));

    let bad: Result<SecretLimits, _> = serde_json::from_str(r#"{"idel":"5m"}"#);
    assert!(bad.unwrap_err().is_data());
}
