//! Linux `epoll(7)`, `signalfd(2)`, `inotify(7)`, and `pidfd_open(2)` backend
//! for [`super::Poller`].

use std::collections::HashMap;
use std::ffi::{CStr, OsString};
use std::io::{self, ErrorKind};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::Duration;

use rustix::buffer::spare_capacity;
use rustix::event::{Timespec, epoll};
use rustix::fs::inotify::{
    CreateFlags as InotifyCreateFlags, Reader as InotifyReader, WatchFlags as InotifyWatchFlags,
    add_watch, init as inotify_init, remove_watch,
};
use rustix::io::{Errno, read};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::linux_ffi::{
    BIT_INT, BIT_TERM, SIGINT_NUM, SIGTERM_NUM, SigSet, block_thread_signals, build_sigset,
    create_signalfd, existing_fallback_eventfd, fallback_eventfd, install_global_fallback_handlers,
    restore_thread_signals, take_fallback_bits, uninstall_global_fallback_handlers,
    update_signalfd,
};
use super::{Interest, KernelSignal, RawEvent, Readiness, Token, WatchId};

const MAX_EPOLL_TIMEOUT_MS: u64 = 2_147_483_647;

#[derive(Clone, Copy)]
struct FdRecord {
    key: u64,
    token: Token,
    interest: Interest,
}

enum Source {
    Fd(Token),
    SignalFd,
    FallbackSignal,
    Inotify,
    PidFd { token: Token, pid: u32 },
}

struct InotifyState {
    fd: OwnedFd,
    key: u64,
    dir_watches: HashMap<i32, Vec<(WatchId, OsString)>>,
    watch_to_wd: HashMap<WatchId, i32>,
}

pub(super) struct Backend {
    epoll: OwnedFd,
    next_key: u64,
    fds: HashMap<RawFd, FdRecord>,
    sources: HashMap<u64, Source>,
    epoll_events: Vec<epoll::Event>,
    signalfd: Option<(OwnedFd, u64)>,
    fallback_registered: bool,
    watched_signals: u8,
    saved_sigmask: Option<SigSet>,
    inotify: Option<InotifyState>,
    pidfds: HashMap<u32, (u64, OwnedFd)>,
}

impl Backend {
    pub(super) fn new() -> io::Result<Self> {
        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(io::Error::from)?;
        Ok(Self {
            epoll,
            next_key: 1,
            fds: HashMap::new(),
            sources: HashMap::new(),
            epoll_events: Vec::with_capacity(64),
            signalfd: None,
            fallback_registered: false,
            watched_signals: 0,
            saved_sigmask: None,
            inotify: None,
            pidfds: HashMap::new(),
        })
    }

    fn alloc_key(&mut self) -> u64 {
        let key = self.next_key;
        self.next_key = self.next_key.saturating_add(1);
        key
    }

    pub(super) fn register(
        &mut self,
        fd: BorrowedFd<'_>,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        if self.fds.contains_key(&raw) {
            return self.reregister(fd, token, interest);
        }
        let key = self.alloc_key();
        epoll::add(
            &self.epoll,
            fd,
            epoll::EventData::new_u64(key),
            interest_to_epoll(interest),
        )
        .map_err(io::Error::from)?;
        self.fds.insert(
            raw,
            FdRecord {
                key,
                token,
                interest,
            },
        );
        self.sources.insert(key, Source::Fd(token));
        Ok(())
    }

    pub(super) fn reregister(
        &mut self,
        fd: BorrowedFd<'_>,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        let Some(record) = self.fds.get_mut(&raw) else {
            return self.register(fd, token, interest);
        };
        if record.token == token && record.interest == interest {
            return Ok(());
        }
        epoll::modify(
            &self.epoll,
            fd,
            epoll::EventData::new_u64(record.key),
            interest_to_epoll(interest),
        )
        .map_err(io::Error::from)?;
        record.token = token;
        record.interest = interest;
        self.sources.insert(record.key, Source::Fd(token));
        Ok(())
    }

    pub(super) fn deregister(&mut self, fd: BorrowedFd<'_>) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        if let Some(record) = self.fds.remove(&raw) {
            self.sources.remove(&record.key);
        }
        match epoll::delete(&self.epoll, fd) {
            Ok(()) | Err(Errno::NOENT | Errno::BADF) => Ok(()),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    pub(super) fn watch_signals(&mut self, signals: &[KernelSignal]) -> io::Result<()> {
        let mut added: u8 = 0;
        for &sig in signals {
            let bit = signal_bit(sig);
            if (self.watched_signals & bit) == 0 {
                added |= bit;
            }
        }
        if added == 0 {
            return Ok(());
        }

        let new_mask_bits = self.watched_signals | added;
        let mask = build_sigset(new_mask_bits)?;
        let old = block_thread_signals(&mask)?;
        if self.saved_sigmask.is_none() {
            self.saved_sigmask = Some(old);
        }

        self.ensure_signalfd(&mask)?;
        self.ensure_fallback_efd()?;
        install_global_fallback_handlers(added)?;
        self.watched_signals = new_mask_bits;
        Ok(())
    }

    fn ensure_signalfd(&mut self, mask: &SigSet) -> io::Result<()> {
        if let Some((fd, _)) = &self.signalfd {
            update_signalfd(fd.as_raw_fd(), mask)?;
            return Ok(());
        }
        let sfd = create_signalfd(mask)?;
        let key = self.alloc_key();
        epoll::add(
            &self.epoll,
            &sfd,
            epoll::EventData::new_u64(key),
            epoll::EventFlags::IN,
        )
        .map_err(io::Error::from)?;
        self.sources.insert(key, Source::SignalFd);
        self.signalfd = Some((sfd, key));
        Ok(())
    }

    fn ensure_fallback_efd(&mut self) -> io::Result<()> {
        if self.fallback_registered {
            return Ok(());
        }
        let efd = fallback_eventfd()?;
        let key = self.alloc_key();
        epoll::add(
            &self.epoll,
            efd,
            epoll::EventData::new_u64(key),
            epoll::EventFlags::IN,
        )
        .map_err(io::Error::from)?;
        self.sources.insert(key, Source::FallbackSignal);
        self.fallback_registered = true;
        Ok(())
    }

    pub(super) fn watch_file(&mut self, id: WatchId, path: &Path) -> io::Result<()> {
        let file_name = path
            .file_name()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "watched path has no name"))?
            .to_os_string();
        let parent = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            Some(_) | None => Path::new("."),
        };

        if self.inotify.is_none() {
            let fd = inotify_init(InotifyCreateFlags::NONBLOCK | InotifyCreateFlags::CLOEXEC)
                .map_err(io::Error::from)?;
            let key = self.alloc_key();
            epoll::add(
                &self.epoll,
                &fd,
                epoll::EventData::new_u64(key),
                epoll::EventFlags::IN,
            )
            .map_err(io::Error::from)?;
            self.sources.insert(key, Source::Inotify);
            self.inotify = Some(InotifyState {
                fd,
                key,
                dir_watches: HashMap::new(),
                watch_to_wd: HashMap::new(),
            });
        }

        let Some(state) = self.inotify.as_mut() else {
            return Err(io::Error::other("inotify state unavailable"));
        };
        let flags = InotifyWatchFlags::MOVED_TO
            | InotifyWatchFlags::CREATE
            | InotifyWatchFlags::CLOSE_WRITE
            | InotifyWatchFlags::MODIFY
            | InotifyWatchFlags::DELETE
            | InotifyWatchFlags::DELETE_SELF
            | InotifyWatchFlags::MOVE_SELF
            | InotifyWatchFlags::ATTRIB;
        let wd = add_watch(&state.fd, parent, flags).map_err(io::Error::from)?;
        state
            .dir_watches
            .entry(wd)
            .or_default()
            .push((id, file_name));
        state.watch_to_wd.insert(id, wd);
        Ok(())
    }

    pub(super) fn unwatch_file(&mut self, id: WatchId) -> io::Result<()> {
        let Some(state) = self.inotify.as_mut() else {
            return Ok(());
        };
        let Some(wd) = state.watch_to_wd.remove(&id) else {
            return Ok(());
        };
        let empty = if let Some(entries) = state.dir_watches.get_mut(&wd) {
            entries.retain(|(wid, _)| *wid != id);
            entries.is_empty()
        } else {
            false
        };
        if empty {
            state.dir_watches.remove(&wd);
            let _ = remove_watch(&state.fd, wd);
        }
        Ok(())
    }

    pub(super) fn watch_process(&mut self, pid: u32, token: Token) -> io::Result<()> {
        let Ok(raw_pid) = i32::try_from(pid) else {
            return Err(io::Error::new(ErrorKind::InvalidInput, "pid out of range"));
        };
        let Some(typed_pid) = Pid::from_raw(raw_pid) else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "pid must be positive",
            ));
        };
        let fd = pidfd_open(typed_pid, PidfdFlags::NONBLOCK).map_err(io::Error::from)?;
        let key = self.alloc_key();
        epoll::add(
            &self.epoll,
            &fd,
            epoll::EventData::new_u64(key),
            epoll::EventFlags::IN,
        )
        .map_err(io::Error::from)?;
        self.sources.insert(key, Source::PidFd { token, pid });
        self.pidfds.insert(pid, (key, fd));
        Ok(())
    }

    pub(super) fn unwatch_process(&mut self, pid: u32) -> io::Result<()> {
        let Some((key, fd)) = self.pidfds.remove(&pid) else {
            return Ok(());
        };
        self.sources.remove(&key);
        match epoll::delete(&self.epoll, &fd) {
            Ok(()) | Err(Errno::NOENT | Errno::BADF) => Ok(()),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    #[expect(
        clippy::unused_self,
        reason = "matches cross-platform Backend signature; Linux has no EVFILT_MEMORYSTATUS"
    )]
    pub(super) const fn watch_memory_pressure(&mut self, _token: Token) -> io::Result<bool> {
        Ok(false)
    }

    pub(super) fn wait(
        &mut self,
        out: &mut Vec<RawEvent>,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        let ts = timeout.map(duration_to_timespec);
        self.epoll_events.clear();
        match epoll::wait(
            &self.epoll,
            spare_capacity(&mut self.epoll_events),
            ts.as_ref(),
        ) {
            Ok(_) => {}
            Err(Errno::INTR) => return Ok(()),
            Err(err) => return Err(io::Error::from(err)),
        }

        let mut exited_pids: Vec<u32> = Vec::new();
        let mut drain_sfd = false;
        let mut drain_fallback = false;
        let mut drain_inotify = false;

        for ev in &self.epoll_events {
            let key = ev.data.u64();
            match self.sources.get(&key) {
                Some(Source::Fd(token)) => {
                    out.push(RawEvent::Io {
                        token: *token,
                        readiness: Readiness {
                            readable: ev.flags.contains(epoll::EventFlags::IN),
                            writable: ev.flags.contains(epoll::EventFlags::OUT),
                            hangup: ev
                                .flags
                                .intersects(epoll::EventFlags::RDHUP | epoll::EventFlags::HUP),
                            error: ev.flags.contains(epoll::EventFlags::ERR),
                        },
                    });
                }
                Some(Source::SignalFd) => drain_sfd = true,
                Some(Source::FallbackSignal) => drain_fallback = true,
                Some(Source::Inotify) => drain_inotify = true,
                Some(Source::PidFd { token, pid }) => {
                    out.push(RawEvent::ProcessExited {
                        token: *token,
                        pid: *pid,
                    });
                    exited_pids.push(*pid);
                }
                None => {}
            }
        }

        for pid in exited_pids {
            let _ = self.unwatch_process(pid);
        }
        if drain_sfd {
            self.drain_signalfd(out);
        }
        if drain_fallback {
            self.drain_fallback_signals(out);
        }
        if drain_inotify {
            self.drain_inotify(out);
        }
        Ok(())
    }

    fn drain_signalfd(&self, out: &mut Vec<RawEvent>) {
        let Some((sfd, _)) = &self.signalfd else {
            return;
        };
        let mut buf = [0_u8; 128];
        loop {
            match read(sfd, &mut buf) {
                Ok(n) if n >= 4 => {
                    let signo = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    if signo == u32::try_from(SIGINT_NUM).unwrap_or(2) {
                        out.push(RawEvent::Signal(KernelSignal::Int));
                    } else if signo == u32::try_from(SIGTERM_NUM).unwrap_or(15) {
                        out.push(RawEvent::Signal(KernelSignal::Term));
                    }
                }
                Ok(_) | Err(_) => break,
            }
        }
    }

    fn drain_fallback_signals(&self, out: &mut Vec<RawEvent>) {
        let bits = take_fallback_bits(self.watched_signals);
        if (bits & BIT_INT) != 0 {
            out.push(RawEvent::Signal(KernelSignal::Int));
        }
        if (bits & BIT_TERM) != 0 {
            out.push(RawEvent::Signal(KernelSignal::Term));
        }
    }

    fn drain_inotify(&self, out: &mut Vec<RawEvent>) {
        let Some(state) = &self.inotify else {
            return;
        };
        let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
        let mut reader = InotifyReader::new(&state.fd, &mut buf);
        loop {
            match reader.next() {
                Ok(event) => {
                    let Some(entries) = state.dir_watches.get(&event.wd()) else {
                        continue;
                    };
                    let event_name = event.file_name().map(CStr::to_bytes);
                    for (watch_id, target_name) in entries {
                        let matched =
                            event_name.is_none_or(|name| name == target_name.as_encoded_bytes());
                        if matched {
                            out.push(RawEvent::FileTouched(*watch_id));
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.fallback_registered
            && let Some(efd) = existing_fallback_eventfd()
        {
            let _ = epoll::delete(&self.epoll, efd);
        }
        if let Some((sfd, key)) = self.signalfd.take() {
            self.sources.remove(&key);
            let _ = epoll::delete(&self.epoll, &sfd);
        }
        if let Some(state) = self.inotify.take() {
            self.sources.remove(&state.key);
            let _ = epoll::delete(&self.epoll, &state.fd);
        }
        if self.watched_signals != 0 {
            uninstall_global_fallback_handlers(self.watched_signals);
        }
        if let Some(old_mask) = self.saved_sigmask.take() {
            restore_thread_signals(&old_mask);
        }
    }
}

fn interest_to_epoll(interest: Interest) -> epoll::EventFlags {
    let mut flags = epoll::EventFlags::RDHUP;
    if interest.contains_read() {
        flags |= epoll::EventFlags::IN;
    }
    if interest.contains_write() {
        flags |= epoll::EventFlags::OUT;
    }
    flags
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    let capped = duration.min(Duration::from_millis(MAX_EPOLL_TIMEOUT_MS));
    Timespec {
        tv_sec: i64::try_from(capped.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(capped.subsec_nanos()),
    }
}

const fn signal_bit(sig: KernelSignal) -> u8 {
    match sig {
        KernelSignal::Int => BIT_INT,
        KernelSignal::Term => BIT_TERM,
    }
}
