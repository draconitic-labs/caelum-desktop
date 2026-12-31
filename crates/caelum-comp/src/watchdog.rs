//! What the compositor does when it hangs.
//!
//! **Frames.** An output waits for each frame twice: for the timer that
//! starts it, and for the page flip that ends it. Neither wait has an end
//! of its own, and while it lasts nothing on that output is drawn: a lost
//! flip event would freeze the screen for good with everything else
//! running. So while any output waits, one timer looks at them every
//! [`FRAME_CHECK`]. An output found in the very same wait twice in a row is
//! stuck (a frame takes milliseconds), and is started again
//! ([`State::frame_stuck`]). The timer goes when every output is idle, so
//! an idle desktop is not woken.
//!
//! **The event loop.** A call that never returns stops everything, this
//! module's timer too. [`Beat`] counts the loop's turns, and a thread reads
//! the count every [`TICK`] (while the loop sleeps, so does the thread).
//! When one turn lasts, the thread writes down where the main thread is
//! ([`report`]), kills Xwayland if that is what does not answer (Wayland
//! windows stay), and at last aborts, so the session starts a new
//! compositor and systemd-coredump keeps the old one's memory for a look.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::thread::Thread;
use std::time::Duration;

use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{
    self, EventIterator, EventSource, LoopHandle, Poll, PostAction, Readiness, Token, TokenFactory,
};

use crate::output::Redraw;
use crate::state::State;

/// How often waiting outputs are looked at; a frame that waits this long
/// is stuck.
const FRAME_CHECK: Duration = Duration::from_secs(1);

/// What an output waits for. Two waits are the same one only if they began
/// at the same moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// The timer of a frame planned to start then.
    Start(Duration),
    /// The end of the frame started then.
    Flip(Option<Duration>),
}

/// The frame watchdog's state, in `State`.
#[derive(Debug, Default)]
pub struct Frames {
    /// The timer runs.
    armed: bool,
    /// Every output's wait at the last look, and how many looks it has
    /// lasted.
    waits: Vec<(Output, Wait, u32)>,
}

impl State {
    /// Hook (`output.rs`): an output that was idle has a frame queued.
    pub fn watch_frames(&mut self) {
        if self.frames.armed {
            return;
        }
        let timer = Timer::from_duration(FRAME_CHECK);
        let res = self.loop_handle.insert_source(timer, |_, _, state| {
            if state.check_frames() {
                TimeoutAction::ToDuration(FRAME_CHECK)
            } else {
                state.frames.armed = false;
                TimeoutAction::Drop
            }
        });
        match res {
            Ok(_) => self.frames.armed = true,
            Err(e) => tracing::warn!("frame watchdog: {e}"),
        }
    }

    /// Restarts the outputs that are stuck. Whether any output waits.
    fn check_frames(&mut self) -> bool {
        // Back from another VT every frame is queued anew.
        if !self.backend.frames_run() {
            self.frames.waits.clear();
            return false;
        }
        let before = std::mem::take(&mut self.frames.waits);
        for o in &self.outputs {
            let wait = match o.redraw {
                Redraw::Idle => continue,
                Redraw::Queued(plan) => Wait::Start(plan.start),
                Redraw::InFlight { .. } => Wait::Flip(o.frame_clock.last_start()),
            };
            let looks = before
                .iter()
                .find(|(output, w, _)| *output == o.output && *w == wait)
                .map_or(0, |(_, _, looks)| looks + 1);
            self.frames.waits.push((o.output.clone(), wait, looks));
        }
        let stuck: Vec<_> = self
            .frames
            .waits
            .iter()
            .filter(|(_, _, looks)| *looks > 0)
            .cloned()
            .collect();
        for (output, wait, looks) in stuck {
            self.frame_stuck(&output, wait, looks);
        }
        !self.frames.waits.is_empty()
    }

    /// `output` has been in `wait` for `looks` checks: a new frame.
    fn frame_stuck(&mut self, output: &Output, wait: Wait, looks: u32) {
        let now = self.monotonic_now();
        match wait {
            Wait::Start(at) => tracing::error!(
                output = %output.name(),
                planned_ms_ago = now.as_millis() as i64 - at.as_millis() as i64,
                "frozen: the queued frame did not start; starting another"
            ),
            Wait::Flip(at) => {
                let ms = at.map_or(0, |at| now.saturating_sub(at).as_millis() as u64);
                if !crate::backend::flip_lost(self, output, ms, looks) {
                    return;
                }
            }
        }
        let Some(o) = self.output_state(output) else {
            return;
        };
        o.redraw = Redraw::Idle;
        let timer = o.frame_timer.take();
        // The next frame starts at once, not on a grid that may be wrong.
        let refresh = output.current_mode().map_or(60_000, |m| m.refresh);
        o.frame_clock.set_refresh(refresh);
        if let Some(t) = timer {
            self.loop_handle.remove(t);
        }
        self.queue_redraw(output);
    }
}

/// Even while the loop sleeps in `epoll_wait`, odd while it works; another
/// number for every turn.
static TURN: AtomicU32 = AtomicU32::new(0);

/// The watchdog thread, and whether it sleeps until the loop's next turn.
static THREAD: OnceLock<Thread> = OnceLock::new();
static PARKED: AtomicBool = AtomicBool::new(false);

/// The X11 window manager's connection, -1 without one.
static X11: AtomicI32 = AtomicI32::new(-1);

/// Hook (`xwayland.rs`): the connection to Xwayland, or its end.
pub fn x11_connection(fd: Option<i32>) {
    X11.store(fd.unwrap_or(-1), Ordering::Relaxed);
}

/// An event source without events, for calloop's calls around each sleep.
struct Beat;

impl EventSource for Beat {
    type Event = ();
    type Metadata = ();
    type Ret = ();
    type Error = std::io::Error;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn process_events<F>(&mut self, _: Readiness, _: Token, _: F) -> Result<PostAction, Self::Error>
    where
        F: FnMut((), &mut ()),
    {
        Ok(PostAction::Continue)
    }

    fn register(&mut self, _: &mut Poll, _: &mut TokenFactory) -> calloop::Result<()> {
        Ok(())
    }

    fn reregister(&mut self, _: &mut Poll, _: &mut TokenFactory) -> calloop::Result<()> {
        Ok(())
    }

    fn unregister(&mut self, _: &mut Poll) -> calloop::Result<()> {
        Ok(())
    }

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        let turn = TURN.load(Ordering::Relaxed);
        TURN.store((turn | 1).wrapping_add(1), Ordering::Relaxed);
        crate::stats::turn_ends();
        Ok(None)
    }

    fn before_handle_events(&mut self, _: EventIterator<'_>) {
        // Sequentially consistent with `watch`'s two: either this sees the
        // thread parked, or the thread sees the new turn and does not park.
        TURN.store(TURN.load(Ordering::Relaxed) | 1, Ordering::SeqCst);
        crate::stats::turn_begins();
        if PARKED.load(Ordering::SeqCst)
            && let Some(thread) = THREAD.get()
        {
            thread.unpark();
        }
    }
}

/// How often the thread looks at the loop.
const TICK: Duration = Duration::from_secs(5);
/// What it does after a turn has lasted this many ticks: a report (after
/// 5 to 10 s; a modeset that times out in the driver takes 3), Xwayland
/// killed if it is the one not answering, and the end.
const REPORT: u32 = 1;
const KILL_X11: u32 = 2;
const ABORT: u32 = 6;

/// Watches the loop, which runs on the calling thread, from now on.
pub fn watch_loop(handle: &LoopHandle<'static, State>) {
    if let Err(e) = handle.insert_source(Beat, |(), (), _| {}) {
        tracing::warn!("loop watchdog: {e}");
        return;
    }
    // SAFETY: no arguments, cannot fail.
    let main = unsafe { libc::gettid() };
    if let Err(e) = catch_backtrace_signal() {
        tracing::warn!("loop watchdog: no backtraces: {e}");
    }
    let thread = std::thread::Builder::new()
        .name("watchdog".into())
        .stack_size(256 * 1024)
        .spawn(move || watch(main));
    match thread {
        Ok(t) => {
            let _ = THREAD.set(t.thread().clone());
        }
        Err(e) => tracing::warn!("loop watchdog: {e}"),
    }
}

/// The watchdog thread. It counts its own ticks instead of the clock, so
/// time spent stopped (suspended, or under a debugger) is not a hang.
fn watch(main: libc::pid_t) {
    let (mut last, mut ticks, mut faults) = (0, 0, 0);
    loop {
        std::thread::sleep(TICK);
        let turn = TURN.load(Ordering::Relaxed);
        if turn.is_multiple_of(2) || turn != last {
            if ticks >= REPORT {
                say("the event loop runs again");
            }
            if turn.is_multiple_of(2) && turn == last {
                PARKED.store(true, Ordering::SeqCst);
                while TURN.load(Ordering::SeqCst) == turn {
                    std::thread::park();
                }
                PARKED.store(false, Ordering::Relaxed);
            }
            (last, ticks) = (turn, 0);
            continue;
        }
        // Slow because its memory comes back from swap: not a hang.
        let now = major_faults(main);
        let swapping = ticks > 0 && now != faults;
        faults = now;
        if swapping {
            continue;
        }
        ticks += 1;
        match ticks {
            REPORT => {
                report(main, "the event loop has not turned for 5 s");
                // The backtrace faults too.
                faults = major_faults(main);
            }
            KILL_X11 if x11_waits() => match xwayland(main) {
                Some(pid) => {
                    say(&format!(
                        "Xwayland (pid {pid}) does not read its requests; killing it"
                    ));
                    // SAFETY: a child of this process that was not reaped,
                    // so the pid is still its own.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                None => say("Xwayland does not read its requests, and is not to be found"),
            },
            ABORT => {
                report(main, "the event loop has not turned for 30 s; aborting");
                std::process::abort();
            }
            _ => {}
        }
    }
}

/// A line in the log, past `tracing`: the main thread may hold its locks.
fn say(line: &str) {
    let line = format!("caelum-comp watchdog: {line}\n");
    // SAFETY: writes an initialised buffer to standard error.
    unsafe { libc::write(2, line.as_ptr().cast(), line.len()) };
}

/// Where the main thread is: its state, the kernel function and system
/// call it waits in, what the process holds, and its backtrace.
fn report(main: libc::pid_t, what: &str) {
    let task = |f: &str| {
        std::fs::read_to_string(format!("/proc/self/task/{main}/{f}"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|e| e.to_string())
    };
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rss = status
        .lines()
        .find(|l| l.starts_with("VmRSS"))
        .unwrap_or("");
    let files = std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count());
    say(&format!(
        "{what}\n  wchan {}\n  syscall {}\n  stat {}\n  {rss}, {files} open files, Xwayland {}\n  backtrace (addr2line -Cfie caelum-comp +0x...):",
        task("wchan"),
        task("syscall"),
        task("stat"),
        if x11_waits() {
            "does not read its requests"
        } else {
            "answers or is not used"
        },
    ));
    // SAFETY: sends a signal with a handler to a thread of this process.
    unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), main, backtrace_signal()) };
    // It is written by the main thread; let it finish.
    std::thread::sleep(Duration::from_millis(200));
}

/// Requests to Xwayland it has not read. It reads them within
/// milliseconds unless it hangs or another X11 client has grabbed it.
fn x11_waits() -> bool {
    let fd = X11.load(Ordering::Relaxed);
    let mut unread: libc::c_int = 0;
    // SAFETY: SIOCOUTQ writes one int; a descriptor closed meanwhile gives
    // an error.
    fd >= 0 && unsafe { libc::ioctl(fd, libc::TIOCOUTQ, &mut unread) } == 0 && unread > 0
}

fn xwayland(main: libc::pid_t) -> Option<libc::pid_t> {
    std::fs::read_to_string(format!("/proc/self/task/{main}/children"))
        .ok()?
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .find(|p| {
            std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "Xwayland")
        })
}

/// Page faults of thread `tid` that waited for a disk (`majflt`).
fn major_faults(tid: libc::pid_t) -> u64 {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
        .ok()
        .and_then(|s| {
            // Fields after the name in parentheses, which may hold spaces.
            let rest = s.rsplit_once(')')?.1;
            rest.split_whitespace().nth(9)?.parse().ok()
        })
        .unwrap_or(0)
}

fn backtrace_signal() -> libc::c_int {
    libc::SIGRTMIN() + 8
}

/// Writes the interrupted thread's backtrace to standard error.
extern "C" fn on_backtrace(_: libc::c_int) {
    const DEPTH: usize = 64;
    let mut frames = [std::ptr::null_mut(); DEPTH];
    // SAFETY: glibc's backtrace functions fill and read `frames`; neither
    // allocates once libgcc is loaded (`catch_backtrace_signal`). errno is
    // put back for the interrupted code.
    unsafe {
        let errno = *libc::__errno_location();
        let n = libc::backtrace(frames.as_mut_ptr(), DEPTH as libc::c_int);
        libc::backtrace_symbols_fd(frames.as_ptr(), n, 2);
        *libc::__errno_location() = errno;
    }
}

fn catch_backtrace_signal() -> std::io::Result<()> {
    // SAFETY: the first `backtrace` loads libgcc, which allocates: here,
    // not in the handler. Then a handler for a signal nothing else uses.
    unsafe {
        let mut frame = [std::ptr::null_mut(); 1];
        libc::backtrace(frame.as_mut_ptr(), 1);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_backtrace as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(backtrace_signal(), &sa, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Faults for tests, in debug builds. `CAELUM_FAULT` is a list of these,
/// where N counts the frames that end, on DRM the page flip events:
///
/// - `flip:N`: the end of frame N gets lost;
/// - `busy:N`: the same, and the driver refuses every commit until a
///   modeset, as NVIDIA's does when it loses a flip;
/// - `dead:N`: no frame ends any more;
/// - `stall:N:SECONDS`: the loop stands still that long.
#[cfg(debug_assertions)]
pub mod fault {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    static FRAMES: AtomicU32 = AtomicU32::new(0);
    static BUSY: AtomicBool = AtomicBool::new(false);

    /// A frame ends: whether that gets lost.
    pub fn frame_end() -> bool {
        let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        let Ok(list) = std::env::var("CAELUM_FAULT") else {
            return false;
        };
        let mut lost = false;
        for f in list.split(',') {
            let mut p = f.split(':');
            let (kind, at) = (p.next(), p.next().and_then(|v| v.parse::<u32>().ok()));
            let Some(at) = at else { continue };
            match kind {
                Some("flip") => lost |= n == at,
                Some("busy") if n == at => {
                    lost = true;
                    BUSY.store(true, Ordering::Relaxed);
                }
                Some("dead") => lost |= n >= at,
                Some("stall") if n == at => {
                    let secs = p.next().and_then(|v| v.parse().ok()).unwrap_or(60);
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                }
                _ => {}
            }
        }
        lost
    }

    /// Whether the driver refuses a commit, a `modeset` or not.
    pub fn refused(modeset: bool) -> bool {
        if modeset {
            BUSY.store(false, Ordering::Relaxed);
        }
        BUSY.load(Ordering::Relaxed)
    }
}
