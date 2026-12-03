use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::formatdoc;

use super::{InstallError, InstallOptions, Service, absolute_env, remove_if_present, run};

pub(super) fn socket_dir(name: &str) -> Result<PathBuf, InstallError> {
    Ok(absolute_env("XDG_RUNTIME_DIR")?.join(name))
}

fn unit_dir() -> Result<PathBuf, InstallError> {
    let config = absolute_env("XDG_CONFIG_HOME")
        .or_else(|_| absolute_env("HOME").map(|home| home.join(".config")))?;
    Ok(config.join("systemd").join("user"))
}

fn systemctl() -> Command {
    let mut command = Command::new("systemctl");
    command.arg("--user");
    command
}

fn quote(word: &OsStr) -> String {
    let mut quoted = String::from(r#"""#);
    for character in String::from_utf8_lossy(word.as_bytes()).chars() {
        match character {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

pub(super) fn install(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    _options: &InstallOptions,
) -> Result<(), InstallError> {
    let label = service.label();
    let mut exec = quote(program.as_os_str());
    for arg in args {
        exec.push(' ');
        exec.push_str(&quote(arg));
    }
    let socket_unit = formatdoc! {"
        [Unit]
        Description={label} socket

        [Socket]
        ListenStream={socket}
        SocketMode=0600
        DirectoryMode=0700
        Accept=no
        TriggerLimitIntervalSec=2
        TriggerLimitBurst=200

        [Install]
        WantedBy=sockets.target
    ", socket = socket.display()};
    let service_unit = formatdoc! {"
        [Unit]
        Description={label}
        Requires={label}.socket
        StartLimitIntervalSec=10
        StartLimitBurst=100

        [Service]
        ExecStart={exec}
        StandardInput=socket
        StandardOutput=journal
        StandardError=journal
    "};
    let units = unit_dir()?;
    fs::create_dir_all(&units)?;
    fs::write(units.join(format!("{label}.socket")), socket_unit)?;
    fs::write(units.join(format!("{label}.service")), service_unit)?;
    run(systemctl().arg("daemon-reload"))?;
    run(systemctl()
        .arg("enable")
        .arg("--now")
        .arg(format!("{label}.socket")))?;
    let active = systemctl()
        .arg("is-active")
        .arg("--quiet")
        .arg(format!("{label}.service"))
        .status()
        .is_ok_and(|status| status.success());
    if active {
        run(systemctl().arg("restart").arg(format!("{label}.service")))?;
    }
    Ok(())
}

pub(super) fn uninstall(service: &Service) -> Result<(), InstallError> {
    let label = service.label();
    let units = unit_dir()?;
    let socket_unit = units.join(format!("{label}.socket"));
    if socket_unit.exists() {
        run(systemctl()
            .arg("disable")
            .arg("--now")
            .arg(format!("{label}.socket"))
            .arg(format!("{label}.service")))?;
    }
    remove_if_present(&socket_unit)?;
    remove_if_present(&units.join(format!("{label}.service")))?;
    remove_if_present(&service.socket_path()?)?;
    run(systemctl().arg("daemon-reload"))
}
