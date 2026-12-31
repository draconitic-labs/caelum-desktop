//! The log: `tracing` to standard error, kept from growing without bound.
//!
//! A message repeated at frame rate says no more than its first lines, but
//! wrote 154 MB in one long session. So each place in the code that logs
//! gets [`BURST`] lines per window; the rest are counted, and the count is
//! written when the window is over. Windows of a place that goes on
//! repeating double, from [`WINDOW`] to [`LONGEST`]. `debug` and `trace`
//! lines, which only `RUST_LOG` turns on, are all written.
//!
//! What this lets through, and what Xwayland and the libraries write to the
//! same file, has a size limit: at [`MAX_SIZE`] the session's log file is
//! renamed to `comp.log.1`, over the one before, and a new one begun.
//!
//! The event loop does not write itself: a line took up to 0.2 s on a busy
//! disk, and everything on the screen waited. A thread does it; the other
//! threads, the watchdog's among them, write their own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

const BURST: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);
const LONGEST: Duration = Duration::from_secs(3600);
const MAX_SIZE: i64 = 8 << 20;

/// Standard error is the session's log file, ours to roll.
static ROLL: AtomicBool = AtomicBool::new(false);

/// A thread that writes lines, until `lines` is dropped.
struct Writer {
    lines: Sender<Vec<u8>>,
    thread: JoinHandle<()>,
}

thread_local! {
    /// What writes this thread's lines, if it does not itself.
    static WRITER: RefCell<Option<Writer>> = const { RefCell::new(None) };
}

/// While it lives, another thread writes the lines of the thread that made
/// it. Dropped, also by a panic, it waits until they are written.
pub struct Background;

impl Background {
    pub fn start() -> Background {
        let (lines, queue) = channel::<Vec<u8>>();
        let write = move || queue.iter().for_each(|line| drop(Log::direct(&line)));
        let thread = std::thread::Builder::new().name("log".into());
        if let Ok(thread) = thread.spawn(write) {
            WRITER.set(Some(Writer { lines, thread }));
        }
        Background
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        if let Some(w) = WRITER.take() {
            drop(w.lines);
            let _ = w.thread.join();
        }
    }
}

/// Starts logging. `session`: started by caelum-session, which made the
/// log file.
pub fn init(session: bool) {
    ROLL.store(session, Ordering::Relaxed);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Colour only on a terminal: the session's comp.log and the journal
    // get plain text.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(|| Log)
        .with_ansi(io::IsTerminal::is_terminal(&io::stderr()))
        .finish()
        .with(Repeats::default())
        .init();
}

/// One place's window.
struct Place {
    since: Instant,
    window: Duration,
    lines: u32,
    left_out: u64,
}

impl Place {
    fn new(now: Instant) -> Place {
        Place {
            since: now,
            window: WINDOW,
            lines: 0,
            left_out: 0,
        }
    }

    /// Whether a line at `now` is written, and how many were left out of a
    /// window that is over.
    fn line(&mut self, now: Instant) -> (bool, Option<(u64, Duration)>) {
        let mut over = None;
        if now.duration_since(self.since) >= self.window {
            self.window = if self.left_out > 0 {
                over = Some((self.left_out, now.duration_since(self.since)));
                (self.window * 2).min(LONGEST)
            } else {
                WINDOW
            };
            (self.since, self.lines, self.left_out) = (now, 0, 0);
        }
        self.lines += 1;
        let write = self.lines <= BURST;
        if !write {
            self.left_out += 1;
        }
        (write, over)
    }
}

/// Leaves out repeated messages. Places are told apart by the address of
/// their metadata, which is static.
#[derive(Default)]
struct Repeats(Mutex<HashMap<usize, Place>>);

impl<S: Subscriber> Layer<S> for Repeats {
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        let meta: &'static Metadata<'static> = event.metadata();
        if *meta.level() > Level::INFO {
            return true;
        }
        let now = Instant::now();
        let (write, over) = {
            let Ok(mut places) = self.0.lock() else {
                return true;
            };
            places
                .entry(std::ptr::from_ref(meta) as usize)
                .or_insert_with(|| Place::new(now))
                .line(now)
        };
        let place = || format!("{}:{}", meta.target(), meta.line().unwrap_or(0));
        if let Some((n, d)) = over {
            let _ = writeln!(
                Log,
                "({n} more lines from {} in the last {} s were left out)",
                place(),
                d.as_secs()
            );
        }
        if !write
            && self.0.lock().is_ok_and(|p| {
                p.get(&(std::ptr::from_ref(meta) as usize))
                    .is_some_and(|p| p.left_out == 1)
            })
        {
            let _ = writeln!(Log, "(more lines from {} are left out)", place());
        }
        write
    }
}

/// Standard error, one write(2) for each line.
struct Log;

impl Log {
    fn direct(line: &[u8]) -> io::Result<usize> {
        if ROLL.load(Ordering::Relaxed) {
            roll(2);
        }
        io::stderr().write(line)
    }
}

impl Write for Log {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let sent = WRITER.try_with(|w| {
            let w = w.borrow();
            w.as_ref()
                .is_some_and(|w| w.lines.send(line.to_vec()).is_ok())
        });
        match sent {
            Ok(true) => Ok(line.len()),
            _ => Log::direct(line),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Begins a new file under descriptor `fd` when its file is full.
fn roll(fd: i32) {
    // SAFETY: fstat fills a zeroed stat struct.
    let st = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return;
        }
        st
    };
    if st.st_size < MAX_SIZE || st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    let new = std::fs::read_link(format!("/proc/self/fd/{fd}")).and_then(|path| {
        let mut full = path.clone().into_os_string();
        full.push(".1");
        std::fs::rename(&path, full)?;
        std::fs::File::create(&path)
    });
    match new {
        // SAFETY: both descriptors are open; `fd` then names the new file.
        Ok(f) => unsafe {
            libc::dup3(f.as_raw_fd(), fd, 0);
        },
        // The file was moved or the disk is full: do not try at each line.
        Err(_) => ROLL.store(false, Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_line_is_written_a_few_times_and_counted() {
        let t0 = Instant::now();
        let mut p = Place::new(t0);
        // 240 a second for 10 hours: 154 MB of warnings in a real session.
        let (mut written, mut left_out, mut notes) = (0u64, 0u64, 0);
        let n = 240 * 3600 * 10u64;
        for i in 0..n {
            let (w, over) = p.line(t0 + Duration::from_micros(i * 1_000_000 / 240));
            written += u64::from(w);
            if let Some((k, _)) = over {
                left_out += k;
                notes += 1;
            }
        }
        assert!(written < 600, "{written} lines");
        assert!(notes < 20, "{notes}");
        // None is lost from the count but those of the open window.
        assert_eq!(written + left_out + p.left_out, n);
    }

    #[test]
    fn a_quiet_place_starts_over() {
        let t0 = Instant::now();
        let mut p = Place::new(t0);
        for _ in 0..100 {
            p.line(t0);
        }
        assert_eq!(p.left_out, 70);
        let t1 = t0 + WINDOW;
        assert_eq!(p.line(t1), (true, Some((70, WINDOW))));
        assert_eq!(p.window, 2 * WINDOW);
        // A window without repeats: short again, and all is written.
        let t2 = t1 + 2 * WINDOW;
        assert_eq!(p.line(t2), (true, None));
        assert_eq!(p.window, WINDOW);
    }

    #[test]
    fn lines_go_through_the_thread_while_it_runs() {
        let sent = || WRITER.with_borrow(Option::is_some);
        let guard = Background::start();
        assert!(sent());
        assert_eq!(Log.write(b"a line\n").unwrap(), 7);
        drop(guard);
        assert!(!sent());
        assert_eq!(Log.write(b"").unwrap(), 0);
    }

    #[test]
    fn a_full_file_is_rolled_once() {
        let dir = std::env::temp_dir().join(format!("caelum-roll-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("comp.log");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"small").unwrap();
        roll(f.as_raw_fd());
        assert!(!dir.join("comp.log.1").exists());
        f.set_len(MAX_SIZE as u64).unwrap();
        roll(f.as_raw_fd());
        f.write_all(b"next").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"next");
        let full = std::fs::metadata(dir.join("comp.log.1")).unwrap().len();
        assert_eq!(full, MAX_SIZE as u64);
        for name in ["comp.log", "comp.log.1"] {
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }
}
