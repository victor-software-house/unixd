use std::fs;
use std::os::unix::fs::symlink;

use tempfile::tempdir;
use unixd_secrets::{
    CredentialsDir, DEFAULT_MAX_SECRET_BYTES, ExposeSecret as _, Keystore as _, KeystoreError,
};

#[test]
fn credentials_dir_reads_trims_and_enforces_limits_and_safety() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("api-key"), b"secret-token-value\r\n").unwrap();
    fs::write(dir.path().join("raw-key"), b"no-newline").unwrap();
    fs::write(dir.path().join("bad-utf8"), [0xff, 0xfe, 0xfd]).unwrap();
    fs::write(dir.path().join("large"), vec![b'x'; 64]).unwrap();
    fs::create_dir(dir.path().join("subdir")).unwrap();
    symlink(dir.path().join("api-key"), dir.path().join("link-key")).unwrap();

    let store = CredentialsDir::new(dir.path());
    assert_eq!(store.label(), "credentials-directory");
    assert_eq!(store.dir(), dir.path());
    assert_eq!(store.max_bytes(), DEFAULT_MAX_SECRET_BYTES);

    let loaded = store.get("svc", "api-key").unwrap().unwrap();
    assert_eq!(loaded.expose_secret(), "secret-token-value");

    let raw = store.get("svc", "raw-key").unwrap().unwrap();
    assert_eq!(raw.expose_secret(), "no-newline");

    assert!(store.get("svc", "missing").unwrap().is_none());

    assert!(matches!(
        store.get("", "api-key"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", ""),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc\0bad", "api-key"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", "../api-key"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", "."),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", ".."),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", "link-key"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", "subdir"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get("svc", "bad-utf8"),
        Err(KeystoreError::InvalidUtf8)
    ));

    let capped = CredentialsDir::new(dir.path()).with_max_bytes(16);
    let err = capped.get("svc", "large").unwrap_err();
    assert!(matches!(err, KeystoreError::TooLarge { limit: 16 }));
    assert!(!err.to_string().contains("xxxx"));

    let unlimited = CredentialsDir::new(dir.path()).with_max_bytes(0);
    let all = unlimited.get("svc", "large").unwrap().unwrap();
    assert_eq!(all.expose_secret().len(), 64);

    assert!(matches!(
        store.set("svc", "api-key", "val"),
        Err(KeystoreError::Unavailable(_))
    ));
    assert!(matches!(
        store.delete("svc", "api-key"),
        Err(KeystoreError::Unavailable(_))
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_keychain_fails_closed_when_unsigned_and_validates_options() {
    use unixd_secrets::keystore::macos::{
        KeychainOptions, KeychainSync, MacosKeychain, is_developer_id_signed,
    };

    assert!(!is_developer_id_signed());

    let local = MacosKeychain::local();
    assert_eq!(local.label(), "macos-data-protection");
    assert_eq!(local.options().sync(), KeychainSync::Local);
    assert!(local.options().require_developer_id());
    assert!(local.options().access_group().is_none());
    assert!(local.options().label().is_none());

    assert!(matches!(
        local.get("com.example.test", "account"),
        Err(KeystoreError::NotDeveloperIdSigned)
    ));
    assert!(matches!(
        local.set("com.example.test", "account", "top-secret"),
        Err(KeystoreError::NotDeveloperIdSigned)
    ));
    assert!(matches!(
        local.delete("com.example.test", "account"),
        Err(KeystoreError::NotDeveloperIdSigned)
    ));

    let icloud = MacosKeychain::new(
        KeychainOptions::new(KeychainSync::ICloud)
            .with_access_group("TEAM.com.example.test")
            .with_label("example-item"),
    );
    assert_eq!(icloud.label(), "macos-data-protection-icloud");
    assert_eq!(icloud.options().sync(), KeychainSync::ICloud);
    assert_eq!(
        icloud.options().access_group(),
        Some("TEAM.com.example.test")
    );
    assert_eq!(icloud.options().label(), Some("example-item"));

    let bad_group = MacosKeychain::new(KeychainOptions::default().with_access_group(""));
    assert!(matches!(
        bad_group.get("com.example.test", "account"),
        Err(KeystoreError::InvalidInput(_))
    ));
    let bad_label = MacosKeychain::new(KeychainOptions::default().with_label("bad\0label"));
    assert!(matches!(
        bad_label.get("com.example.test", "account"),
        Err(KeystoreError::InvalidInput(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_keyutils_validates_inputs_and_handles_roundtrip_or_unavailable() {
    use std::process;

    use unixd_secrets::keystore::linux::{KeyringTarget, KeyutilsKeystore};

    let store = KeyutilsKeystore::new()
        .with_target(KeyringTarget::Session)
        .with_max_bytes(4096);
    assert_eq!(store.label(), "linux-keyutils");
    assert_eq!(store.target(), KeyringTarget::Session);
    assert_eq!(store.max_bytes(), 4096);

    assert!(matches!(
        store.get("", "acct"),
        Err(KeystoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.set("svc", "bad\0acct", "secret"),
        Err(KeystoreError::InvalidInput(_))
    ));

    let account = format!("unixd-secrets-it-{}", process::id());
    match store.set("unixd-secrets-it", &account, "kernel-secret-value") {
        Ok(()) => {
            let loaded = store.get("unixd-secrets-it", &account).unwrap().unwrap();
            assert_eq!(loaded.expose_secret(), "kernel-secret-value");
            assert!(store.delete("unixd-secrets-it", &account).unwrap());
            assert!(store.get("unixd-secrets-it", &account).unwrap().is_none());
            assert!(!store.delete("unixd-secrets-it", &account).unwrap());
        }
        Err(other) => {
            assert!(
                matches!(other, KeystoreError::Unavailable(_)),
                "unexpected keyutils error: {other}"
            );
        }
    }
}
