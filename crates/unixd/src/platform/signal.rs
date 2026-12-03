//! Zero-Tokio `SIGINT` and `SIGTERM` delivery into a non-blocking Unix socket
//! pair suitable for direct registration in `rustix::event::poll`.

use std::io::{self, ErrorKind, Read as _};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;

use signal_hook::SigId;
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::low_level::{pipe, unregister};

/// Self-pipe that becomes readable when the process receives `SIGINT` or
/// `SIGTERM`. Unregisters both signal handlers on drop.
#[derive(Debug)]
pub(crate) struct SignalPipe {
    read: UnixStream,
    ids: [SigId; 2],
}

impl SignalPipe {
    /// Installs `SIGINT` and `SIGTERM` self-pipe handlers.
    pub(crate) fn install() -> io::Result<Self> {
        let (read, write_term) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write_term.set_nonblocking(true)?;
        let write_int = write_term.try_clone()?;
        let term_id = pipe::register(SIGTERM, write_term)?;
        let int_id = match pipe::register(SIGINT, write_int) {
            Ok(id) => id,
            Err(error) => {
                unregister(term_id);
                return Err(error);
            }
        };
        Ok(Self {
            read,
            ids: [term_id, int_id],
        })
    }

    /// Drains any pending signal bytes and returns `true` if a termination
    /// signal arrived.
    pub(crate) fn drain(&mut self) -> bool {
        let mut received = false;
        let mut buf = [0_u8; 32];
        loop {
            match self.read.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => received = true,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        received
    }
}

impl AsFd for SignalPipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.read.as_fd()
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        for id in self.ids {
            unregister(id);
        }
    }
}
