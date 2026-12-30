//! Peer-policy-gated Unix socket server and client for exporting the router's
//! bearer token to allowlisted third-party local tools.

use std::{
    io::{self, Error as IoError, ErrorKind, Read as _, Write as _},
    os::{
        fd::AsFd as _,
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    time::Duration,
};

use unixd_os::{
    activity::ActivityTransaction,
    events::{Event, EventKind, Interest, Poller, Token},
    identity::{PeerPolicy, authorize_peer, peer_uid, trusted_listener},
    shutdown::Shutdown,
    socket::connect_with_timeout,
};
use unixd_secrets::Zeroize as _;

use super::{BearerToken, TokenError, TokenStore};
use crate::http::io_util::attach_shutdown_poller;

const LISTENER_TOKEN: Token = Token::new(1);
const SHUTDOWN_TOKEN: Token = Token::new(2);
const MAX_EXPORT_BYTES: usize = 256;

/// Serves the active bearer token over a `0600` Unix socket after verifying
/// each connecting client against `policy` (`LOCAL_PEERTOKEN` + `SecCode` on
/// macOS, `SO_PEERCRED` on Linux).
#[derive(Debug)]
pub struct TokenExportServer<'a> {
    store: &'a TokenStore,
    policy: PeerPolicy,
    write_timeout: Duration,
}

impl<'a> TokenExportServer<'a> {
    /// Creates an export server backed by `store` and enforcing `policy`.
    #[must_use]
    pub const fn new(store: &'a TokenStore, policy: PeerPolicy) -> Self {
        Self {
            store,
            policy,
            write_timeout: Duration::from_secs(5),
        }
    }

    /// Overrides the per-connection write deadline (`Duration::ZERO` disables).
    #[must_use]
    pub const fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Serves token export requests on `listener` until `shutdown` is
    /// requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if configuring the kernel poller or listener
    /// fails.
    pub fn serve(&self, listener: &UnixListener, shutdown: &Shutdown) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        let mut poller = Poller::new()?;
        poller.register(listener.as_fd(), LISTENER_TOKEN, Interest::READ)?;
        let _shutdown_watcher = attach_shutdown_poller(&mut poller, shutdown, SHUTDOWN_TOKEN)?;
        let mut events: Vec<Event> = Vec::with_capacity(16);

        while !shutdown.is_requested() {
            events.clear();
            poller.wait(&mut events, None)?;
            for event in &events {
                if event.token == SHUTDOWN_TOKEN {
                    return Ok(());
                }
                if event.token == LISTENER_TOKEN && matches!(event.kind, EventKind::Io(_)) {
                    self.accept_all(listener);
                }
            }
        }
        Ok(())
    }

    fn accept_all(&self, listener: &UnixListener) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => self.handle_peer(stream),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    fn handle_peer(&self, mut stream: UnixStream) {
        let _activity = ActivityTransaction::begin();
        if authorize_peer(&stream, &self.policy).is_err() {
            return;
        }
        let _ = stream.set_nonblocking(false);
        let timeout = (!self.write_timeout.is_zero()).then_some(self.write_timeout);
        let _ = stream.set_write_timeout(timeout);
        if let Ok(token) = self.store.export_for_authorized_peer() {
            let mut line = format!("{}\n", token.expose());
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.flush();
            line.zeroize();
        }
    }
}

/// Requests the router's bearer token from a [`TokenExportServer`] listening on
/// `socket_path`, verifying that the server socket belongs to a trusted
/// listener UID before reading.
///
/// # Errors
///
/// Returns [`TokenError::Io`] on connect/read failure or
/// [`TokenError::InvalidToken`] if the peer closed without sending a valid
/// token.
pub fn export_token_from_socket(
    socket_path: &Path,
    timeout: Duration,
) -> Result<BearerToken, TokenError> {
    let deadline = (!timeout.is_zero()).then_some(timeout);
    let stream = connect_with_timeout(socket_path, deadline)?;
    let uid = peer_uid(&stream)?;
    if !trusted_listener(uid) {
        return Err(TokenError::Io(IoError::new(
            ErrorKind::PermissionDenied,
            "token export socket peer is not trusted",
        )));
    }
    stream.set_read_timeout(deadline)?;
    let mut raw = Vec::with_capacity(96);
    stream
        .take(u64::try_from(MAX_EXPORT_BYTES + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_EXPORT_BYTES {
        raw.zeroize();
        Err(TokenError::InvalidToken)
    } else {
        match String::from_utf8(raw) {
            Ok(mut text) => {
                let trimmed = text.trim().to_owned();
                text.zeroize();
                BearerToken::try_new(trimmed)
            }
            Err(error) => {
                #[expect(
                    clippy::collection_is_never_read,
                    reason = "buffer is zeroized in place before drop to scrub secret bytes"
                )]
                let mut invalid = error.into_bytes();
                invalid.zeroize();
                Err(TokenError::InvalidToken)
            }
        }
    }
}
