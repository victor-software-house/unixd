//! macOS `kqueue(2)` / `kevent64(2)` backend for [`super::Poller`].
//!
//! Multiplexes persistent `EVFILT_READ` / `EVFILT_WRITE` socket readiness with
//! `EV_EOF`, native `EVFILT_SIGNAL`, `O_EVTONLY` + `EVFILT_VNODE` atomic-rename
//! file watching, `EVFILT_PROC` `NOTE_EXIT`, and `EVFILT_MEMORYSTATUS` memory
//! pressure notifications.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fs::{Mode, OFlags, open};
use rustix::io::{FdFlags, fcntl_setfd};

use super::macos_ffi::{
    BIT_INT, BIT_TERM, EV_ADD, EV_CLEAR, EV_DELETE, EV_ENABLE, EV_EOF, EV_ERROR, EV_ONESHOT,
    EVFILT_MEMORYSTATUS, EVFILT_PROC, EVFILT_READ, EVFILT_SIGNAL, EVFILT_VM, EVFILT_VNODE,
    EVFILT_WRITE, Kevent64, NOTE_EXIT, NOTE_MEMORYSTATUS_PRESSURE_CRITICAL,
    NOTE_MEMORYSTATUS_PRESSURE_WARN, NOTE_VM_PRESSURE, O_EVTONLY_BITS, SIGINT_NUM, SIGTERM_NUM,
    VNODE_FLAGS, create_kqueue, install_global_signal_ignores, kevent_entry, submit_changes,
    uninstall_global_signal_ignores, wait_kevents,
};
use super::{Interest, KernelSignal, MemoryPressureLevel, RawEvent, Readiness, Token, WatchId};

#[derive(Clone, Copy)]
struct FdRecord {
    key: u64,
    token: Token,
    interest: Interest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileSnapshot {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: Option<SystemTime>,
}

struct FileWatch {
    path: PathBuf,
    _dir_fd: OwnedFd,
    dir_key: u64,
    file_fd: Option<OwnedFd>,
    file_key: Option<u64>,
    snapshot: Option<FileSnapshot>,
}

#[derive(Clone, Copy)]
enum VnodeTarget {
    File,
    Parent,
}

enum Source {
    Fd(Token),
    Signal,
    FileVnode { id: WatchId, is_file: bool },
    Proc { token: Token, pid: u32 },
    MemoryPressure(Token),
}

pub(super) struct Backend {
    kq: OwnedFd,
    next_key: u64,
    fds: HashMap<RawFd, FdRecord>,
    sources: HashMap<u64, Source>,
    watches: HashMap<WatchId, FileWatch>,
    procs: HashMap<u32, u64>,
    watched_signals: u8,
    signal_key: Option<u64>,
    kevent_buf: Vec<Kevent64>,
}

impl Backend {
    pub(super) fn new() -> io::Result<Self> {
        let kq = create_kqueue()?;
        fcntl_setfd(&kq, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        Ok(Self {
            kq,
            next_key: 1,
            fds: HashMap::new(),
            sources: HashMap::new(),
            watches: HashMap::new(),
            procs: HashMap::new(),
            watched_signals: 0,
            signal_key: None,
            kevent_buf: vec![Kevent64::default(); 64],
        })
    }

    fn alloc_key(&mut self) -> u64 {
        let key = self.next_key;
        self.next_key = self.next_key.saturating_add(1);
        key
    }

    fn apply_changes(&self, changes: &[Kevent64]) -> io::Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        submit_changes(self.kq.as_raw_fd(), changes)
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
        let ident = fd_to_ident(raw)?;
        let key = self.alloc_key();
        let mut changes = Vec::with_capacity(2);
        if interest.contains_read() {
            changes.push(kevent_entry(ident, EVFILT_READ, EV_ADD | EV_ENABLE, 0, key));
        }
        if interest.contains_write() {
            changes.push(kevent_entry(
                ident,
                EVFILT_WRITE,
                EV_ADD | EV_ENABLE,
                0,
                key,
            ));
        }
        self.apply_changes(&changes)?;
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
        let Some(record) = self.fds.get(&raw) else {
            return self.register(fd, token, interest);
        };
        if record.token == token && record.interest == interest {
            return Ok(());
        }
        let ident = fd_to_ident(raw)?;
        let old_token = record.token;
        let key = record.key;
        let prev = record.interest;
        let mut changes = Vec::with_capacity(2);

        if interest.contains_read() && (!prev.contains_read() || old_token != token) {
            changes.push(kevent_entry(ident, EVFILT_READ, EV_ADD | EV_ENABLE, 0, key));
        } else if !interest.contains_read() && prev.contains_read() {
            changes.push(kevent_entry(ident, EVFILT_READ, EV_DELETE, 0, key));
        }

        if interest.contains_write() && (!prev.contains_write() || old_token != token) {
            changes.push(kevent_entry(
                ident,
                EVFILT_WRITE,
                EV_ADD | EV_ENABLE,
                0,
                key,
            ));
        } else if !interest.contains_write() && prev.contains_write() {
            changes.push(kevent_entry(ident, EVFILT_WRITE, EV_DELETE, 0, key));
        }

        self.apply_changes(&changes)?;
        if let Some(record) = self.fds.get_mut(&raw) {
            record.token = token;
            record.interest = interest;
        }
        self.sources.insert(key, Source::Fd(token));
        Ok(())
    }

    pub(super) fn deregister(&mut self, fd: BorrowedFd<'_>) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        let Some(record) = self.fds.remove(&raw) else {
            return Ok(());
        };
        self.sources.remove(&record.key);
        let ident = fd_to_ident(raw)?;
        if record.interest.contains_read() {
            let ev = kevent_entry(ident, EVFILT_READ, EV_DELETE, 0, record.key);
            ignore_enoent(self.apply_changes(&[ev]))?;
        }
        if record.interest.contains_write() {
            let ev = kevent_entry(ident, EVFILT_WRITE, EV_DELETE, 0, record.key);
            ignore_enoent(self.apply_changes(&[ev]))?;
        }
        Ok(())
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

        let key = if let Some(existing) = self.signal_key {
            existing
        } else {
            let allocated = self.alloc_key();
            self.sources.insert(allocated, Source::Signal);
            self.signal_key = Some(allocated);
            allocated
        };

        install_global_signal_ignores(added)?;
        let mut changes = Vec::with_capacity(2);
        if (added & BIT_INT) != 0 {
            changes.push(kevent_entry(
                u64::try_from(SIGINT_NUM).unwrap_or(2),
                EVFILT_SIGNAL,
                EV_ADD | EV_ENABLE | EV_CLEAR,
                0,
                key,
            ));
        }
        if (added & BIT_TERM) != 0 {
            changes.push(kevent_entry(
                u64::try_from(SIGTERM_NUM).unwrap_or(15),
                EVFILT_SIGNAL,
                EV_ADD | EV_ENABLE | EV_CLEAR,
                0,
                key,
            ));
        }
        if let Err(err) = self.apply_changes(&changes) {
            uninstall_global_signal_ignores(added);
            return Err(err);
        }
        self.watched_signals |= added;
        Ok(())
    }

    pub(super) fn watch_file(&mut self, id: WatchId, path: &Path) -> io::Result<()> {
        if path.file_name().is_none() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "watched path has no name",
            ));
        }
        let parent = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            Some(_) | None => Path::new("."),
        };
        let dir_fd = open_evtonly(parent)?;
        let dir_key = self.alloc_key();
        let dir_ev = kevent_entry(
            fd_to_ident(dir_fd.as_raw_fd())?,
            EVFILT_VNODE,
            EV_ADD | EV_ENABLE | EV_CLEAR,
            VNODE_FLAGS,
            dir_key,
        );
        self.apply_changes(&[dir_ev])?;
        self.sources
            .insert(dir_key, Source::FileVnode { id, is_file: false });

        let snapshot = stat_snapshot(path);
        let (file_fd, file_key) = self.arm_file_vnode(id, path);

        self.watches.insert(
            id,
            FileWatch {
                path: path.to_path_buf(),
                _dir_fd: dir_fd,
                dir_key,
                file_fd,
                file_key,
                snapshot,
            },
        );
        Ok(())
    }

    fn arm_file_vnode(&mut self, id: WatchId, path: &Path) -> (Option<OwnedFd>, Option<u64>) {
        let Ok(fd) = open_evtonly(path) else {
            return (None, None);
        };
        let Ok(ident) = fd_to_ident(fd.as_raw_fd()) else {
            return (None, None);
        };
        let key = self.alloc_key();
        let ev = kevent_entry(
            ident,
            EVFILT_VNODE,
            EV_ADD | EV_ENABLE | EV_CLEAR,
            VNODE_FLAGS,
            key,
        );
        if self.apply_changes(&[ev]).is_err() {
            return (None, None);
        }
        self.sources
            .insert(key, Source::FileVnode { id, is_file: true });
        (Some(fd), Some(key))
    }

    pub(super) fn unwatch_file(&mut self, id: WatchId) {
        if let Some(watch) = self.watches.remove(&id) {
            self.sources.remove(&watch.dir_key);
            if let Some(fkey) = watch.file_key {
                self.sources.remove(&fkey);
            }
            // Dropping `watch._dir_fd` and `watch.file_fd` closes both
            // descriptors and automatically removes their knotes from `kqueue`.
        }
    }

    pub(super) fn watch_process(&mut self, pid: u32, token: Token) -> io::Result<()> {
        let key = self.alloc_key();
        let ev = kevent_entry(
            u64::from(pid),
            EVFILT_PROC,
            EV_ADD | EV_ENABLE | EV_ONESHOT,
            NOTE_EXIT,
            key,
        );
        self.apply_changes(&[ev])?;
        self.sources.insert(key, Source::Proc { token, pid });
        self.procs.insert(pid, key);
        Ok(())
    }

    pub(super) fn unwatch_process(&mut self, pid: u32) -> io::Result<()> {
        let Some(key) = self.procs.remove(&pid) else {
            return Ok(());
        };
        self.sources.remove(&key);
        let ev = kevent_entry(u64::from(pid), EVFILT_PROC, EV_DELETE, 0, key);
        ignore_enoent(self.apply_changes(&[ev]))
    }

    pub(super) fn watch_memory_pressure(&mut self, token: Token) -> io::Result<bool> {
        let key = self.alloc_key();
        let status_ev = kevent_entry(
            0,
            EVFILT_MEMORYSTATUS,
            EV_ADD | EV_ENABLE | EV_CLEAR,
            NOTE_MEMORYSTATUS_PRESSURE_WARN | NOTE_MEMORYSTATUS_PRESSURE_CRITICAL,
            key,
        );
        if self.apply_changes(&[status_ev]).is_ok() {
            self.sources.insert(key, Source::MemoryPressure(token));
            return Ok(true);
        }

        let vm_ev = kevent_entry(
            0,
            EVFILT_VM,
            EV_ADD | EV_ENABLE | EV_CLEAR,
            NOTE_VM_PRESSURE,
            key,
        );
        self.apply_changes(&[vm_ev])?;
        self.sources.insert(key, Source::MemoryPressure(token));
        Ok(true)
    }

    pub(super) fn wait(
        &mut self,
        out: &mut Vec<RawEvent>,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        let count = wait_kevents(self.kq.as_raw_fd(), &mut self.kevent_buf, timeout)?;
        let mut io_indices: HashMap<Token, usize> = HashMap::new();
        let mut vnode_hits: Vec<(WatchId, bool)> = Vec::new();
        let mut exited_procs: Vec<u32> = Vec::new();

        for idx in 0..count {
            let ev = self.kevent_buf[idx];
            match self.sources.get(&ev.udata) {
                Some(Source::Fd(token)) => {
                    record_io_event(*token, &ev, &mut io_indices, out);
                }
                Some(Source::Signal) => {
                    if ev.ident == u64::try_from(SIGINT_NUM).unwrap_or(2) {
                        out.push(RawEvent::Signal(KernelSignal::Int));
                    } else if ev.ident == u64::try_from(SIGTERM_NUM).unwrap_or(15) {
                        out.push(RawEvent::Signal(KernelSignal::Term));
                    }
                }
                Some(Source::FileVnode { id, is_file }) => {
                    vnode_hits.push((*id, *is_file));
                }
                Some(Source::Proc { token, pid }) => {
                    out.push(RawEvent::ProcessExited {
                        token: *token,
                        pid: *pid,
                    });
                    exited_procs.push(*pid);
                }
                Some(Source::MemoryPressure(token)) => {
                    let level = if ev.filter == EVFILT_MEMORYSTATUS
                        && (ev.fflags & NOTE_MEMORYSTATUS_PRESSURE_CRITICAL) != 0
                    {
                        MemoryPressureLevel::Critical
                    } else {
                        MemoryPressureLevel::Warn
                    };
                    out.push(RawEvent::MemoryPressure {
                        token: *token,
                        level,
                    });
                }
                None => {}
            }
        }

        for pid in exited_procs {
            if let Some(key) = self.procs.remove(&pid) {
                self.sources.remove(&key);
            }
        }

        for (id, is_file) in vnode_hits {
            let target = if is_file { VnodeTarget::File } else { VnodeTarget::Parent };
            if self.handle_vnode_hit(id, target) {
                out.push(RawEvent::FileTouched(id));
            }
        }

        Ok(())
    }

    fn handle_vnode_hit(&mut self, id: WatchId, target: VnodeTarget) -> bool {
        let Some((path, old_snapshot, old_file_key)) = self
            .watches
            .get(&id)
            .map(|watch| (watch.path.clone(), watch.snapshot, watch.file_key))
        else {
            return false;
        };

        let new_snapshot = stat_snapshot(&path);
        let inode_changed = match (old_snapshot, new_snapshot) {
            (Some(old), Some(new)) => old.dev != new.dev || old.ino != new.ino,
            (None, Some(_)) | (Some(_), None) => true,
            (None, None) => false,
        };
        let changed = matches!(target, VnodeTarget::File) || new_snapshot != old_snapshot;

        if inode_changed {
            if let Some(fkey) = old_file_key {
                self.sources.remove(&fkey);
            }
            let (new_fd, new_key) = self.arm_file_vnode(id, &path);
            if let Some(watch) = self.watches.get_mut(&id) {
                watch.file_fd = new_fd;
                watch.file_key = new_key;
                watch.snapshot = new_snapshot;
            }
        } else if let Some(watch) = self.watches.get_mut(&id) {
            watch.snapshot = new_snapshot;
        }

        changed
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.watched_signals != 0 {
            uninstall_global_signal_ignores(self.watched_signals);
        }
    }
}

fn record_io_event(
    token: Token,
    ev: &Kevent64,
    io_indices: &mut HashMap<Token, usize>,
    out: &mut Vec<RawEvent>,
) {
    let readable = ev.filter == EVFILT_READ;
    let writable = ev.filter == EVFILT_WRITE;
    let hangup = (ev.flags & EV_EOF) != 0;
    let error = (ev.flags & EV_ERROR) != 0;

    if let Some(&idx) = io_indices.get(&token)
        && let Some(RawEvent::Io {
            token: _,
            readiness,
        }) = out.get_mut(idx)
    {
        readiness.readable |= readable;
        readiness.writable |= writable;
        readiness.hangup |= hangup;
        readiness.error |= error;
        return;
    }

    let idx = out.len();
    out.push(RawEvent::Io {
        token,
        readiness: Readiness {
            readable,
            writable,
            hangup,
            error,
        },
    });
    io_indices.insert(token, idx);
}

fn fd_to_ident(fd: RawFd) -> io::Result<u64> {
    let Ok(ident) = u64::try_from(fd) else {
        return Err(io::Error::new(ErrorKind::InvalidInput, "negative fd"));
    };
    Ok(ident)
}

fn ignore_enoent(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_evtonly(path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::from_bits_retain(O_EVTONLY_BITS) | OFlags::CLOEXEC;
    open(path, flags, Mode::empty()).map_err(io::Error::from)
}

fn stat_snapshot(path: &Path) -> Option<FileSnapshot> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(FileSnapshot {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.modified().ok(),
    })
}

const fn signal_bit(sig: KernelSignal) -> u8 {
    match sig {
        KernelSignal::Int => BIT_INT,
        KernelSignal::Term => BIT_TERM,
    }
}
