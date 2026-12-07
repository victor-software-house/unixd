//! `0600` atomic private file persistence and `/dev/urandom` hex token
//! generation for Linux and unsigned local dev/test macOS builds.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process;

use rustix::fs::{Mode, OFlags, open};
use unixd_os::private::{ensure_private_dir, read_private_file, sync_dir};
use unixd_secrets::Zeroize as _;

use super::{TOKEN_HEX_LEN, TOKEN_RANDOM_BYTES, TokenError};

const MAX_TOKEN_FILE_BYTES: u64 = 256;

/// Generates `byte_count` cryptographically random bytes from `/dev/urandom`
/// encoded as lowercase hexadecimal.
pub(crate) fn generate_random_hex(byte_count: usize) -> io::Result<String> {
    let mut raw = vec![0_u8; byte_count];
    File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let mut hex = String::with_capacity(byte_count * 2);
    for byte in &raw {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    raw.zeroize();
    Ok(hex)
}

fn read_valid_token(path: &Path) -> Result<Option<String>, TokenError> {
    let Some((bytes, _meta)) = read_private_file(path, MAX_TOKEN_FILE_BYTES)? else {
        return Ok(None);
    };
    match String::from_utf8(bytes) {
        Ok(mut text) => {
            let trimmed = text.trim().to_owned();
            text.zeroize();
            Ok(is_valid_token_text(&trimmed).then_some(trimmed))
        }
        Err(error) => {
            let mut invalid = error.into_bytes();
            invalid.zeroize();
            Ok(None)
        }
    }
}

pub(super) fn load_or_create_private_file(path: &Path) -> Result<String, TokenError> {
    let Some(parent) = path.parent() else {
        return Err(TokenError::UnsafePath);
    };
    ensure_private_dir(parent)?;
    if let Some(existing) = read_valid_token(path)? {
        return Ok(existing);
    }

    let mut fresh = generate_random_hex(TOKEN_RANDOM_BYTES)?;
    let mut payload = format!("{fresh}\n");
    let tmp_path = write_temp_private_file(parent, payload.as_bytes());
    payload.zeroize();
    let tmp_path = tmp_path?;

    // Publish with `hard_link` so concurrent creators never overwrite a peer's
    // already-published token; losers re-read the winning token from disk.
    let link_res = fs::hard_link(&tmp_path, path);
    let _ = fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => {
            sync_dir(parent)?;
            Ok(fresh)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if let Some(winner) = read_valid_token(path)? {
                fresh.zeroize();
                return Ok(winner);
            }
            let mut replacement = format!("{fresh}\n");
            let res = write_private_file_atomic(path, replacement.as_bytes());
            replacement.zeroize();
            res?;
            Ok(fresh)
        }
        Err(error) => {
            fresh.zeroize();
            Err(TokenError::Io(error))
        }
    }
}

fn write_temp_private_file(parent: &Path, bytes: &[u8]) -> Result<PathBuf, TokenError> {
    let suffix = generate_random_hex(8)?;
    let tmp_name = format!(".unixd-mcp-{}-{suffix}.tmp", process::id());
    let tmp_path = parent.join(tmp_name);
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let fd = open(&tmp_path, flags, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?;
    let mut file = File::from(fd);
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(TokenError::Io(error));
    }
    Ok(tmp_path)
}

/// Atomically writes `bytes` to a `0600` regular file at `path` via an
/// `O_CREAT | O_EXCL | O_NOFOLLOW` sibling temp file + `sync_all` + `rename` +
/// `sync_dir`.
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), TokenError> {
    let Some(parent) = path.parent() else {
        return Err(TokenError::UnsafePath);
    };
    ensure_private_dir(parent)?;
    let tmp_path = write_temp_private_file(parent, bytes)?;
    if let Err(error) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(TokenError::Io(error));
    }
    sync_dir(parent)?;
    Ok(())
}

pub(super) fn is_valid_token_text(text: &str) -> bool {
    text.len() >= TOKEN_HEX_LEN && text.bytes().all(|byte| byte.is_ascii_graphic())
}
