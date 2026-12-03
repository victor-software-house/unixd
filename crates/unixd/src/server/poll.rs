//! `rustix::event::poll` helpers for [`super::Mux`].

use std::io::{ErrorKind, Read as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::conn::Conn;
use crate::platform::signal::SignalPipe;

pub(crate) fn poll_once(
    listener: Option<&UnixListener>,
    wake_rx: &UnixStream,
    signals: &SignalPipe,
    conns: &[Conn],
    timeout: Option<&Timespec>,
) -> (bool, bool, Vec<PollFlags>) {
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
    if let Err(Errno::INTR) = poll(&mut fds, timeout) {
        return (false, true, vec![PollFlags::empty(); conns.len()]);
    }
    let listener_ready = has_listener && fds[0].revents().contains(PollFlags::IN);
    let signal_ready = fds[sig_idx].revents().contains(PollFlags::IN);
    let events = fds[conn_start..].iter().map(PollFd::revents).collect();
    (listener_ready, signal_ready, events)
}

pub(crate) fn poll_drain(
    wake_rx: &UnixStream,
    conns: &[Conn],
    timeout: Option<&Timespec>,
) -> Vec<PollFlags> {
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
    fds[1..].iter().map(PollFd::revents).collect()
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
