//! In-memory `SecretStore` hardening, expiry, zeroing, and zero-Tokio sweep.

use std::time::{Duration, Instant};

use rustix::process::{Resource, getrlimit};
use unixd::{SecretBox, SecretLimits, SecretStore};

#[test]
fn secret_store_hardens_process_and_expires_by_idle_and_max_age() {
    let limits = SecretLimits {
        idle: Duration::from_mins(10),
        max_age: Duration::from_hours(2),
        sweep_every: Duration::ZERO,
    };
    let store = SecretStore::<String>::new(limits).unwrap();
    let core = getrlimit(Resource::Core);
    assert_eq!(core.current, Some(0));
    assert_eq!(core.maximum, Some(0));

    let t0 = Instant::now();
    store.put("api", SecretBox::new(Box::new("secret-token".to_owned())));
    assert_eq!(
        store.get_at("api", t0 + Duration::from_mins(5), Clone::clone),
        Some("secret-token".to_owned())
    );
    // Reading at +5m resets idle timer, so +12m is still alive.
    assert_eq!(
        store.get_at("api", t0 + Duration::from_mins(12), Clone::clone),
        Some("secret-token".to_owned())
    );
    // Past idle (12m + 11m = 23m) expires.
    assert_eq!(
        store.get_at("api", t0 + Duration::from_mins(23), Clone::clone),
        None
    );

    // Max-age cap still expires even when read frequently.
    store.put("aged", SecretBox::new(Box::new("aged-token".to_owned())));
    let start = Instant::now();
    for step in 1..=23 {
        let _ = store.get_at("aged", start + Duration::from_mins(step * 5), Clone::clone);
    }
    assert_eq!(
        store.get_at("aged", start + Duration::from_mins(121), Clone::clone),
        None
    );

    // Zero bounds never expire.
    store.put_with(
        "forever",
        SecretBox::new(Box::new("permanent".to_owned())),
        Duration::ZERO,
        Duration::ZERO,
    );
    assert_eq!(
        store.get_at(
            "forever",
            Instant::now() + Duration::from_hours(24 * 30),
            Clone::clone
        ),
        Some("permanent".to_owned())
    );

    store.clear();
    assert!(store.is_empty());
}

#[test]
fn secret_limits_deserialize_friendly_durations() {
    let limits: SecretLimits =
        serde_json::from_str(r#"{"idle": "5m", "max_age": "1h", "sweep_every": "30s"}"#).unwrap();
    assert_eq!(limits.idle, Duration::from_mins(5));
    assert_eq!(limits.max_age, Duration::from_hours(1));
    assert_eq!(limits.sweep_every, Duration::from_secs(30));
}
