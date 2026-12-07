use std::env;
use std::ffi::OsString;
use std::path::Path;

#[cfg(target_os = "macos")]
use unixd_service::ProcessType;
use unixd_service::{InstallError, InstallOptions, Protocol, Service};

#[test]
fn service_label_carries_protocol_and_rejects_oversized_socket_path() {
    let service = Service::new("demo", Protocol::new(2));
    assert_eq!(service.label(), "demo-v2");
    if cfg!(target_os = "macos") || env::var_os("XDG_RUNTIME_DIR").is_some() {
        assert!(service.socket_path().unwrap().is_absolute());

        let huge = Service::new("a".repeat(120), Protocol::new(1));
        let err = unixd_service::install(
            &huge,
            Path::new("/usr/bin/true"),
            &[],
            &InstallOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, InstallError::SocketPathTooLong { path: _, limit: _ }),
            "expected SocketPathTooLong, got {err:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_units_render_named_sockets_env_working_dir_and_restart_limits() {
    let service = Service::new("tether", Protocol::new(1));
    let options = InstallOptions::new()
        .with_working_dir("/srv/tether")
        .env("PATH", "/usr/local/bin:/usr/bin")
        .env("FOO", "a$b%c");
    let (socket_unit, service_unit) = unixd_service::render_systemd_units(
        &service,
        Path::new("/run/user/1000/tether/tether-v1.sock"),
        Path::new("/usr/local/bin/tether"),
        &[OsString::from("serve")],
        &options,
    )
    .unwrap();
    assert!(socket_unit.contains("FileDescriptorName=Listener"));
    assert!(socket_unit.contains("TriggerLimitBurst=200"));
    assert!(socket_unit.contains("SocketMode=0600"));
    assert!(!service_unit.contains("StandardInput=socket"));
    assert!(service_unit.contains("StartLimitBurst=100"));
    assert!(service_unit.contains("WorkingDirectory=/srv/tether"));
    assert!(service_unit.contains(r#"Environment="PATH=/usr/local/bin:/usr/bin""#));
    assert!(service_unit.contains(r#"Environment="FOO=a$b%%c""#));

    // Multi-socket unit set emits distinct FileDescriptorName= units.
    let multi_opts = InstallOptions::new()
        .with_socket_name("rpc")
        .with_extra_socket("mcp", "/run/user/1000/tether/tether-mcp.sock");
    let (socket_units, multi_service) = unixd_service::render_systemd_unit_set(
        &service,
        Path::new("/run/user/1000/tether/tether-rpc.sock"),
        Path::new("/usr/local/bin/tether"),
        &[OsString::from("serve")],
        &multi_opts,
    )
    .unwrap();
    assert_eq!(socket_units.len(), 2);
    assert_eq!(socket_units[0].0, "tether-v1.socket");
    assert!(socket_units[0].1.contains("FileDescriptorName=rpc"));
    assert_eq!(socket_units[1].0, "tether-v1-mcp.socket");
    assert!(socket_units[1].1.contains("FileDescriptorName=mcp"));
    assert!(socket_units[1].1.contains("Service=tether-v1.service"));
    assert!(multi_service.contains("Requires=tether-v1.socket tether-v1-mcp.socket"));
    assert!(!multi_service.contains("StandardInput=socket"));

    // Duplicate extra socket name is rejected.
    let dup = InstallOptions::new()
        .with_socket_name("rpc")
        .with_extra_socket("rpc", "/run/user/1000/tether/dup.sock");
    assert!(matches!(
        unixd_service::render_systemd_unit_set(
            &service,
            Path::new("/run/user/1000/tether/tether-rpc.sock"),
            Path::new("/usr/local/bin/tether"),
            &[],
            &dup,
        ),
        Err(InstallError::InvalidUnitValue(_))
    ));

    // Embedded newline in Environment value is rejected to prevent directive
    // injection.
    let bad = InstallOptions::new().env("BAD", ["ok", "ExecStartPre=/bin/evil"].join("\n"));
    let err = unixd_service::render_systemd_units(
        &service,
        Path::new("/run/user/1000/tether/tether-v1.sock"),
        Path::new("/usr/local/bin/tether"),
        &[],
        &bad,
    )
    .unwrap_err();
    assert!(matches!(err, InstallError::InvalidUnitValue(_)));

    // Path traversal, specifier/template characters, hidden names, over-length
    // labels, and trailing whitespace in WorkingDirectory are rejected.
    let too_long = "a".repeat(250);
    for bad_name in [
        "../escape",
        "demo%n",
        "demo@",
        "@demo",
        ".hidden",
        &too_long,
    ] {
        let bad_label = Service::new(bad_name, Protocol::new(1));
        assert!(matches!(
            unixd_service::render_systemd_units(
                &bad_label,
                Path::new("/run/user/1000/x.sock"),
                Path::new("/usr/local/bin/tether"),
                &[],
                &InstallOptions::default(),
            ),
            Err(InstallError::InvalidUnitValue(_))
        ));
    }
    let bad_dir = InstallOptions::new().with_working_dir("/srv/tether ");
    assert!(matches!(
        unixd_service::render_systemd_units(
            &service,
            Path::new("/run/user/1000/tether/tether-v1.sock"),
            Path::new("/usr/local/bin/tether"),
            &[],
            &bad_dir,
        ),
        Err(InstallError::InvalidUnitValue(_))
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn launchd_plist_renders_named_sockets_qos_and_transactions() {
    let service = Service::new("tether", Protocol::new(1));
    let options = InstallOptions::new()
        .with_working_dir("/tmp")
        .with_stdout_log("/tmp/out.log")
        .with_stderr_log("/tmp/err.log")
        .env("PATH", "/usr/local/bin:/usr/bin");
    let xml = unixd_service::render_launchd_plist(
        &service,
        Path::new("/tmp/tether-v1.sock"),
        Path::new("/usr/local/bin/tether"),
        &[OsString::from("serve")],
        &options,
    )
    .unwrap();
    assert!(!xml.contains("inetdCompatibility"));
    assert!(xml.contains("<key>Listener</key>"));
    assert!(xml.contains("<key>SockFamily</key>"));
    assert!(xml.contains("<string>Unix</string>"));
    assert!(xml.contains("<key>ProcessType</key>"));
    assert!(xml.contains("<string>Interactive</string>"));
    assert!(xml.contains("<key>EnablePressuredExit</key>"));
    assert!(xml.contains("<key>EnableTransactions</key>"));
    assert!(xml.contains("EnvironmentVariables"));
    assert!(xml.contains("/usr/local/bin:/usr/bin"));
    assert!(xml.contains("WorkingDirectory"));
    assert!(xml.contains("StandardOutPath"));
    assert!(xml.contains("StandardErrorPath"));

    // Custom QoS, disabled pressured exit, bundle ID, and multiple named
    // sockets.
    let custom = InstallOptions::new()
        .with_process_type(ProcessType::Background)
        .with_pressured_exit(false)
        .with_associated_bundle_id("com.example.tether")
        .with_socket_name("rpc")
        .with_extra_socket("mcp", "/tmp/tether-mcp.sock");
    let custom_xml = unixd_service::render_launchd_plist(
        &service,
        Path::new("/tmp/tether-rpc.sock"),
        Path::new("/usr/local/bin/tether"),
        &[OsString::from("serve")],
        &custom,
    )
    .unwrap();
    assert!(custom_xml.contains("<string>Background</string>"));
    assert!(!custom_xml.contains("EnablePressuredExit"));
    assert!(!custom_xml.contains("EnableTransactions"));
    assert!(custom_xml.contains("AssociatedBundleIdentifiers"));
    assert!(custom_xml.contains("com.example.tether"));
    assert!(custom_xml.contains("<key>rpc</key>"));
    assert!(custom_xml.contains("<key>mcp</key>"));

    // Omitting ProcessType works.
    let no_qos = InstallOptions::new().without_process_type();
    let no_qos_xml = unixd_service::render_launchd_plist(
        &service,
        Path::new("/tmp/tether-v1.sock"),
        Path::new("/usr/local/bin/tether"),
        &[],
        &no_qos,
    )
    .unwrap();
    assert!(!no_qos_xml.contains("ProcessType"));

    // Objective-C SMAppService shim status queries execute cleanly.
    let _ = unixd_service::bundled_agent_status("com.example.nonexistent.plist");
    let _ = unixd_service::legacy_plist_status(Path::new("/tmp/nonexistent-unixd-agent.plist"));
}
