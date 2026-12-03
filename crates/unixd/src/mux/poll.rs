//! Reusable `rustix::event::poll` scratch storage for [`super::Mux`].

use std::io::{ErrorKind, Read as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use unixd_protocol::FrameCodec;

use super::conn::Conn;
use crate::signal::SignalPipe;

/// Reusable scratch buffer holding per-connection poll revents across ticks
/// so the event loop avoids allocating a new `Vec<PollFlags>` on every wake.
pub(crate) struct PollScratch {
    events: Vec<PollFlags>,
}

impl PollScratch {
    pub(crate) const fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub(crate) fn events(&self) -> &[PollFlags] {
        &self.events
    }

    pub(crate) fn poll_once<C: FrameCodec>(
        &mut self,
        listener: Option<&UnixListener>,
        wake_rx: &UnixStream,
        signals: &SignalPipe,
        conns: &[Conn<C>],
        timeout: Option<&Timespec>,
    ) -> (bool, bool) {
        let mut fds = Vec::with_capacity(conns.len() + 3);
        let has_listener = listener.is_some();
        if let Some(listener) = listener {
            fds.push(PollFd::new(listener, PollFlags::IN));
        }
        fds.push(PollFd::new(wake_rx, PollFlags::IN));
        let sig_idx = fds.len();
        fds.push(PollFd::new(signals, PollFlags::IN));
        let conn_start = fds.len();
        for conn in conns {
            let mut flags = PollFlags::IN;
            if conn.buffer.has_pending_write() {
                flags |= PollFlags::OUT;
            }
            fds.push(PollFd::new(&conn.stream, flags));
        }
        self.events.clear();
        if let Err(Errno::INTR) = poll(&mut fds, timeout) {
            self.events.resize(conns.len(), PollFlags::empty());
            return (false, true);
        }
        let listener_ready = has_listener && fds[0].revents().contains(PollFlags::IN);
        let signal_ready = fds[sig_idx].revents().contains(PollFlags::IN);
        self.events
            .extend(fds[conn_start..].iter().map(PollFd::revents));
        (listener_ready, signal_ready)
    }

    pub(crate) fn poll_drain<C: FrameCodec>(
        &mut self,
        wake_rx: &UnixStream,
        conns: &[Conn<C>],
        timeout: Option<&Timespec>,
    ) {
        let mut fds = Vec::with_capacity(conns.len() + 1);
        fds.push(PollFd::new(wake_rx, PollFlags::IN));
        for conn in conns {
            let mut flags = PollFlags::IN;
            if conn.buffer.has_pending_write() {
                flags |= PollFlags::OUT;
            }
            fds.push(PollFd::new(&conn.stream, flags));
        }
        let _ = poll(&mut fds, timeout);
        self.events.clear();
        self.events.extend(fds[1..].iter().map(PollFd::revents));
    }
}

pub(crate) fn drain_wake(wake_rx: &mut UnixStream) {
    let mut scratch = [0_u8; 64];
    loop {
        match wake_rx.read(&mut scratch) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if error.kind() == ErrorKind::WouldBlock
                    || error.kind() == ErrorKind::Interrupted =>
            {
                break;
            }
            Err(_) => break,
        }
    }
}

pub(crate) fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}
