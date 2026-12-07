//! Effective user identity, full kernel peer identity extraction, and
//! policy-driven Unix socket peer authorization.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::path::PathBuf;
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
    /// Developer ID signature (non-empty Team ID) matching `signing_id` (macOS
    /// only; fails closed on other platforms).
    RequireSigningId(String),
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature (non-empty Team ID) carrying boolean entitlement
    /// `key` set to `true` (macOS only; fails closed on other platforms).
    RequireEntitlement(String),
    /// Admit only same-UID peers with a valid Apple-anchored hardened-runtime
    /// Developer ID signature (non-empty Team ID) whose code directory hash
    /// matches these raw bytes (macOS only; fails closed on other platforms).
    RequireCdHash(Vec<u8>),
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

/// Evaluates `policy` against the peer connected to `socket` and returns its
/// [`PeerIdentity`] when admitted.
///
/// Callers must invoke this before reading any frame from `socket` and close
/// the socket immediately without writing on error.
///
/// # Errors
///
/// Returns [`PeerAuthError`] when kernel credentials cannot be read or the
/// peer fails `policy`.
pub fn authorize_peer(
    socket: impl AsFd,
    policy: &PeerPolicy,
) -> Result<PeerIdentity, PeerAuthError> {
    let identity = peer_identity(socket).map_err(PeerAuthError::IdentityUnavailable)?;
    let expected_uid = match policy {
        PeerPolicy::SameUid
        | PeerPolicy::RequireTeamId(_)
        | PeerPolicy::RequireSigningId(_)
        | PeerPolicy::RequireEntitlement(_)
        | PeerPolicy::RequireCdHash(_) => own_uid(),
        PeerPolicy::Uid(uid) => *uid,
    };
    if identity.uid != expected_uid {
        return Err(PeerAuthError::UidRejected);
    }
    match policy {
        PeerPolicy::SameUid | PeerPolicy::Uid(_) => Ok(identity),
        PeerPolicy::RequireTeamId(_)
        | PeerPolicy::RequireSigningId(_)
        | PeerPolicy::RequireEntitlement(_)
        | PeerPolicy::RequireCdHash(_) => {
            #[cfg(target_os = "macos")]
            {
                macos::verify_signing_policy(&identity, policy)?;
                Ok(identity)
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(PeerAuthError::UnsupportedPolicy)
            }
        }
    }
}
