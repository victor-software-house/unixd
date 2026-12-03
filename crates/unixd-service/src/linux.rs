use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::formatdoc;
use unixd_os::private::{ensure_private_dir, remove_if_present};

use crate::{InstallError, InstallOptions, Service, absolute_env, run};

pub(crate) fn socket_dir(name: &str) -> Result<PathBuf, InstallError> {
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

fn quote_systemd(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    for ch in word.chars() {
        match ch {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

fn os_str_utf8(word: &OsStr) -> Result<&str, InstallError> {
    word.to_str()
        .ok_or_else(|| InstallError::NotUnicode(word.to_owned()))
}

pub(crate) fn render_units(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(String, String), InstallError> {
    let label = service.label();
    let mut exec = quote_systemd(os_str_utf8(program.as_os_str())?);
    for arg in args {
        exec.push(' ');
        exec.push_str(&quote_systemd(os_str_utf8(arg.as_os_str())?));
    }
    let socket_str = os_str_utf8(socket.as_os_str())?;
    let socket_unit = formatdoc! {"
        [Unit]
        Description={label} socket

        [Socket]
        ListenStream={socket_str}
        SocketMode=0600
        DirectoryMode=0700
        Accept=no
        TriggerLimitIntervalSec=2
        TriggerLimitBurst=200

        [Install]
        WantedBy=sockets.target
    "};
    let mut service_unit = formatdoc! {"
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
    if let Some(dir) = &options.working_dir {
        let dir_str = os_str_utf8(dir.as_os_str())?;
        let _ = writeln!(service_unit, "WorkingDirectory={}", quote_systemd(dir_str));
    }
    for (key, value) in &options.env {
        let pair = format!("{key}={value}");
        let _ = writeln!(service_unit, "Environment={}", quote_systemd(&pair));
    }
    Ok((socket_unit, service_unit))
}

pub(crate) fn install(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let (socket_unit, service_unit) = render_units(service, socket, program, args, options)?;
    if let Some(dir) = socket.parent() {
        ensure_private_dir(dir)?;
    }
    let label = service.label();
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

pub(crate) fn uninstall(service: &Service) -> Result<(), InstallError> {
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
