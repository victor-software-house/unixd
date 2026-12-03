//! `sun_path`-safe per-user runtime directories, keyed multi-instance socket
//! paths, and default cache roots.

use std::collections::BTreeMap;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::{env, fmt, fs, io};

use crate::identity::own_uid;

/// Maximum usable Unix domain socket `sun_path` length (excluding trailing
/// NUL).
#[cfg(target_os = "macos")]
pub const MAX_SOCKET_PATH: usize = 103;

/// Maximum usable Unix domain socket `sun_path` length (excluding trailing
/// NUL).
#[cfg(target_os = "linux")]
pub const MAX_SOCKET_PATH: usize = 107;

/// Reserve budget for `<16-hex>-<socket_name>` inside a [`RuntimeDir`].
const KEYED_SOCKET_HEADROOM: usize = 36;

/// Environment inputs that determine where a per-user daemon's runtime
/// directory lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeEnv {
    /// `$XDG_RUNTIME_DIR` when set and non-empty.
    pub xdg_runtime_dir: Option<PathBuf>,
    /// Temporary directory (`$TMPDIR`, or platform user temp dir).
    pub tmpdir: PathBuf,
    /// Effective user ID of the process.
    pub euid: u32,
}

impl RuntimeEnv {
    /// Reads the current process environment and effective UID.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            xdg_runtime_dir: env::var_os("XDG_RUNTIME_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
            tmpdir: env::temp_dir(),
            euid: own_uid(),
        }
    }

    /// Reads runtime paths from a caller-supplied environment lookup (useful
    /// when resolving the socket path for another invocation's environment or
    /// in deterministic tests).
    #[must_use]
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let xdg_runtime_dir = get("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let tmpdir = get("TMPDIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(default_tmpdir);
        Self {
            xdg_runtime_dir,
            tmpdir,
            euid: own_uid(),
        }
    }
}

/// Deterministic 16-hex-character key derived from named scope fields (such as
/// profile, config flags, or account) for multi-instance daemons.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SocketKey {
    digest: String,
}

impl SocketKey {
    /// Starts building a [`SocketKey`].
    #[must_use]
    pub const fn builder() -> SocketKeyBuilder {
        SocketKeyBuilder {
            parts: BTreeMap::new(),
        }
    }

    /// Returns the 16-character lowercase hex prefix identifying this key.
    #[must_use]
    pub fn digest(&self) -> &str {
        &self.digest
    }
}

impl fmt::Display for SocketKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.digest)
    }
}

/// Collects ordered key-value parts into a deterministic [`SocketKey`].
#[derive(Clone, Debug, Default)]
pub struct SocketKeyBuilder {
    parts: BTreeMap<String, String>,
}

impl SocketKeyBuilder {
    /// Inserts or replaces one named part.
    #[must_use]
    pub fn part(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.parts.insert(name.into(), value.into());
        self
    }

    /// Inserts an optional part when `Some`.
    #[must_use]
    pub fn optional_part(
        mut self,
        name: impl Into<String>,
        value: Option<impl Into<String>>,
    ) -> Self {
        if let Some(value) = value {
            self.parts.insert(name.into(), value.into());
        }
        self
    }

    /// Finalizes the sorted, length-prefixed parts into a 16-hex [`SocketKey`].
    #[must_use]
    pub fn build(self) -> SocketKey {
        let mut hasher = Fnv1a64::new();
        hasher.write_field(b"unixd-socket-key-v1");
        for (name, value) in &self.parts {
            hasher.write_field(name.as_bytes());
            hasher.write_field(value.as_bytes());
        }
        SocketKey {
            digest: format!("{:016x}", hasher.finish()),
        }
    }
}

/// A resolved per-user runtime directory guaranteed to leave room inside the
/// platform `sun_path` limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDir {
    path: PathBuf,
}

impl RuntimeDir {
    /// Resolves the runtime directory for `app` using the current process
    /// environment.
    #[must_use]
    pub fn from_process(app: &str) -> Self {
        Self::resolve(app, &RuntimeEnv::from_process())
    }

    /// Resolves the runtime directory for `app` from `env`:
    /// `$XDG_RUNTIME_DIR/<app>` when set, else `<tmpdir>/<app>-<euid>`.
    ///
    /// If `<dir>/<socket>` would exceed [`MAX_SOCKET_PATH`] (common with
    /// macOS's long per-user `TMPDIR`), falls back to
    /// `/tmp/<app>-<euid>/<8-hex-hash>` so socket binding always fits.
    #[must_use]
    pub fn resolve(app: &str, env: &RuntimeEnv) -> Self {
        let preferred = env.xdg_runtime_dir.as_ref().map_or_else(
            || env.tmpdir.join(format!("{app}-{}", env.euid)),
            |xdg| xdg.join(app),
        );
        if fits_budget(&preferred, KEYED_SOCKET_HEADROOM) {
            return Self { path: preferred };
        }
        let mut hasher = Fnv1a64::new();
        hasher.write_field(preferred.as_os_str().as_encoded_bytes());
        let short = format!("{:016x}", hasher.finish());
        let fallback = PathBuf::from("/tmp")
            .join(format!("{app}-{}", env.euid))
            .join(&short[..8]);
        Self { path: fallback }
    }

    /// Returns the resolved runtime directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the socket path for a single-instance daemon
    /// (`<dir>/<file_name>`).
    #[must_use]
    pub fn socket(&self, file_name: &str) -> PathBuf {
        self.path.join(file_name)
    }

    /// Returns the socket path for a keyed daemon instance
    /// (`<dir>/<key>-<suffix>`).
    #[must_use]
    pub fn socket_for(&self, key: &SocketKey, suffix: &str) -> PathBuf {
        self.path.join(format!("{}-{suffix}", key.digest()))
    }

    /// Lists existing Unix socket files inside this runtime directory whose
    /// file names end with `suffix`, sorted deterministically by path.
    ///
    /// Returns an empty list if the directory does not exist yet.
    ///
    /// # Errors
    ///
    /// Returns an OS I/O error if the directory exists but cannot be read.
    pub fn list_sockets(&self, suffix: &str) -> io::Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut sockets = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let matches_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix));
            if !matches_name {
                continue;
            }
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_socket()) {
                sockets.push(path);
            }
        }
        sockets.sort();
        Ok(sockets)
    }
}

/// Default per-user cache root for `app`: `~/Library/Caches/<app>` on macOS,
/// and `$XDG_CACHE_HOME/<app>` or `~/.cache/<app>` on Linux.
///
/// Ignores unset or relative environment variables and returns `None` when no
/// absolute base path is available.
#[must_use]
pub fn default_cache_root(app: &str) -> Option<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let base = if cfg!(target_os = "macos") {
        home?.join("Library").join("Caches")
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home.map(|home| home.join(".cache")))?
    };
    Some(base.join(app))
}

fn fits_budget(dir: &Path, socket_name_len: usize) -> bool {
    dir.as_os_str()
        .len()
        .saturating_add(1)
        .saturating_add(socket_name_len)
        <= MAX_SOCKET_PATH
}

#[cfg(target_os = "macos")]
fn default_tmpdir() -> PathBuf {
    darwin_user_temp_dir().unwrap_or_else(|| PathBuf::from("/tmp"))
}

#[cfg(not(target_os = "macos"))]
fn default_tmpdir() -> PathBuf {
    PathBuf::from("/tmp")
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "macOS exposes the per-user temp dir without reading TMPDIR via confstr(_CS_DARWIN_USER_TEMP_DIR)"
)]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    use std::ffi::{OsString, c_char, c_int};
    use std::os::unix::ffi::OsStringExt as _;

    const CS_DARWIN_USER_TEMP_DIR: c_int = 65_537;

    unsafe extern "C" {
        fn confstr(name: c_int, buf: *mut c_char, len: usize) -> usize;
    }

    let mut buf = vec![0_u8; 512];
    loop {
        // SAFETY: `buf` has `buf.len()` writable bytes for `confstr` to write
        // a NUL-terminated path into.
        let needed =
            unsafe { confstr(CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
        if needed == 0 {
            return None;
        }
        if needed <= buf.len() {
            buf.truncate(needed.saturating_sub(1));
            return Some(PathBuf::from(OsString::from_vec(buf)));
        }
        buf.resize(needed, 0);
    }
}

/// Deterministic 64-bit FNV-1a hasher with length-prefixed framing.
struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    const fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn write_field(&mut self, bytes: &[u8]) {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.write_bytes(&len.to_le_bytes());
        self.write_bytes(bytes);
    }

    const fn finish(&self) -> u64 {
        self.0
    }
}
