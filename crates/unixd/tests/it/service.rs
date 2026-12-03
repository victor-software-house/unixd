//! Service-manager unit path validation and label formatting.

use std::env;
use std::path::Path;
use std::process::Command;

use unixd::Protocol;
use unixd::service::{InstallError, InstallOptions, Service, install};

#[test]
fn service_label_carries_protocol_and_rejects_oversized_socket_path() {
    const NAME: &str = "service::service_label_carries_protocol_and_rejects_oversized_socket_path";
    if env::var_os("UNIXD_TEST_SERVICE_CHILD").is_some() {
        let service = Service::new("demo", Protocol::new(2));
        assert_eq!(service.label(), "demo-v2");
        assert!(service.socket_path().unwrap().is_absolute());

        let long_name = "a".repeat(120);
        let too_long = Service::new(long_name, Protocol::new(1));
        let err = install(
            &too_long,
            Path::new("/usr/bin/true"),
            &[],
            &InstallOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, InstallError::SocketPathTooLong { path: _, limit: _ }),
            "expected SocketPathTooLong, got {err:?}"
        );
        return;
    }

    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", NAME])
        .env("UNIXD_TEST_SERVICE_CHILD", "1")
        .env("HOME", "/tmp")
        .env("XDG_RUNTIME_DIR", "/tmp")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout} {stderr}");
    assert!(stdout.contains("1 passed"), "{stdout} {stderr}");
}
