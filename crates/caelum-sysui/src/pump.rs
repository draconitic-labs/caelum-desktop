//! Runs a service's file descriptors inside wisp's event loop, so a D-Bus
//! service and its dialogs share one thread and sleep in one `poll`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use wisp::Proxy;
use wisp::ext::{LoopSource, PollFd, add_loop_source};

pub const POLLIN: i16 = libc::POLLIN;
pub const POLLERR: i16 = libc::POLLERR;
pub const POLLHUP: i16 = libc::POLLHUP;

/// Readable, or closed by the other end (a read then returns what is left and EOF).
pub fn readable(fd: &PollFd) -> bool {
    fd.revents & (POLLIN | POLLHUP | POLLERR) != 0
}

/// Something that waits on file descriptors: a bus connection, helper pipes.
pub trait Service {
    /// What the service hands to the app after dispatching (dialogs to open).
    type Out: Send + 'static;
    /// Pushes the descriptors to watch; returns the longest the loop may
    /// sleep (`None`: no limit).
    fn fds(&self, out: &mut Vec<PollFd>) -> Option<Duration>;
    /// Handles what happened to the descriptors pushed by [`Service::fds`],
    /// in the same order.
    fn dispatch(&mut self, fds: &[PollFd], out: &mut Vec<Self::Out>);
}

struct Pump<S: Service, M> {
    service: Rc<RefCell<S>>,
    proxy: Proxy<M>,
    wrap: fn(S::Out) -> M,
}

impl<S: Service, M: Send + 'static> LoopSource for Pump<S, M> {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        self.service.borrow().fds(fds)
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        let mut out = Vec::new();
        self.service.borrow_mut().dispatch(fds, &mut out);
        for o in out {
            self.proxy.send((self.wrap)(o));
        }
    }
}

/// Has wisp's loop on this thread wait on `service` for as long as the app
/// runs; what it hands out arrives in `App::update` as `wrap(out)`.
pub fn attach<S: Service + 'static, M: Send + 'static>(
    service: Rc<RefCell<S>>,
    proxy: Proxy<M>,
    wrap: fn(S::Out) -> M,
) {
    add_loop_source(Pump {
        service,
        proxy,
        wrap,
    });
}

/// One wait and dispatch without wisp, for tests and tools: polls the
/// service's descriptors for at most `timeout` and returns what it handed out.
pub fn step<S: Service>(service: &mut S, timeout: Duration) -> std::io::Result<Vec<S::Out>> {
    let mut fds = Vec::new();
    let limit = service.fds(&mut fds);
    let wait = limit.map_or(timeout, |l| l.min(timeout));
    let mut raw: Vec<libc::pollfd> = fds
        .iter()
        .map(|f| libc::pollfd {
            fd: f.fd,
            events: f.events,
            revents: 0,
        })
        .collect();
    let ms = wait.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: `raw` is a valid array of `raw.len()` pollfd structs for the call's duration.
    let n = unsafe { libc::poll(raw.as_mut_ptr(), raw.len() as libc::nfds_t, ms) };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::Interrupted {
            Ok(Vec::new())
        } else {
            Err(e)
        };
    }
    for (f, r) in fds.iter_mut().zip(&raw) {
        f.revents = r.revents;
    }
    let mut out = Vec::new();
    service.dispatch(&fds, &mut out);
    Ok(out)
}
