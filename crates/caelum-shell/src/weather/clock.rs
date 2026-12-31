//! A thread's sleep until a wall-clock instant or a nudge from another
//! thread, whichever comes first.
//!
//! A `timerfd` on `CLOCK_REALTIME` with an absolute deadline fires at once
//! after a suspend that slept through the deadline (a `CLOCK_MONOTONIC`
//! timer would fire up to one whole period late), and wakes early when the
//! clock is set, so the caller can re-plan. An `eventfd` carries the nudges.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub struct Clock {
    timer: OwnedFd,
    nudge: OwnedFd,
}

/// Why [`Clock::sleep`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Woken {
    /// The deadline passed (or the wall clock jumped).
    pub timer: bool,
    /// [`Clock::nudge`] was called.
    pub nudged: bool,
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

impl Clock {
    pub fn new() -> io::Result<Clock> {
        // SAFETY: plain syscalls; each returned descriptor is owned once.
        unsafe {
            let timer = check(libc::timerfd_create(
                libc::CLOCK_REALTIME,
                libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
            ))?;
            let timer = OwnedFd::from_raw_fd(timer);
            let nudge = check(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK))?;
            Ok(Clock {
                timer,
                nudge: OwnedFd::from_raw_fd(nudge),
            })
        }
    }

    /// Wakes a thread in [`Clock::sleep`] (from any thread).
    pub fn nudge(&self) {
        let one: u64 = 1;
        // SAFETY: writes 8 bytes from a live u64 to our eventfd.
        unsafe {
            libc::write(self.nudge.as_raw_fd(), (&raw const one).cast(), 8);
        }
    }

    /// Sleeps until `deadline_ms` (Unix milliseconds; `None`: no deadline)
    /// or a nudge.
    pub fn sleep(&self, deadline_ms: Option<i64>) -> Woken {
        let value = match deadline_ms {
            // A zero `it_value` disarms, so a past deadline becomes 1 ns.
            Some(ms) => libc::timespec {
                tv_sec: ms.div_euclid(1000).max(0) as libc::time_t,
                tv_nsec: (ms.rem_euclid(1000) * 1_000_000).max(1) as libc::c_long,
            },
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        };
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: value,
        };
        // SAFETY: valid descriptor and a live itimerspec.
        unsafe {
            libc::timerfd_settime(
                self.timer.as_raw_fd(),
                libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET,
                &spec,
                std::ptr::null_mut(),
            );
        }
        let mut fds = [
            libc::pollfd {
                fd: self.timer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.nudge.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // SAFETY: two live pollfds.
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if r >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let drain = |fd: &OwnedFd| {
            let mut buf = 0u64;
            // SAFETY: reads at most 8 bytes into a live u64. A cancelled
            // timer (clock set) reads ECANCELED, which counts as a wake.
            unsafe { libc::read(fd.as_raw_fd(), (&raw mut buf).cast(), 8) };
        };
        let timer = fds[0].revents != 0;
        let nudged = fds[1].revents != 0;
        if timer {
            drain(&self.timer);
        }
        if nudged {
            drain(&self.nudge);
        }
        Woken { timer, nudged }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn deadline_and_nudge() {
        let c = Clock::new().unwrap();
        let t = Instant::now();
        let w = c.sleep(Some(super::super::time::now_ms() + 30));
        assert!(w.timer && !w.nudged);
        assert!(t.elapsed() >= Duration::from_millis(20));
        // A past deadline returns at once.
        assert!(c.sleep(Some(0)).timer);
        let c = Arc::new(c);
        let c2 = c.clone();
        let h = std::thread::spawn(move || c2.sleep(None));
        std::thread::sleep(Duration::from_millis(20));
        c.nudge();
        let w = h.join().unwrap();
        assert!(w.nudged && !w.timer);
    }
}
