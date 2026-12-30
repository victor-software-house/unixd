use std::{env, ffi::OsString, path::Path};

#[cfg(target_os = "macos")]
use plist::Value;
#[cfg(target_os = "linux")]
use rstest::rstest;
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

#[test]
fn install_error_command_display_formats_stderr() {
    let bare = InstallError::Command {
        argv: vec!["systemctl".to_owned(), "--user".to_owned()],
        status: "exit status: 1".to_owned(),
        stderr: String::new(),
    };
    assert_eq!(
        bare.to_string(),
        "`systemctl --user` failed (exit status: 1)"
    );

    let with_stderr = InstallError::Command {
        argv: vec!["systemctl".to_owned(), "--user".to_owned()],
        status: "exit status: 1".to_owned(),
        stderr: "unit not found".to_owned(),
    };
    assert_eq!(
        with_stderr.to_string(),
        "`systemctl --user` failed (exit status: 1): unit not found"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_units_render_named_sockets_env_working_dir_and_restart_limits() {
    use indoc::indoc;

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
    assert_eq!(
        socket_unit,
        indoc! {"
            [Unit]
            Description=tether-v1 (Listener) socket

            [Socket]
            ListenStream=/run/user/1000/tether/tether-v1.sock
            FileDescriptorName=Listener
            SocketMode=0600
            DirectoryMode=0700
            Accept=no
            TriggerLimitIntervalSec=2
            TriggerLimitBurst=200

            [Install]
            WantedBy=sockets.target
        "}
    );
    assert_eq!(
        service_unit,
        indoc! {r#"
            [Unit]
            Description=tether-v1
            Requires=tether-v1.socket
            After=tether-v1.socket
            StartLimitIntervalSec=10
            StartLimitBurst=100

            [Service]
            ExecStart="/usr/local/bin/tether" "serve"
            StandardOutput=journal
            StandardError=journal
            WorkingDirectory=/srv/tether
            Environment="FOO=a$b%%c"
            Environment="PATH=/usr/local/bin:/usr/bin"
        "#}
    );
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_units_render_multi_socket_unit_set() {
    use indoc::indoc;

    let service = Service::new("tether", Protocol::new(1));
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
    assert_eq!(
        socket_units[0].1,
        indoc! {"
            [Unit]
            Description=tether-v1 (rpc) socket

            [Socket]
            ListenStream=/run/user/1000/tether/tether-rpc.sock
            FileDescriptorName=rpc
            SocketMode=0600
            DirectoryMode=0700
            Accept=no
            TriggerLimitIntervalSec=2
            TriggerLimitBurst=200

            [Install]
            WantedBy=sockets.target
        "}
    );
    assert_eq!(socket_units[1].0, "tether-v1-mcp.socket");
    assert_eq!(
        socket_units[1].1,
        indoc! {"
            [Unit]
            Description=tether-v1 (mcp) socket

            [Socket]
            Service=tether-v1.service
            ListenStream=/run/user/1000/tether/tether-mcp.sock
            FileDescriptorName=mcp
            SocketMode=0600
            DirectoryMode=0700
            Accept=no
            TriggerLimitIntervalSec=2
            TriggerLimitBurst=200

            [Install]
            WantedBy=sockets.target
        "}
    );
    assert_eq!(
        multi_service,
        indoc! {r#"
            [Unit]
            Description=tether-v1
            Requires=tether-v1.socket tether-v1-mcp.socket
            After=tether-v1.socket tether-v1-mcp.socket
            StartLimitIntervalSec=10
            StartLimitBurst=100

            [Service]
            ExecStart="/usr/local/bin/tether" "serve"
            StandardOutput=journal
            StandardError=journal
        "#}
    );
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_units_reject_invalid_values() {
    use indoc::indoc;

    let service = Service::new("tether", Protocol::new(1));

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
    let bad = InstallOptions::new().env(
        "BAD",
        indoc! {"
            ok
            ExecStartPre=/bin/evil
        "},
    );
    let err = unixd_service::render_systemd_units(
        &service,
        Path::new("/run/user/1000/tether/tether-v1.sock"),
        Path::new("/usr/local/bin/tether"),
        &[],
        &bad,
    )
    .unwrap_err();
    assert!(matches!(err, InstallError::InvalidUnitValue(_)));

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

#[cfg(target_os = "linux")]
#[rstest]
#[case::path_traversal("../escape")]
#[case::percent("demo%n")]
#[case::trailing_at("demo@")]
#[case::leading_at("@demo")]
#[case::hidden(".hidden")]
fn systemd_units_reject_invalid_service_name(#[case] bad_name: &str) {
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

#[cfg(target_os = "linux")]
#[test]
fn systemd_units_reject_overlong_service_name() {
    let bad_label = Service::new("a".repeat(250), Protocol::new(1));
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
    let dict = Value::from_reader_xml(xml.as_bytes())
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert!(!dict.contains_key("inetdCompatibility"));
    let sockets = dict.get("Sockets").unwrap().as_dictionary().unwrap();
    let listener = sockets.get("Listener").unwrap().as_dictionary().unwrap();
    assert_eq!(
        listener.get("SockFamily").unwrap().as_string(),
        Some("Unix")
    );
    assert_eq!(
        dict.get("ProcessType").unwrap().as_string(),
        Some("Interactive")
    );
    assert_eq!(
        dict.get("EnablePressuredExit").unwrap().as_boolean(),
        Some(true)
    );
    assert_eq!(
        dict.get("EnableTransactions").unwrap().as_boolean(),
        Some(true)
    );
    let env_vars = dict
        .get("EnvironmentVariables")
        .unwrap()
        .as_dictionary()
        .unwrap();
    assert_eq!(
        env_vars.get("PATH").unwrap().as_string(),
        Some("/usr/local/bin:/usr/bin")
    );
    assert_eq!(
        dict.get("WorkingDirectory").unwrap().as_string(),
        Some("/tmp")
    );
    assert_eq!(
        dict.get("StandardOutPath").unwrap().as_string(),
        Some("/tmp/out.log")
    );
    assert_eq!(
        dict.get("StandardErrorPath").unwrap().as_string(),
        Some("/tmp/err.log")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn launchd_plist_renders_custom_qos_multi_sockets_and_sm_status() {
    let service = Service::new("tether", Protocol::new(1));

    // Custom QoS, disabled pressured exit, bundle ID, and multiple named
    // sockets.
    let custom = InstallOptions::new()
        .with_process_type(ProcessType::Background)
        .without_pressured_exit()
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
    let custom_dict = Value::from_reader_xml(custom_xml.as_bytes())
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert_eq!(
        custom_dict.get("ProcessType").unwrap().as_string(),
        Some("Background")
    );
    assert!(!custom_dict.contains_key("EnablePressuredExit"));
    assert!(!custom_dict.contains_key("EnableTransactions"));
    let bundle_ids = custom_dict
        .get("AssociatedBundleIdentifiers")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        bundle_ids,
        &[Value::String("com.example.tether".to_owned())]
    );
    let custom_sockets = custom_dict.get("Sockets").unwrap().as_dictionary().unwrap();
    assert!(custom_sockets.contains_key("rpc"));
    assert!(custom_sockets.contains_key("mcp"));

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
    let no_qos_dict = Value::from_reader_xml(no_qos_xml.as_bytes())
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert!(!no_qos_dict.contains_key("ProcessType"));

    // Objective-C SMAppService shim status queries execute cleanly.
    let _ = unixd_service::bundled_agent_status("com.example.nonexistent.plist");
    let _ = unixd_service::legacy_plist_status(Path::new("/tmp/nonexistent-unixd-agent.plist"));
}
