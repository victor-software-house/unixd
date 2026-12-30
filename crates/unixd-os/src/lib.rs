//! Safe Unix OS primitives for per-user daemons and local caches.
//!
//! `unixd-os` is the zero-async foundation crate of the `unixd` workspace. It
//! centralizes platform-specific filesystem, socket, lock, process-launch,
//! hardening, clock, shutdown, and duration primitives so every higher crate
//! stays consistent across macOS and Linux with zero duplicated OS code.
//!
//! ## Quick start
//!
//! ```no_run
//! use unixd_os::{
//!     runtime::{RuntimeDir, SocketKey},
//!     shutdown::Shutdown,
//! };
//!
//! let dir = RuntimeDir::from_process("my-daemon");
//! let key = SocketKey::builder().part("profile", "work").build();
//! let socket_path = dir.socket_for(&key, "daemon.sock");
//! let shutdown = Shutdown::new();
//! assert!(!socket_path.as_os_str().is_empty());
//! assert!(!shutdown.is_requested());
//! ```
//!
//! ## Modules
//!
//! - [`activation`]: named `launch_activate_socket` and `LISTEN_FDNAMES` socket
//!   adoption without reading stdin.
//! - [`activity`]: RAII [`activity::ActivityTransaction`] (`xpc_transaction_*`
//!   on macOS) so `launchd` pressured exit never kills in-flight work.
//! - [`clock`]: [`clock::Clock`], [`clock::SystemClock`], and deterministic
//!   [`clock::ManualClock`].
//! - [`duration`]: zero-dependency human-friendly duration parser (`30d`,
//!   `24h`, `10m`, `500ms`, `0s`).
//! - [`events`]: zero-Tokio native kernel event loop (`kqueue(2)` on macOS,
//!   `epoll(7)` on Linux) with readiness, kernel signals, atomic-rename file
//!   watching, process exit watching, and macOS memory-pressure reclamation.
//! - [`hardening`]: `RLIMIT_CORE = 0`, Linux `PR_SET_DUMPABLE = 0`, opt-in
//!   macOS `PT_DENY_ATTACH`, macOS `kern.maxfilesperproc`, and session
//!   detachment.
//! - [`identity`]: effective UID lookup, full kernel [`identity::PeerIdentity`]
//!   extraction, and policy-driven peer authorization
//!   ([`identity::PeerPolicy`]).
//! - [`lock`]: verified `(dev, ino)` `flock` locks and bounded release waits.
//! - [`memory`]: OS allocator page reclamation when idle.
//! - [`private`]: `O_NOFOLLOW`, `0700`/`0600` user-owned filesystem helpers.
//! - [`process`]: hardened child launcher with `ETXTBSY` retries, readiness
//!   pipe polling, stderr capture, and reaping.
//! - [`runtime`]: `sun_path`-safe [`runtime::RuntimeDir`],
//!   [`runtime::SocketKey`], and default cache roots.
//! - [`shutdown`]: RAII-guarded [`shutdown::Shutdown`] wakeup primitive shared
//!   by sync and async servers.
//! - [`socket`]: atomic `0600` socket binding with host listen backlog,
//!   activated-socket verification, stale probing, and timed connect.
//!
//! ## Cargo features
// Inner attribute cannot follow a `use` import.
// ast-grep-ignore: no-stuttering-call
#![doc = document_features::document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[path = "activation/named.rs"]
pub mod activation;
#[path = "activation/activity.rs"]
pub mod activity;
pub mod clock;
pub mod duration;
#[path = "events/poller.rs"]
pub mod events;
pub mod hardening;
pub mod identity;
pub mod lock;
pub mod memory;
pub mod private;
pub mod process;
pub mod runtime;
pub mod shutdown;
pub mod socket;
