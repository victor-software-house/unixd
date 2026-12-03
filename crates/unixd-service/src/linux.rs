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

fn check_single_line(field: &str, value: &str) -> Result<(), InstallError> {
    if value.contains(['\n', '\r', '\0']) {
        return Err(InstallError::InvalidUnitValue(field.to_owned()));
    }
    Ok(())
}

/// Quotes one `ExecStart=` argument (escaping `\`, `"`, `%`, and `$`).
fn quote_exec_arg(word: &str) -> Result<String, InstallError> {
    check_single_line("ExecStart", word)?;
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
    Ok(quoted)
}

/// Quotes one `Environment=` `KEY=VALUE` pair. systemd does not perform `$`
/// variable expansion inside `Environment=`, so only `\`, `"`, and `%` are
/// escaped and newlines/NULs are rejected.
fn quote_env_pair(key: &str, value: &str) -> Result<String, InstallError> {
    if key.is_empty() || key.contains(['=', '\n', '\r', '\0']) {
        return Err(InstallError::InvalidUnitValue("Environment".to_owned()));
    }
    check_single_line("Environment", value)?;
    let mut quoted = String::with_capacity(key.len() + value.len() + 3);
    quoted.push('"');
    for ch in key.chars().chain(['=']).chain(value.chars()) {
        match ch {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

/// Formats a plain systemd path directive (`ListenStream=` /
/// `WorkingDirectory=`), rejecting newlines/NULs, leading/trailing whitespace,
/// and doubling `%`.
fn escape_unit_path(field: &str, path: &Path) -> Result<String, InstallError> {
    let text = os_str_utf8(path.as_os_str())?;
    check_single_line(field, text)?;
    if text.trim() != text {
        return Err(InstallError::InvalidUnitValue(field.to_owned()));
    }
    Ok(text.replace('%', "%%"))
}

const MAX_UNIT_NAME_BYTES: usize = 255;

fn check_label(label: &str) -> Result<(), InstallError> {
    if label.is_empty()
        || label.starts_with('.')
        || label.contains("..")
        || label.len() + ".service".len() > MAX_UNIT_NAME_BYTES
        || !label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '.' | '-'))
    {
        return Err(InstallError::InvalidUnitValue("Label".to_owned()));
    }
    Ok(())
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
    check_label(&label)?;
    let mut exec = quote_exec_arg(os_str_utf8(program.as_os_str())?)?;
    for arg in args {
        exec.push(' ');
        exec.push_str(&quote_exec_arg(os_str_utf8(arg.as_os_str())?)?);
    }
    let socket_str = escape_unit_path("ListenStream", socket)?;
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
        let escaped = escape_unit_path("WorkingDirectory", dir)?;
        let _ = writeln!(service_unit, "WorkingDirectory={escaped}");
    }
    for (key, value) in &options.env {
        let escaped = quote_env_pair(key, value)?;
        let _ = writeln!(service_unit, "Environment={escaped}");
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
