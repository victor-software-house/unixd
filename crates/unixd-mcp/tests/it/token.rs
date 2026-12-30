//! Integration tests for bearer token persistence (`0600`), redaction,
//! constant-time verification, and `PeerPolicy`-gated socket token export.

use std::{fs, io::Write as _, os::unix::fs::PermissionsExt as _, thread, time::Duration};

use rstest::rstest;
use unixd_mcp::{
    BearerToken, DEFAULT_TOKEN_FILENAME, TokenBackend, TokenError, TokenExportServer, TokenStorage,
    TokenStore, constant_time_str_eq, export_token_from_socket,
};
use unixd_os::{
    identity::{PeerPolicy, own_uid},
    shutdown::Shutdown,
    socket::bind_private_socket,
};

use crate::common::{seed_corrupt_token_file, short_private_dir};

#[test]
fn token_store_persists_0600_file_reloads_and_redacts_display() {
    let dir = short_private_dir();
    let storage = TokenStorage::auto(dir.path());
    let first = TokenStore::provision_or_load(&storage).expect("provision initial token");
    assert_eq!(
        first.backend(),
        TokenBackend::PrivateRuntimeFile,
        "unsigned test build uses private runtime file"
    );

    let token_path = dir.path().join(DEFAULT_TOKEN_FILENAME);
    let meta = fs::metadata(&token_path).expect("token file exists");
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "token file is 0600"
    );

    let exported = first
        .export_with_presence("test export", Duration::from_secs(1))
        .expect("export bearer token");
    assert_eq!(exported.expose().len(), 64, "256-bit hex token is 64 chars");
    assert!(
        first.verify(exported.expose()),
        "constant-time verify matches"
    );
    assert!(
        !first.verify("wrong-token"),
        "constant-time verify rejects mismatch"
    );
    assert_eq!(
        format!("{exported:?}"),
        "BearerToken([REDACTED])",
        "Debug redacts token"
    );
    assert_eq!(format!("{exported}"), "[REDACTED]", "Display redacts token");
    assert!(
        !format!("{first:?}").contains(exported.expose()),
        "TokenStore Debug redacts token"
    );

    let reloaded = TokenStore::provision_or_load(&storage).expect("reload persisted token");
    assert!(
        reloaded.verify(exported.expose()),
        "reloaded store keeps the persisted token"
    );
}

#[test]
fn concurrent_token_store_provision_converges_on_single_token() {
    let dir = short_private_dir();
    let storage = TokenStorage::auto(dir.path());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let storage_copy = storage.clone();
        handles.push(thread::spawn(move || {
            let store = TokenStore::provision_or_load(&storage_copy)
                .expect("concurrent provision_or_load succeeds");
            store
                .export_for_authorized_peer()
                .expect("export token")
                .expose()
                .to_owned()
        }));
    }
    let tokens: Vec<String> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join provisioner thread"))
        .collect();
    let first = tokens.first().expect("at least one token");
    for token in &tokens {
        assert_eq!(
            token, first,
            "every concurrent creator must converge on the same published token"
        );
    }
}

#[test]
fn concurrent_token_store_repair_converges_on_corrupt_file() {
    let dir = short_private_dir();
    let token_path = dir.path().join(DEFAULT_TOKEN_FILENAME);
    seed_corrupt_token_file(&token_path);

    let storage = TokenStorage::auto(dir.path());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let storage_copy = storage.clone();
        handles.push(thread::spawn(move || {
            let store =
                TokenStore::provision_or_load(&storage_copy).expect("concurrent repair succeeds");
            store
                .export_for_authorized_peer()
                .expect("export repaired token")
                .expose()
                .to_owned()
        }));
    }
    let tokens: Vec<String> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join repairer thread"))
        .collect();
    let persisted = fs::read_to_string(&token_path).expect("read repaired token file");
    let expected = persisted.trim();
    assert_eq!(expected.len(), 64, "repaired token is 64-char hex");
    for token in &tokens {
        assert_eq!(
            token, expected,
            "every concurrent repairer must match the single persisted token on disk"
        );
    }
}

#[test]
fn bearer_token_validation_and_constant_time_eq() {
    assert!(
        BearerToken::try_new(String::new()).is_err(),
        "empty token rejected"
    );
    assert!(
        BearerToken::try_new("has space".to_owned()).is_err(),
        "space rejected"
    );
    assert!(
        BearerToken::try_new(format!("has{}newline", '\n')).is_err(),
        "newline rejected"
    );
    assert!(
        constant_time_str_eq("abc123", "abc123"),
        "equal strings match"
    );
    assert!(
        !constant_time_str_eq("abc123", "abc124"),
        "different byte rejected"
    );
    assert!(
        !constant_time_str_eq("abc123", "abc12"),
        "different length rejected"
    );
    assert!(!constant_time_str_eq("", ""), "empty strings rejected");
}

#[test]
fn token_export_server_serves_matching_peer_and_rejects_disallowed_peer() {
    let dir = short_private_dir();
    let store = TokenStore::ephemeral().expect("ephemeral token store");
    let expected = store
        .export_for_authorized_peer()
        .expect("read expected token")
        .expose()
        .to_owned();

    let allow_sock = dir.path().join("export-ok.sock");
    let allow_listener = bind_private_socket(&allow_sock).expect("bind allow export socket");
    let shutdown_ok = Shutdown::new();
    let stop_ok = shutdown_ok.clone();
    let store_ref = &store;
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let server = TokenExportServer::new(store_ref, PeerPolicy::SameUid);
            server
                .serve(&allow_listener, &stop_ok)
                .expect("export server exited cleanly");
        });
        let fetched = export_token_from_socket(&allow_sock, Duration::from_secs(3))
            .expect("authorized peer receives token");
        assert!(
            fetched.constant_time_eq(&expected),
            "exported token matches store"
        );
        shutdown_ok.request();
        handle.join().expect("join export server");
    });

    let deny_sock = dir.path().join("export-deny.sock");
    let deny_listener = bind_private_socket(&deny_sock).expect("bind deny export socket");
    let shutdown_deny = Shutdown::new();
    let stop_deny = shutdown_deny.clone();
    let foreign_uid = own_uid().saturating_add(4242);
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let server = TokenExportServer::new(store_ref, PeerPolicy::Uid(foreign_uid));
            server
                .serve(&deny_listener, &stop_deny)
                .expect("deny export server exited cleanly");
        });
        let err = export_token_from_socket(&deny_sock, Duration::from_secs(3))
            .expect_err("unauthorized peer must not receive token");
        assert!(
            matches!(err, TokenError::InvalidToken),
            "closed socket yields InvalidToken, got {err:?}"
        );
        shutdown_deny.request();
        handle.join().expect("join deny export server");
    });
}

#[rstest]
#[case::oversized(vec![b'a'; 600])]
#[case::invalid_utf8(vec![0xff, 0xfe, b'\n'])]
fn export_token_from_socket_rejects_malformed_payloads(#[case] payload: Vec<u8>) {
    let dir = short_private_dir();
    let sock = dir.path().join("bad-export.sock");
    let listener = bind_private_socket(&sock).expect("bind bad export socket");
    listener
        .set_nonblocking(false)
        .expect("blocking bad export listener");
    thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            let _ = stream.write_all(&payload);
        });
        let err = export_token_from_socket(&sock, Duration::from_secs(2))
            .expect_err("malformed payload must fail");
        assert!(matches!(err, TokenError::InvalidToken), "got {err:?}");
        handle.join().expect("join bad export server");
    });
}
