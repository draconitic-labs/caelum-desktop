//! Start-up handoff with caelum-session.
//!
//! The session binds the Wayland socket itself and passes the listening fd
//! as `CAELUM_WAYLAND_FD` (name in `CAELUM_WAYLAND_DISPLAY`), so its own
//! start-up overlaps the compositor's; clients that connect early wait in
//! the kernel's backlog. `CAELUM_READY_FD` is a pipe for the lines
//! `DISPLAY=:N` and `ADOPTED` (both sockets are this compositor's; the
//! session starts its units beside the set-up that follows),
//! `WAYLAND_DISPLAY=<name>` (clients are about to be served), `DISPLAY=:N`
//! (Xwayland is up) and `READY` (outputs are up). Without the variables the
//! compositor binds its own socket and prints `WAYLAND_DISPLAY=<name>` on
//! standard output once it is up, which the session also accepts.

use std::cell::Cell;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};
use smithay::xwayland::X11Display;

use crate::state::{ClientState, State};
use crate::xwayland;

const VARS: [&str; 3] = [
    "CAELUM_WAYLAND_FD",
    "CAELUM_WAYLAND_DISPLAY",
    "CAELUM_READY_FD",
];

/// What the session handed over.
#[derive(Default)]
pub struct Handoff {
    /// The listening Wayland socket and its name.
    pub listener: Option<(UnixListener, String)>,
    /// The readiness pipe.
    pub ready: Option<File>,
}

impl Handoff {
    /// Takes the handoff from the environment and removes it there, so
    /// programs the compositor starts inherit neither the variables nor
    /// the fds. Must run before any other thread exists.
    pub fn take_from_env() -> Result<Handoff, String> {
        let listener = match inherited_fd("CAELUM_WAYLAND_FD")? {
            Some(fd) => {
                if !is_listening_socket(fd.as_raw_fd()) {
                    return Err("CAELUM_WAYLAND_FD is not a listening socket".into());
                }
                let name = std::env::var("CAELUM_WAYLAND_DISPLAY")
                    .map_err(|_| "CAELUM_WAYLAND_FD is set without CAELUM_WAYLAND_DISPLAY")?;
                let listener = UnixListener::from(fd);
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("CAELUM_WAYLAND_FD: {e}"))?;
                Some((listener, name))
            }
            None => None,
        };
        let ready = inherited_fd("CAELUM_READY_FD")?.map(File::from);
        for var in VARS {
            // SAFETY: called at the top of `main`, before any thread exists.
            unsafe { std::env::remove_var(var) };
        }
        Ok(Handoff { listener, ready })
    }

    /// Tells the session that its socket is taken over, and takes the
    /// display number for Xwayland. From here a client that connects to
    /// either waits in the backlog and is served after the set-up, so the
    /// session need not wait for the set-up to start its units.
    ///
    /// `DISPLAY` goes first: a unit that starts without it never gets it
    /// (kded6 starts the X11 apps' settings daemon). So without a number for
    /// an Xwayland that is there, nothing is said, and the units start later.
    pub fn adopted(&mut self) -> Option<X11Display> {
        let (Some(_), Some(pipe)) = (&self.listener, &mut self.ready) else {
            return None;
        };
        // Set by the session once a compositor announced it, so this one
        // follows one that crashed: the units run, and that one's Xwayland
        // may still be giving up the number they know.
        if std::env::var_os("DISPLAY").is_some() {
            return None;
        }
        let x11 = match xwayland::installed().then(|| xwayland::reserve(None)) {
            Some(Err(e)) => {
                tracing::warn!("no display number for Xwayland yet: {e}");
                return None;
            }
            x => x.and_then(Result::ok),
        };
        let display = x11.as_ref().map(|x| format!("DISPLAY=:{}\n", x.number()));
        let lines = display.unwrap_or_default() + "ADOPTED\n";
        if let Err(e) = pipe.write_all(lines.as_bytes()) {
            tracing::warn!("readiness pipe: {e}");
        }
        x11
    }
}

/// An fd number from `var`, checked open and made close-on-exec.
fn inherited_fd(var: &str) -> Result<Option<OwnedFd>, String> {
    let Some(value) = std::env::var_os(var) else {
        return Ok(None);
    };
    let raw: RawFd = value
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| format!("{var}={value:?} is not a file descriptor"))?;
    // SAFETY: fcntl on an fd number only queries or sets its flags.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(format!("{var}={raw} is not open"));
    }
    // SAFETY: the session passed this fd to this process for this purpose;
    // it is open (checked above) and nothing else here owns it.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(raw) }))
}

fn is_listening_socket(fd: RawFd) -> bool {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `value` and `len` are valid for writes of the sizes given.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&raw mut value).cast(),
            &mut len,
        )
    };
    r == 0 && value != 0
}

/// How long the listener rests after a failed accept.
const REST: Duration = Duration::from_millis(100);
/// The least time between two warnings about failed accepts.
const WARN_EVERY: Duration = Duration::from_secs(10);

/// Accepts Wayland clients from an inherited listening socket.
pub fn insert_listener(
    loop_handle: &LoopHandle<'static, State>,
    listener: UnixListener,
) -> Result<(), String> {
    listen(loop_handle, listener, |stream, state: &mut State| {
        if let Err(e) = state
            .display_handle
            .insert_client(stream, Arc::new(ClientState::default()))
        {
            tracing::warn!("adding wayland client: {e}");
        }
    })
    .map_err(|e| format!("inherited wayland socket source: {e}"))
}

/// Puts `listener` on `handle`'s loop; each client accepted goes to `add`.
/// The source goes once the socket is shut, and rests [`REST`] after a
/// failed accept: out of fds (EMFILE) and the like, the client stays
/// queued and the socket readable.
fn listen<D: 'static>(
    handle: &LoopHandle<'static, D>,
    listener: UnixListener,
    mut add: impl FnMut(UnixStream, &mut D) + 'static,
) -> Result<(), String> {
    // Weak: the source must not keep its own loop alive.
    let weak = handle.downgrade();
    let token = Rc::new(Cell::new(None));
    let own = token.clone();
    let mut warned = Warned::default();
    let t = handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, data| {
                let e = match accept_waiting(listener, |stream| add(stream, data)) {
                    Ok(next) => return Ok(next),
                    Err(e) => e,
                };
                warned.warn(&e);
                let (Some(handle), Some(t)) = (weak.upgrade(), own.get()) else {
                    return Ok(PostAction::Continue);
                };
                let weak = weak.clone();
                let rest = Timer::from_duration(REST);
                let woken = handle.insert_source(rest, move |_, _, _| {
                    if let Some(Err(e)) = weak.upgrade().map(|h| h.enable(&t)) {
                        tracing::warn!("wayland socket source: {e}");
                    }
                    TimeoutAction::Drop
                });
                Ok(match woken {
                    Ok(_) => PostAction::Disable,
                    Err(_) => PostAction::Continue,
                })
            },
        )
        .map_err(|e| e.to_string())?;
    token.set(Some(t));
    Ok(())
}

/// Warns about failed accepts at most every [`WARN_EVERY`].
#[derive(Default)]
struct Warned {
    last: Option<Instant>,
    quiet: u32,
}

impl Warned {
    fn warn(&mut self, e: &std::io::Error) {
        if self.last.is_some_and(|t| t.elapsed() < WARN_EVERY) {
            self.quiet += 1;
            return;
        }
        tracing::warn!(
            "accepting a wayland client: {e}; trying again every {} ms ({} more since the last warning)",
            REST.as_millis(),
            self.quiet
        );
        self.last = Some(Instant::now());
        self.quiet = 0;
    }
}

/// Accepts every client waiting on `listener`; whether its source stays.
/// Once the session has shut the socket (it does before every ending),
/// the socket stays readable with nothing to accept: the source goes
/// instead of waking the loop again and again. A failed accept is the
/// caller's to handle.
fn accept_waiting(
    listener: &UnixListener,
    mut add: impl FnMut(UnixStream),
) -> std::io::Result<PostAction> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => add(stream),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if !shut(listener) {
                    return Ok(PostAction::Continue);
                }
                tracing::info!("the wayland socket was shut: no new clients");
                return Ok(PostAction::Remove);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether `listener` was shut for reading, through any copy of it. Poll
/// then reports POLLRDHUP; SO_ACCEPTCONN still says listening.
fn shut(listener: &UnixListener) -> bool {
    let mut p = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: one valid pollfd; a zero timeout does not wait.
    let n = unsafe { libc::poll(&mut p, 1, 0) };
    n == 1 && p.revents & libc::POLLRDHUP != 0
}

/// The write end of [`quit_on_signals`]'s pipe.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_quit_signal(_: libc::c_int) {
    // Async-signal-safe: one write(2), errno kept for the interrupted code.
    // SAFETY: errno is this thread's; the fd outlives every handler call.
    unsafe {
        let errno = *libc::__errno_location();
        let b = 1u8;
        libc::write(
            SIGNAL_PIPE.load(Ordering::Relaxed),
            (&raw const b).cast(),
            1,
        );
        *libc::__errno_location() = errno;
    }
}

/// A compositor on its own socket (no session to restart it: tests,
/// manual runs) quits cleanly on SIGTERM and SIGINT, so
/// [`State::shutdown`] removes the socket before the clients lose the
/// compositor. Under caelum-session SIGTERM keeps its default action: the
/// session restarts a compositor killed by a signal it did not send, as
/// KWin's wrapper restarts a kwin_wayland that exits on SIGTERM.
pub fn quit_on_signals(handle: &LoopHandle<'static, State>) -> Result<(), String> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two fds pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("signal pipe: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: pipe2 just opened both fds; nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // The handler writes to it for the life of the process.
    SIGNAL_PIPE.store(
        std::os::fd::IntoRawFd::into_raw_fd(write),
        Ordering::Relaxed,
    );
    handle
        .insert_source(
            Generic::new(File::from(read), Interest::READ, Mode::Level),
            |_, _, state| {
                tracing::info!("SIGTERM or SIGINT: quitting");
                state.loop_signal.stop();
                Ok(PostAction::Remove)
            },
        )
        .map_err(|e| format!("signal pipe source: {e}"))?;
    for sig in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: a zeroed sigaction with a handler and an empty mask is
        // valid; the handler only writes to the pipe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_quit_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(format!("sigaction: {}", std::io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

/// Makes the session's listening socket refuse new clients, for good and
/// through every copy of it: a client that connects after this compositor
/// quit gets ECONNREFUSED and gives up (Qt exits cleanly) instead of
/// waiting in a backlog the session closes when it ends. Only a clean
/// quit does this; the session ends with a compositor that exits 0, and
/// restarts on the same socket one that crashed.
pub fn stop_accepting(listener: &UnixListener) {
    // SAFETY: the fd is open for the duration of the call.
    if unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RD) } != 0 {
        tracing::debug!(
            "wayland socket shutdown: {}",
            std::io::Error::last_os_error()
        );
    }
}

impl State {
    /// Announces a start-up line to the session (`WAYLAND_DISPLAY=<name>`,
    /// `DISPLAY=:N`, `READY`). Without a readiness pipe this does nothing:
    /// `main` prints `WAYLAND_DISPLAY=` on standard output instead.
    pub fn announce(&mut self, line: &str) {
        let Some(pipe) = self.ready.as_mut() else {
            return;
        };
        if let Err(e) = pipe.write_all(format!("{line}\n").as_bytes()) {
            tracing::warn!("readiness pipe: {e}");
            self.ready = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::SocketAddr;

    use smithay::reexports::calloop::EventLoop;

    use super::*;

    /// Dispatches `ev` for `ms`; how many times dispatch returned (a source
    /// that wakes the loop at once each time returns thousands).
    fn dispatches<D>(ev: &mut EventLoop<D>, data: &mut D, ms: u64) -> usize {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut n = 0;
        while Instant::now() < end {
            ev.dispatch(Some(Duration::from_millis(20)), data).unwrap();
            n += 1;
        }
        n
    }

    /// Run by `a_listener_out_of_fds_rests` only, in a process of its own:
    /// it lowers that process's fd limit.
    #[test]
    fn out_of_fds_victim() {
        if std::env::var_os("CAELUM_TEST_OUT_OF_FDS").is_none() {
            return;
        }
        let name = format!("caelum-comp-test-fds-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut ev: EventLoop<usize> = EventLoop::try_new().unwrap();
        listen(&ev.handle(), listener, |_, taken: &mut usize| *taken += 1).unwrap();
        let waiting = UnixStream::connect_addr(&addr).unwrap();
        let null = File::open("/dev/null").unwrap();
        // No fd left: the limit just above the highest open, holes filled.
        let mut saved = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `saved` is valid for writes.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut saved) },
            0
        );
        let highest = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok())
            .max()
            .unwrap();
        let low = libc::rlimit {
            rlim_cur: highest + 1,
            ..saved
        };
        // SAFETY: plain setrlimit on this process.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
        let mut filled = Vec::new();
        loop {
            // SAFETY: dup of an open fd; a new fd is closed below.
            let fd = unsafe { libc::dup(null.as_raw_fd()) };
            if fd < 0 {
                break;
            }
            filled.push(fd);
        }
        let mut taken = 0;
        let n = dispatches(&mut ev, &mut taken, 400);
        assert_eq!(taken, 0);
        assert!(n < 60, "{n} dispatches in 400 ms: the failed accepts spin");
        // Fds again: within one rest the client is taken.
        // SAFETY: as above.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &saved) }, 0);
        dispatches(&mut ev, &mut taken, 300);
        assert_eq!(taken, 1);
        for fd in filled {
            // SAFETY: dup'ed above, closed once.
            unsafe { libc::close(fd) };
        }
        drop(waiting);
    }

    /// Out of fds, accept fails (EMFILE) with the client still queued and
    /// the socket readable: the source rests and tries again, rather than
    /// wake the loop at once each time, and takes the client once fds are
    /// free.
    #[test]
    fn a_listener_out_of_fds_rests() {
        let me = concat!(module_path!(), "::out_of_fds_victim");
        let me = me.split_once("::").map_or(me, |(_, rest)| rest);
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", me, "--test-threads=1", "--nocapture"])
            .env("CAELUM_TEST_OUT_OF_FDS", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("1 passed"), "{text}");
    }

    /// The session shuts its copy of the socket before every ending: the
    /// listener stays readable while accept says EAGAIN. Until then a
    /// waiting client is taken and the source stays; after it, the source
    /// goes instead of waking the loop again and again.
    #[test]
    fn a_listener_the_session_shut_leaves_the_loop() {
        let name = format!("caelum-comp-test-listener-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let session = listener.try_clone().unwrap();
        let waiting = UnixStream::connect_addr(&addr).unwrap();
        let mut ev: EventLoop<(usize, usize)> = EventLoop::try_new().unwrap();
        ev.handle()
            .insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                |_, l, (wakeups, taken)| {
                    *wakeups += 1;
                    accept_waiting(l, |_| *taken += 1)
                },
            )
            .unwrap();
        let mut seen = (0, 0);
        let mut run = |seen: &mut (usize, usize)| {
            let end = Instant::now() + Duration::from_millis(150);
            while Instant::now() < end {
                ev.dispatch(Some(Duration::from_millis(20)), seen).unwrap();
            }
        };
        run(&mut seen);
        assert_eq!(seen, (1, 1), "(wake-ups, clients taken)");
        stop_accepting(&session);
        run(&mut seen);
        assert_eq!(seen, (2, 1), "(wake-ups, clients taken)");
        assert!(UnixStream::connect_addr(&addr).is_err());
        drop(waiting);
    }
}
