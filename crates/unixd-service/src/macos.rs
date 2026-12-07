use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{fs, iter, thread};

use serde::Serialize;
use unixd_os::identity::own_uid;
use unixd_os::private::{ensure_private_dir, remove_if_present};

use crate::sm_app_service::{ServiceStatus, legacy_plist_status};
use crate::{
    InstallError, InstallOptions, ProcessType, Service, absolute_env, check_socket_name, run,
};

#[derive(Serialize)]
struct Agent<'a> {
    #[serde(rename = "Label")]
    label: &'a str,
    #[serde(rename = "ProgramArguments")]
    program_arguments: Vec<&'a str>,
    #[serde(rename = "Sockets")]
    sockets: BTreeMap<&'a str, Listener<'a>>,
    #[serde(rename = "ThrottleInterval")]
    throttle_interval: u32,
    #[serde(rename = "ProcessType", skip_serializing_if = "Option::is_none")]
    process_type: Option<&'a str>,
    #[serde(
        rename = "EnablePressuredExit",
        skip_serializing_if = "Option::is_none"
    )]
    enable_pressured_exit: Option<bool>,
    #[serde(rename = "EnableTransactions", skip_serializing_if = "Option::is_none")]
    enable_transactions: Option<bool>,
    #[serde(
        rename = "AssociatedBundleIdentifiers",
        skip_serializing_if = "<[String]>::is_empty"
    )]
    associated_bundle_identifiers: &'a [String],
    #[serde(rename = "WorkingDirectory", skip_serializing_if = "Option::is_none")]
    working_dir: Option<&'a str>,
    #[serde(rename = "StandardOutPath", skip_serializing_if = "Option::is_none")]
    stdout_path: Option<&'a str>,
    #[serde(rename = "StandardErrorPath", skip_serializing_if = "Option::is_none")]
    stderr_path: Option<&'a str>,
    #[serde(
        rename = "EnvironmentVariables",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    env: &'a BTreeMap<String, String>,
}

#[derive(Serialize)]
struct Listener<'a> {
    #[serde(rename = "SockFamily")]
    family: &'static str,
    #[serde(rename = "SockPathName")]
    path: &'a str,
    #[serde(rename = "SockPathMode")]
    mode: u32,
}

pub(crate) fn socket_dir(name: &str) -> Result<PathBuf, InstallError> {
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
    let target = format!("{}/{}", domain(), service.label());
    run(Command::new("launchctl").arg("bootout").arg(&target))?;
    for _ in 0..50 {
        if !loaded(service) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(InstallError::Command {
        argv: vec!["launchctl".to_owned(), "bootout".to_owned(), target],
        status: "timed out".to_owned(),
        stderr: "the job was still loaded after 5 seconds".to_owned(),
    })
}

fn path_str(path: &Path) -> Result<&str, InstallError> {
    path.to_str()
        .ok_or_else(|| InstallError::NotUnicode(path.as_os_str().to_owned()))
}

fn build_agent<'a>(
    label: &'a str,
    socket: &'a Path,
    program: &'a Path,
    args: &'a [OsString],
    options: &'a InstallOptions,
) -> Result<Agent<'a>, InstallError> {
    let program_arguments = iter::once(program.as_os_str())
        .chain(args.iter().map(OsString::as_os_str))
        .map(|word| {
            word.to_str()
                .ok_or_else(|| InstallError::NotUnicode(word.to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    check_socket_name(&options.socket_name)?;
    let mut sockets = BTreeMap::new();
    sockets.insert(
        options.socket_name.as_str(),
        Listener {
            family: "Unix",
            path: path_str(socket)?,
            mode: 0o600,
        },
    );
    for (name, extra_path) in &options.extra_sockets {
        check_socket_name(name)?;
        if name == &options.socket_name {
            return Err(InstallError::InvalidUnitValue("Sockets".to_owned()));
        }
        sockets.insert(
            name.as_str(),
            Listener {
                family: "Unix",
                path: path_str(extra_path)?,
                mode: 0o600,
            },
        );
    }
    let working_dir = options.working_dir.as_deref().map(path_str).transpose()?;
    let stdout_path = options.stdout_log.as_deref().map(path_str).transpose()?;
    let stderr_path = options.stderr_log.as_deref().map(path_str).transpose()?;
    Ok(Agent {
        label,
        program_arguments,
        sockets,
        throttle_interval: 1,
        process_type: options.process_type.map(ProcessType::as_str),
        enable_pressured_exit: options.pressured_exit.then_some(true),
        enable_transactions: options.pressured_exit.then_some(true),
        associated_bundle_identifiers: &options.associated_bundle_identifiers,
        working_dir,
        stdout_path,
        stderr_path,
        env: &options.env,
    })
}

pub(crate) fn render_plist_xml(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<String, InstallError> {
    let label = service.label();
    let agent = build_agent(&label, socket, program, args, options)?;
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &agent).map_err(|error| InstallError::Plist(Box::new(error)))?;
    String::from_utf8(xml).map_err(|error| InstallError::Plist(Box::new(error)))
}

pub(crate) fn install(
    service: &Service,
    socket: &Path,
    program: &Path,
    args: &[OsString],
    options: &InstallOptions,
) -> Result<(), InstallError> {
    let xml = render_plist_xml(service, socket, program, args, options)?;
    if let Some(dir) = socket.parent() {
        ensure_private_dir(dir)?;
    }
    for extra_path in options.extra_sockets.values() {
        if let Some(dir) = extra_path.parent() {
            ensure_private_dir(dir)?;
        }
    }
    let plist = plist_path(service)?;
    if let Some(dir) = plist.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&plist, xml)?;
    bootout(service)?;
    if let Err(error) = run(Command::new("launchctl")
        .arg("bootstrap")
        .arg(domain())
        .arg(&plist))
    {
        if legacy_plist_status(&plist) == ServiceStatus::RequiresApproval {
            return Err(InstallError::ApprovalRequired {
                label: service.label(),
            });
        }
        return Err(error);
    }
    await_socket(socket)?;
    for extra_path in options.extra_sockets.values() {
        await_socket(extra_path)?;
    }
    Ok(())
}

fn await_socket(socket: &Path) -> Result<(), InstallError> {
    let uid = own_uid();
    for _ in 0..50 {
        if fs::symlink_metadata(socket)
            .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == uid)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(InstallError::SocketNotReady(socket.to_owned()))
}

pub(crate) fn uninstall(service: &Service) -> Result<(), InstallError> {
    bootout(service)?;
    remove_if_present(&plist_path(service)?)?;
    remove_if_present(&service.socket_path()?)?;
    Ok(())
}
