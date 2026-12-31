//! Watches the desktop folder with inotify (no polling): a burst of
//! changes (a copy, an unpack) becomes one rescan 50 ms after the last
//! event. While the folder is missing, nothing is watched; the next loop
//! wake after it reappears arms the watch again.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::ext::{LoopSource, PollFd};

const SETTLE: Duration = Duration::from_millis(50);

pub struct FolderWatch {
    fd: OwnedFd,
    dir: PathBuf,
    wd: Option<i32>,
    due: Option<Instant>,
    changed: Box<dyn Fn()>,
}

impl FolderWatch {
    pub fn new(dir: PathBuf, changed: impl Fn() + 'static) -> std::io::Result<FolderWatch> {
        // SAFETY: plain syscall; the result is checked.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor we own.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut w = FolderWatch {
            fd,
            dir,
            wd: None,
            due: None,
            changed: Box::new(changed),
        };
        w.arm();
        Ok(w)
    }

    fn arm(&mut self) {
        let Ok(c) = CString::new(self.dir.as_os_str().as_bytes()) else {
            return;
        };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        // SAFETY: valid descriptor and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) };
        self.wd = (wd >= 0).then_some(wd);
    }

    /// Reads every queued event; true if there were any.
    fn drain(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let mut any = false;
        loop {
            // SAFETY: reading into a buffer we own, within its length.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return any;
            }
            any = true;
            let mut off = 0usize;
            while off + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                // SAFETY: the kernel writes whole events; read unaligned.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast()) };
                if ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    self.wd = None;
                }
                off += std::mem::size_of::<libc::inotify_event>() + ev.len as usize;
            }
        }
    }
}

impl LoopSource for FolderWatch {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        if self.wd.is_none() && self.dir.is_dir() {
            self.arm();
            // It may have filled while unwatched.
            self.due.get_or_insert_with(Instant::now);
        }
        fds.push(PollFd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        self.due
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        if fds.first().is_some_and(|f| f.revents & libc::POLLIN != 0) && self.drain() {
            self.due = Some(Instant::now() + SETTLE);
        }
        if self.due.is_some_and(|d| d <= Instant::now()) {
            self.due = None;
            (self.changed)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn turn(w: &mut FolderWatch) {
        let mut fds = Vec::new();
        let wait = w.prepare(&mut fds);
        // Rounded up, as the loop does, so a turn never wakes early.
        let ms = wait.map_or(200, |d| d.as_micros().div_ceil(1000) as i32);
        let mut p = libc::pollfd {
            fd: fds[0].fd,
            events: fds[0].events,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, ms) };
        fds[0].revents = p.revents;
        w.dispatch(&fds);
    }

    #[test]
    fn a_burst_of_changes_is_one_rescan() {
        let d = crate::wallpaper::mailbox::tests::scratch("icons-watch");
        let n = Rc::new(Cell::new(0));
        let seen = n.clone();
        let mut w = FolderWatch::new(d.clone(), move || seen.set(seen.get() + 1)).unwrap();
        for i in 0..5 {
            std::fs::write(d.join(format!("f{i}")), "x").unwrap();
        }
        for _ in 0..6 {
            turn(&mut w);
        }
        assert_eq!(n.get(), 1);
        // Nothing new: no rescan, no timeout.
        let mut fds = Vec::new();
        assert_eq!(w.prepare(&mut fds), None);
        std::fs::rename(d.join("f0"), d.join("g0")).unwrap();
        for _ in 0..4 {
            turn(&mut w);
        }
        assert_eq!(n.get(), 2);
        std::fs::remove_dir_all(d).unwrap();
    }
}
