use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::formatdoc;
use unixd_os::private::{ensure_private_dir, remove_if_present};

use crate::{InstallError, InstallOptions, Service, absolute_env, check_socket_name, run};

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

fn render_socket_unit(
    label: &str,
    fd_name: &str,
    socket: &Path,
    explicit_service: Option<&str>,
) -> Result<String, InstallError> {
    check_socket_name(fd_name)?;
    let socket_str = escape_unit_path("ListenStream", socket)?;
    let service_line =
        explicit_service.map_or_else(String::new, |svc| format!("Service={svc}.service\n"));
    Ok(formatdoc! {"
        [Unit]
        Description={label} ({fd_name}) socket

        [Socket]
        {service_line}ListenStream={socket_str}
        FileDescriptorName={fd_name}
        SocketMode=0600
        DirectoryMode=0700
        Accept=no
        TriggerLimitIntervalSec=2
        TriggerLimitBurst=200

        [Install]
        WantedBy=sockets.target
    "})
}

pub(crate) fn render_unit_set(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(Vec<(String, String)>, String), InstallError> {
    let label = service.label();
    check_label(&label)?;
    let mut exec = quote_exec_arg(os_str_utf8(program.as_os_str())?)?;
    for arg in args {
        exec.push(' ');
        exec.push_str(&quote_exec_arg(os_str_utf8(arg.as_os_str())?)?);
    }

    let primary_name = format!("{label}.socket");
    let primary_body = render_socket_unit(&label, &options.socket_name, socket, None)?;
    let mut socket_units = vec![(primary_name, primary_body)];

    for (fd_name, extra_path) in &options.extra_sockets {
        if fd_name == &options.socket_name {
            return Err(InstallError::InvalidUnitValue(
                "FileDescriptorName".to_owned(),
            ));
        }
        let unit_stem = format!("{label}-{fd_name}");
        check_label(&unit_stem)?;
        let unit_file = format!("{unit_stem}.socket");
        let unit_body = render_socket_unit(&label, fd_name, extra_path, Some(&label))?;
        socket_units.push((unit_file, unit_body));
    }

    let socket_unit_names: Vec<&str> = socket_units
        .iter()
        .map(|(file_name, _)| file_name.as_str())
        .collect();
    let requires_list = socket_unit_names.join(" ");

    let mut service_unit = formatdoc! {"
        [Unit]
        Description={label}
        Requires={requires_list}
        After={requires_list}
        StartLimitIntervalSec=10
        StartLimitBurst=100

        [Service]
        ExecStart={exec}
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
    Ok((socket_units, service_unit))
}

pub(crate) fn render_units(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(String, String), InstallError> {
    let (mut socket_units, service_unit) =
        render_unit_set(service, socket, program, args, options)?;
    let primary = socket_units
        .drain(..)
        .next()
        .map_or_else(String::new, |(_, body)| body);
    Ok((primary, service_unit))
}

pub(crate) fn install(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let (socket_units, service_unit) = render_unit_set(service, socket, program, args, options)?;
    if let Some(dir) = socket.parent() {
        ensure_private_dir(dir)?;
    }
    for extra_path in options.extra_sockets.values() {
        if let Some(dir) = extra_path.parent() {
            ensure_private_dir(dir)?;
        }
    }
    let label = service.label();
    let units = unit_dir()?;
    fs::create_dir_all(&units)?;
    for (file_name, body) in &socket_units {
        fs::write(units.join(file_name), body)?;
    }
    fs::write(units.join(format!("{label}.service")), service_unit)?;
    run(systemctl().arg("daemon-reload"))?;
    let mut enable = systemctl();
    enable.arg("enable").arg("--now");
    for (file_name, _) in &socket_units {
        enable.arg(file_name);
    }
    run(&mut enable)?;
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

pub(crate) fn list_owned_socket_units(units: &Path, label: &str) -> Vec<String> {
    let primary_socket = format!("{label}.socket");
    let extra_prefix = format!("{label}-");
    let owner_line = format!("Service={label}.service");
    let mut matching_sockets = Vec::new();
    if let Ok(entries) = fs::read_dir(units) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(text) = name.to_str()
                && (text == primary_socket
                    || (text.starts_with(&extra_prefix)
                        && text.ends_with(".socket")
                        && fs::read_to_string(entry.path())
                            .is_ok_and(|body| body.lines().any(|line| line == owner_line))))
            {
                matching_sockets.push(text.to_owned());
            }
        }
    }
    matching_sockets.sort();
    matching_sockets
}

pub(crate) fn uninstall(service: &Service) -> Result<(), InstallError> {
    let label = service.label();
    let units = unit_dir()?;
    let matching_sockets = list_owned_socket_units(&units, &label);
    if !matching_sockets.is_empty() {
        let mut disable = systemctl();
        disable.arg("disable").arg("--now");
        for sock_unit in &matching_sockets {
            disable.arg(sock_unit);
        }
        disable.arg(format!("{label}.service"));
        run(&mut disable)?;
    }
    for sock_unit in &matching_sockets {
        remove_if_present(&units.join(sock_unit))?;
    }
    remove_if_present(&units.join(format!("{label}.service")))?;
    remove_if_present(&service.socket_path()?)?;
    run(systemctl().arg("daemon-reload"))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn list_owned_socket_units_ignores_sibling_services_with_shared_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("tether-v1.socket"), "[Socket]\n").expect("primary");
        fs::write(
            dir.path().join("tether-v1-mcp.socket"),
            indoc! {"
                [Socket]
                Service=tether-v1.service
            "},
        )
        .expect("owned extra");
        fs::write(
            dir.path().join("tether-v1-mcp-v1.socket"),
            indoc! {"
                [Socket]
                Service=tether-v1-mcp-v1.service
            "},
        )
        .expect("sibling service primary");

        let owned = list_owned_socket_units(dir.path(), "tether-v1");
        assert_eq!(
            owned,
            vec![
                "tether-v1-mcp.socket".to_owned(),
                "tether-v1.socket".to_owned(),
            ],
            "only the primary socket and extra sockets pointing at Service=tether-v1.service match"
        );
    }
}
