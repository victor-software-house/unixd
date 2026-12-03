use std::ffi::OsString;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{io, iter, thread};

use serde::Serialize;

use super::{InstallError, InstallOptions, Service, absolute_env, remove_if_present, run};
use crate::platform::sys::own_uid;

#[derive(Serialize)]
struct Agent<'a> {
    #[serde(rename = "Label")]
    label: &'a str,
    #[serde(rename = "ProgramArguments")]
    program_arguments: Vec<&'a str>,
    #[serde(rename = "Sockets")]
    sockets: Sockets<'a>,
    #[serde(rename = "inetdCompatibility")]
    inetd_compatibility: Inetd,
    #[serde(rename = "ThrottleInterval")]
    throttle_interval: u32,
    #[serde(rename = "StandardOutPath", skip_serializing_if = "Option::is_none")]
    stdout_path: Option<&'a Path>,
    #[serde(rename = "StandardErrorPath", skip_serializing_if = "Option::is_none")]
    stderr_path: Option<&'a Path>,
}

#[derive(Serialize)]
struct Sockets<'a> {
    #[serde(rename = "Listener")]
    listener: Listener<'a>,
}

#[derive(Serialize)]
struct Listener<'a> {
    #[serde(rename = "SockPathName")]
    path: &'a Path,
    #[serde(rename = "SockPathMode")]
    mode: u32,
}

#[derive(Serialize)]
struct Inetd {
    #[serde(rename = "Wait")]
    wait: bool,
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

pub(super) fn socket_dir(name: &str) -> Result<PathBuf, InstallError> {
    Ok(absolute_env("HOME")?
        .join("Library")
        .join("Application Support")
        .join(name))
}

fn plist_path(service: &Service) -> Result<PathBuf, InstallError> {
    Ok(absolute_env("HOME")?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", service.label())))
}

fn domain() -> String {
    format!("gui/{}", own_uid())
}

fn loaded(service: &Service) -> bool {
    Command::new("launchctl")
        .arg("print")
        .arg(format!("{}/{}", domain(), service.label()))
        .output()
        .is_ok_and(|output| output.status.success())
}

fn bootout(service: &Service) -> Result<(), InstallError> {
    if !loaded(service) {
        return Ok(());
    }
    run(Command::new("launchctl")
        .arg("bootout")
        .arg(format!("{}/{}", domain(), service.label())))?;
    for _ in 0..50 {
        if !loaded(service) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(InstallError::Command {
        command: format!("launchctl bootout {}/{}", domain(), service.label()),
        stderr: "the job was still loaded after 5 seconds".to_owned(),
    })
}

pub(super) fn install(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let label = service.label();
    let program_arguments = iter::once(program.as_os_str())
        .chain(args.iter().map(OsString::as_os_str))
        .map(|word| {
            word.to_str()
                .ok_or_else(|| InstallError::NotUnicode(word.to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let agent = Agent {
        label: &label,
        program_arguments,
        sockets: Sockets {
            listener: Listener {
                path: socket,
                mode: 0o600,
            },
        },
        inetd_compatibility: Inetd { wait: true },
        throttle_interval: 1,
        stdout_path: options.stdout_log.as_deref(),
        stderr_path: options.stderr_log.as_deref(),
    };
    if let Some(dir) = socket.parent() {
        private_dir(dir)?;
    }
    let plist = plist_path(service)?;
    if let Some(dir) = plist.parent() {
        fs::create_dir_all(dir)?;
    }
    plist::to_file_xml(&plist, &agent)
        .map_err(|error| InstallError::Io(io::Error::other(error.to_string())))?;
    bootout(service)?;
    run(Command::new("launchctl")
        .arg("bootstrap")
        .arg(domain())
        .arg(&plist))?;
    await_socket(socket)
}

fn await_socket(socket: &Path) -> Result<(), InstallError> {
    let uid = own_uid();
    for _ in 0..50 {
        if fs::symlink_metadata(socket)
            .is_ok_and(|metadata| metadata.file_type().is_socket() && metadata.uid() == uid)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(InstallError::SocketNotReady(socket.to_owned()))
}

pub(super) fn uninstall(service: &Service) -> Result<(), InstallError> {
    bootout(service)?;
    remove_if_present(&plist_path(service)?)?;
    remove_if_present(&service.socket_path()?)?;
    Ok(())
}
