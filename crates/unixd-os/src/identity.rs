//! Effective user identity, full kernel peer identity extraction, and
//! policy-driven Unix socket peer authorization.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(any(target_os = "macos", test))]
use std::fmt::Write as _;
use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::{error, fmt, io};

use rustix::process::geteuid;

/// Kernel-authenticated macOS `audit_token_t` (`[u32; 8]`), immune to PID
/// recycling between socket acceptance and Security.framework validation.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AuditToken {
    words: [u32; 8],
}

#[cfg(target_os = "macos")]
impl AuditToken {
    /// Constructs an audit token from its raw 8-word kernel representation.
    #[must_use]
    pub const fn from_raw(words: [u32; 8]) -> Self {
        Self { words }
    }

    /// Returns the raw 8-word kernel representation.
    #[must_use]
    pub const fn as_raw(&self) -> &[u32; 8] {
        &self.words
    }

    /// Returns the native-endian 32-byte representation expected by
    /// `kSecGuestAttributeAudit`.
    #[must_use]
    pub fn to_ne_bytes(self) -> [u8; 32] {
        let mut bytes = [0_u8; 32];
        for (index, word) in self.words.into_iter().enumerate() {
            let start = index * 4;
            bytes[start..start + 4].copy_from_slice(&word.to_ne_bytes());
        }
        bytes
    }
}

/// Full kernel-reported identity of the peer connected to a Unix stream socket.
///
/// Callers must never emit peer identities into log lines, error strings, or
/// cache keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    /// Effective user ID of the peer.
    pub uid: u32,
    /// Effective group ID of the peer.
    pub gid: u32,
    /// Process ID of the peer, when reported by the kernel.
    pub pid: Option<u32>,
    /// Canonical path to the peer executable, when resolvable by the kernel.
    pub executable_path: Option<PathBuf>,
    /// Kernel-authenticated macOS `audit_token_t` from `LOCAL_PEERTOKEN`.
    #[cfg(target_os = "macos")]
    pub audit_token: Option<AuditToken>,
}

/// Authorization policy evaluated against a connected Unix socket peer before
/// reading any frame.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeerPolicy {
    /// Admit only peers running as the current effective UID ([`own_uid`]).
    SameUid,
    /// Admit only peers running as `uid`.
    Uid(u32),
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature matching `team_id` (macOS only; fails closed on
    /// other platforms).
    RequireTeamId(String),
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature matching both `team_id` and `signing_id` (macOS
    /// only; fails closed on other platforms).
    RequireSigningId {
        /// Apple Developer ID Team Identifier (`subject.OU`).
        team_id: String,
        /// Code signing identifier (`identifier`).
        signing_id: String,
    },
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature matching `team_id` and carrying boolean
    /// entitlement `entitlement` set to `true` (macOS only; fails closed on
    /// other platforms).
    RequireEntitlement {
        /// Apple Developer ID Team Identifier (`subject.OU`).
        team_id: String,
        /// Boolean entitlement key required to evaluate true.
        entitlement: String,
    },
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature whose code directory hash matches these raw
    /// SHA-1 (20-byte) or SHA-256 (32-byte) digest bytes (macOS only; fails
    /// closed on other platforms).
    RequireCdHash(Vec<u8>),
}

impl PeerPolicy {
    /// Whether evaluating this policy requires platform code-signing
    /// verification beyond a fast kernel UID check.
    #[must_use]
    pub const fn requires_code_signing(&self) -> bool {
        match self {
            Self::SameUid | Self::Uid(_) => false,
            Self::RequireTeamId(_)
            | Self::RequireSigningId {
                team_id: _,
                signing_id: _,
            }
            | Self::RequireEntitlement {
                team_id: _,
                entitlement: _,
            }
            | Self::RequireCdHash(_) => true,
        }
    }
}

/// Reason [`authorize_peer`] rejected a connected Unix socket peer.
///
/// Display output never embeds UIDs, PIDs, paths, or signature digests.
#[derive(Debug)]
#[non_exhaustive]
pub enum PeerAuthError {
    /// Querying kernel peer credentials failed.
    IdentityUnavailable(io::Error),
    /// Peer UID did not match the policy.
    UidRejected,
    /// Peer failed macOS code signing verification (unsigned, ad-hoc, invalid,
    /// missing hardened runtime, or policy attribute mismatch).
    CodeSignatureRejected,
    /// Policy requires platform signing verification unavailable on this OS.
    UnsupportedPolicy,
}

impl fmt::Display for PeerAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityUnavailable(_) => f.write_str("peer identity unavailable"),
            Self::UidRejected => f.write_str("peer uid rejected"),
            Self::CodeSignatureRejected => f.write_str("peer code signature rejected"),
            Self::UnsupportedPolicy => {
                f.write_str("peer signing policy unsupported on this platform")
            }
        }
    }
}

impl error::Error for PeerAuthError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::IdentityUnavailable(error) => Some(error),
            Self::UidRejected | Self::CodeSignatureRejected | Self::UnsupportedPolicy => None,
        }
    }
}

/// Whether a running process still matches its on-disk executable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BinaryStatus {
    /// Running process matches its on-disk executable (and on macOS its code
    /// signature has not drifted from disk).
    Current,
    /// Running process is executing an older, unlinked, or replaced binary.
    Stale {
        /// Short static explanation without paths or user identifiers.
        reason: &'static str,
    },
    /// Status could not be inspected (for example process exited or permission
    /// denied).
    Unknown,
}

/// Checks whether the running process `pid` still matches its on-disk
/// executable (and, when `expected_path` is provided, matches that canonical
/// executable path).
///
/// On Linux inspects `/proc/<pid>/exe` for the kernel ` (deleted)` suffix or a
/// canonical path mismatch. On macOS resolves `proc_pidpath(pid)` and validates
/// the running process's `SecCode` via `SecCodeCheckValidity`, treating
/// `errSecCSStaticCodeChanged` (`-67034`) or a path mismatch as
/// [`BinaryStatus::Stale`].
#[must_use]
pub fn check_process_binary(pid: u32, expected_path: Option<&Path>) -> BinaryStatus {
    #[cfg(target_os = "linux")]
    {
        linux::check_process_binary(pid, expected_path)
    }
    #[cfg(target_os = "macos")]
    {
        macos::check_process_binary(pid, expected_path)
    }
}

/// Effective UID of the current process.
#[must_use]
pub fn own_uid() -> u32 {
    geteuid().as_raw()
}

/// Whether a client may connect to a Unix socket whose peer runs as `uid`.
///
/// On macOS, `launchd` creates agent sockets as root before handing them to
/// the user's daemon, so root (`0`) is also admitted; the `0700` parent
/// directory keeps other users out.
#[must_use]
pub fn trusted_listener(uid: u32) -> bool {
    uid == own_uid() || (cfg!(target_os = "macos") && uid == 0)
}

/// Returns the effective UID of the peer connected to `socket`.
///
/// # Errors
///
/// Returns an OS I/O error if querying peer credentials fails.
pub fn peer_uid(socket: impl AsFd) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        linux::peer_uid(socket)
    }
    #[cfg(target_os = "macos")]
    {
        macos::peer_uid(socket)
    }
}

/// Returns the full kernel-reported [`PeerIdentity`] of the peer connected to
/// `socket`.
///
/// On macOS this reads `getpeereid(2)`, `LOCAL_PEERTOKEN` (`audit_token_t`),
/// `LOCAL_PEERPID`, and `proc_pidpath`. On Linux this reads `SO_PEERCRED`,
/// pins the peer with optional `SO_PEERPIDFD` when supported by the kernel,
/// and reads `/proc/<pid>/exe`.
///
/// # Errors
///
/// Returns an OS I/O error if querying primary peer credentials fails.
pub fn peer_identity(socket: impl AsFd) -> io::Result<PeerIdentity> {
    #[cfg(target_os = "linux")]
    {
        linux::peer_identity(socket)
    }
    #[cfg(target_os = "macos")]
    {
        macos::peer_identity(socket)
    }
}

/// Queries Linux `SO_PEERPIDFD` on `socket`, returning a kernel-pinned pidfd
/// for the connected peer when the running kernel supports it (Linux 6.5+).
///
/// Returns `Ok(None)` on kernels that do not support `SO_PEERPIDFD`.
///
/// # Errors
///
/// Returns an OS I/O error if `getsockopt` fails for a reason other than an
/// unsupported option.
#[cfg(target_os = "linux")]
pub fn peer_pidfd(socket: impl AsFd) -> io::Result<Option<OwnedFd>> {
    linux::peer_pidfd(socket)
}

/// Evaluates `policy` against the peer connected to `socket`.
///
/// UID-only policies (`SameUid`, `Uid`) execute a single kernel credential
/// query (`SO_PEERCRED` / `getpeereid`) with no filesystem or
/// Security.framework calls. Signing policies additionally verify the peer's
/// Apple Developer ID signature atomically against its kernel audit token on
/// macOS and fail closed on other platforms.
///
/// Callers must invoke this before reading any frame from `socket` and close
/// the socket immediately without writing on error.
///
/// # Errors
///
/// Returns [`PeerAuthError`] when kernel credentials cannot be read or the
/// peer fails `policy`.
pub fn authorize_peer(socket: impl AsFd, policy: &PeerPolicy) -> Result<(), PeerAuthError> {
    let uid = peer_uid(&socket).map_err(PeerAuthError::IdentityUnavailable)?;
    let expected_uid = match policy {
        PeerPolicy::SameUid
        | PeerPolicy::RequireTeamId(_)
        | PeerPolicy::RequireSigningId {
            team_id: _,
            signing_id: _,
        }
        | PeerPolicy::RequireEntitlement {
            team_id: _,
            entitlement: _,
        }
        | PeerPolicy::RequireCdHash(_) => own_uid(),
        PeerPolicy::Uid(expected) => *expected,
    };
    if uid != expected_uid {
        return Err(PeerAuthError::UidRejected);
    }
    if !policy.requires_code_signing() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        macos::verify_signing_policy(&socket, policy)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(PeerAuthError::UnsupportedPolicy)
    }
}

#[cfg(any(target_os = "macos", test))]
const DEVELOPER_ID_BASE: &str = "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13]";

#[cfg(any(target_os = "macos", test))]
fn is_valid_team_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

#[cfg(any(target_os = "macos", test))]
fn is_valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Builds a strict, injection-free Apple designated code-signing requirement
/// string for `policy`, binding Apple Developer ID certificate OIDs and Team
/// ID / identifier / entitlement / `CDHash` in one atomic
/// `SecCodeCheckValidity` evaluation.
#[cfg(any(target_os = "macos", test))]
pub(super) fn requirement_for_policy(policy: &PeerPolicy) -> Option<String> {
    match policy {
        PeerPolicy::SameUid | PeerPolicy::Uid(_) => None,
        PeerPolicy::RequireTeamId(team_id) => is_valid_team_id(team_id).then(|| {
            format!(r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "{team_id}""#)
        }),
        PeerPolicy::RequireSigningId {
            team_id,
            signing_id,
        } => (is_valid_team_id(team_id) && is_valid_identifier(signing_id)).then(|| {
            format!(
                r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "{team_id}" and identifier "{signing_id}""#
            )
        }),
        PeerPolicy::RequireEntitlement {
            team_id,
            entitlement,
        } => (is_valid_team_id(team_id) && is_valid_identifier(entitlement)).then(|| {
            format!(
                r#"{DEVELOPER_ID_BASE} and certificate leaf[subject.OU] = "{team_id}" and entitlement["{entitlement}"] = true"#
            )
        }),
        PeerPolicy::RequireCdHash(digest) => matches!(digest.len(), 20 | 32).then(|| {
            let hex = encode_hex(digest);
            format!(r#"{DEVELOPER_ID_BASE} and cdhash H"{hex}""#)
        }),
    }
}

#[cfg(test)]
mod tests;
