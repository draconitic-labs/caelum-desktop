//! What the session's frames were like: how many reached the screen late,
//! how long they took, and which turns of the event loop held everything
//! up. `caelum-msg frames` prints it.
//!
//! Counting costs a few clock reads per frame and per turn, and nothing
//! while the desktop is idle.

use std::cell::Cell;
use std::fmt::Write;
use std::time::Duration;

/// A histogram's bucket, and how many there are; the last takes the rest.
const STEP: Duration = Duration::from_micros(100);
const BUCKETS: usize = 100;
/// The slowest turns and late frames remembered.
const KEPT: usize = 8;
/// A turn from this long on may cost a refresh at 240 Hz.
const LONG: Duration = Duration::from_millis(3);
/// An input this long before a frame changed nothing (Shift alone, say);
/// the frame shows something else.
const UNRELATED: Duration = Duration::from_millis(100);
/// A turn this long can be felt, and is logged.
const FELT: Duration = Duration::from_millis(50);

/// Durations, to a tenth of a millisecond.
#[derive(Clone)]
struct Times {
    counts: [u32; BUCKETS],
    n: u32,
    worst: Duration,
}

impl Default for Times {
    fn default() -> Times {
        Times {
            counts: [0; BUCKETS],
            n: 0,
            worst: Duration::ZERO,
        }
    }
}

impl Times {
    fn add(&mut self, t: Duration) {
        let i = (t.as_micros() / STEP.as_micros()) as usize;
        self.counts[i.min(BUCKETS - 1)] += 1;
        self.n += 1;
        self.worst = self.worst.max(t);
    }

    /// The time that `part` of them stay below.
    fn quantile(&self, part: f64) -> Duration {
        let want = (f64::from(self.n) * part).ceil() as u32;
        let mut seen = 0;
        for (i, c) in self.counts.iter().enumerate() {
            seen += c;
            // The last bucket has no upper end.
            if seen >= want && i + 1 < BUCKETS {
                return (STEP * (i as u32 + 1)).min(self.worst);
            }
        }
        self.worst
    }

    fn text(&self) -> String {
        format!(
            "half below {:.1} ms, 99 % below {:.1} ms, worst {:.1} ms",
            ms(self.quantile(0.5)),
            ms(self.quantile(0.99)),
            ms(self.worst)
        )
    }
}

fn ms(t: Duration) -> f64 {
    t.as_secs_f64() * 1e3
}

/// One frame, from its plan to the screen (`CLOCK_MONOTONIC`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    /// The first input since the frame before.
    pub input: Option<Duration>,
    /// When it should have started, and did.
    pub planned: Duration,
    pub started: Duration,
    /// When the compositor's thread was done with it, and the GPU.
    pub composed: Duration,
    pub drawn: Duration,
    /// The vblank it aimed at, and the one that showed it.
    pub target: Duration,
    pub shown: Duration,
}

/// One output's frames.
#[derive(Clone, Default)]
pub struct Frames {
    shown: u32,
    /// Frames that changed nothing on screen.
    empty: u32,
    /// Late by one refresh, two, three, or more.
    late: [u32; 4],
    /// From an input to the frame that shows what it did.
    input: Times,
    waited: Times,
    composed: Times,
    drawn: Times,
    /// The latest ones that were late, oldest first.
    latest: Vec<(Frame, u32)>,
}

impl Frames {
    pub fn empty(&mut self) {
        self.empty += 1;
    }

    /// A frame reached the screen; `period` is `None` when the display
    /// waits for frames (variable refresh, tearing), so none is late.
    pub fn shown(&mut self, f: Frame, period: Option<Duration>) {
        self.shown += 1;
        let input = f.input.map(|at| f.shown.saturating_sub(at));
        if let Some(took) = input.filter(|t| *t < UNRELATED) {
            self.input.add(took);
        }
        self.waited.add(f.started.saturating_sub(f.planned));
        self.composed.add(f.composed.saturating_sub(f.started));
        self.drawn.add(f.drawn.saturating_sub(f.started));
        let Some(period) = period.filter(|p| !p.is_zero()) else {
            return;
        };
        let late = (f.shown + period / 2).saturating_sub(f.target).as_nanos() / period.as_nanos();
        if late == 0 {
            return;
        }
        self.late[(late as usize).min(4) - 1] += 1;
        if self.latest.len() == KEPT {
            self.latest.remove(0);
        }
        self.latest.push((f, late as u32));
    }

    fn text(&self, out: &mut String, name: &str, now: Duration) {
        let late: u32 = self.late.iter().sum();
        let _ = writeln!(
            out,
            "{name}: {} frames shown, {} drew nothing new",
            self.shown, self.empty
        );
        let _ = writeln!(
            out,
            "  late: {late} ({:.3} %); by one refresh {}, two {}, three {}, more {}",
            100.0 * f64::from(late) / f64::from(self.shown.max(1)),
            self.late[0],
            self.late[1],
            self.late[2],
            self.late[3],
        );
        let _ = writeln!(out, "  from input to screen: {}", self.input.text());
        let _ = writeln!(out, "  started after its time: {}", self.waited.text());
        let _ = writeln!(out, "  composed: {}", self.composed.text());
        let _ = writeln!(out, "  drawn by the GPU: {}", self.drawn.text());
        for (f, late) in self.latest.iter().rev() {
            let since = |t: Duration| ms(t.saturating_sub(f.planned));
            let _ = writeln!(
                out,
                "  {:.0} s ago, late by {late}: started {:.1} ms after its time, composed at {:.1}, drawn at {:.1}, aimed at {:.1}, shown at {:.1}",
                now.saturating_sub(f.shown).as_secs_f64(),
                since(f.started),
                since(f.composed),
                since(f.drawn),
                since(f.target),
                since(f.shown),
            );
        }
    }
}

/// A turn of the event loop: when it ended, how long it took, how much of
/// that the thread ran (the rest it waited: for the disk, the GPU, a busy
/// machine), and its longest part.
#[derive(Clone, Copy)]
struct Turn {
    at: Duration,
    took: Duration,
    ran: Duration,
    what: &'static str,
    part: Duration,
}

/// What the loop is doing now: the turn's start, the part's start, and the
/// longest part so far.
#[derive(Clone, Copy)]
struct Now {
    turn: Duration,
    cpu: Duration,
    part: Duration,
    what: &'static str,
    longest: (Duration, &'static str),
}

thread_local! {
    static NOW: Cell<Option<Now>> = const { Cell::new(None) };
}

/// `CLOCK_MONOTONIC`, the clock of frames and vblanks.
fn clock() -> Duration {
    read(libc::CLOCK_MONOTONIC)
}

/// The time this thread has run.
fn cpu() -> Duration {
    read(libc::CLOCK_THREAD_CPUTIME_ID)
}

fn read(clock: libc::clockid_t) -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(clock, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// The loop turns to `what`, until the next call or the turn's end.
pub fn part(what: &'static str) {
    NOW.with(|n| {
        let Some(mut now) = n.get() else { return };
        now.end_part(clock());
        now.what = what;
        n.set(Some(now));
    });
}

/// The loop woke up.
pub fn turn_begins() {
    let at = clock();
    NOW.with(|n| {
        n.set(Some(Now {
            turn: at,
            cpu: cpu(),
            part: at,
            what: "other events",
            longest: (Duration::ZERO, "nothing"),
        }))
    });
}

impl Now {
    fn end_part(&mut self, at: Duration) {
        let took = at.saturating_sub(self.part);
        if took > self.longest.0 {
            self.longest = (took, self.what);
        }
        self.part = at;
    }
}

thread_local! {
    static TURNS: std::cell::RefCell<Turns> = const { std::cell::RefCell::new(Turns::new()) };
}

/// Every turn so far.
struct Turns {
    n: u64,
    /// From 3 ms, 8, 16 and 50 on.
    long: [u32; 4],
    /// The longest, longest first.
    worst: Vec<Turn>,
}

impl Turns {
    const fn new() -> Turns {
        Turns {
            n: 0,
            long: [0; 4],
            worst: Vec::new(),
        }
    }

    fn add(&mut self, t: Turn) {
        self.n += 1;
        if t.took < LONG {
            return;
        }
        for (n, from) in self.long.iter_mut().zip([3, 8, 16, 50]) {
            *n += u32::from(t.took >= Duration::from_millis(from));
        }
        let i = self.worst.partition_point(|w| w.took >= t.took);
        if i < KEPT {
            self.worst.insert(i, t);
            self.worst.truncate(KEPT);
        }
    }

    fn text(&self, out: &mut String, now: Duration) {
        let [l3, l8, l16, l50] = self.long;
        let _ = writeln!(
            out,
            "event loop: {} turns; of 3 ms or more {l3}, 8 ms {l8}, 16 ms {l16}, 50 ms {l50}",
            self.n
        );
        for t in &self.worst {
            let _ = writeln!(
                out,
                "  {:.0} s ago: {:.1} ms ({:.1} running), {:.1} of it {}",
                now.saturating_sub(t.at).as_secs_f64(),
                ms(t.took),
                ms(t.ran),
                ms(t.part),
                t.what
            );
        }
    }
}

/// The loop goes to sleep.
pub fn turn_ends() {
    let Some(mut now) = NOW.with(Cell::take) else {
        return;
    };
    let at = clock();
    now.end_part(at);
    let turn = Turn {
        at,
        took: at.saturating_sub(now.turn),
        ran: cpu().saturating_sub(now.cpu),
        what: now.longest.1,
        part: now.longest.0,
    };
    TURNS.with_borrow_mut(|t| t.add(turn));
    if turn.took >= FELT {
        tracing::info!(
            ms = turn.took.as_millis() as u64,
            running_ms = turn.ran.as_millis() as u64,
            longest = turn.what,
            part_ms = turn.part.as_millis() as u64,
            "a long turn of the event loop"
        );
    }
}

impl crate::state::State {
    /// `caelum-msg frames`.
    pub fn frames_text(&self) -> String {
        let now = clock();
        let mut out = String::new();
        for o in &self.outputs {
            o.stats.text(&mut out, &o.output.name(), now);
            let _ = writeln!(
                out,
                "  now allowed for a frame: {:.1} ms of {:.2}",
                ms(o.frame_clock.r_hat()),
                ms(o.frame_clock.period())
            );
        }
        TURNS.with_borrow(|t| t.text(&mut out, now));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn quantiles() {
        let mut t = Times::default();
        assert_eq!(t.quantile(0.5), Duration::ZERO);
        for _ in 0..99 {
            t.add(MS);
        }
        t.add(30 * MS);
        assert_eq!(t.quantile(0.5), Duration::from_micros(1100));
        assert_eq!(t.quantile(0.99), Duration::from_micros(1100));
        assert_eq!(t.quantile(1.0), 30 * MS);
        t.add(30 * MS);
        assert_eq!(t.quantile(0.99), 30 * MS);
    }

    #[test]
    fn late_frames() {
        let period = 4 * MS;
        let frame = |shown| Frame {
            target: 100 * MS,
            shown,
            ..Frame::default()
        };
        let mut f = Frames::default();
        // On time, and off by less than half a refresh.
        f.shown(frame(100 * MS), Some(period));
        f.shown(frame(101 * MS), Some(period));
        f.shown(frame(98 * MS), Some(period));
        assert_eq!(f.late, [0; 4]);
        f.shown(frame(104 * MS), Some(period));
        f.shown(frame(108 * MS), Some(period));
        f.shown(frame(200 * MS), Some(period));
        // Of two inputs, one too old to have anything to do with it.
        for at in [94, 0] {
            f.shown(
                Frame {
                    input: Some(at * MS),
                    ..frame(100 * MS)
                },
                Some(period),
            );
        }
        assert_eq!((f.input.n, f.input.worst), (1, 6 * MS));
        // Variable refresh waits for the frame.
        f.shown(frame(200 * MS), None);
        assert_eq!(f.late, [1, 1, 0, 1]);
        assert_eq!((f.shown, f.latest.len()), (9, 3));
    }

    #[test]
    fn the_longest_turns_are_kept() {
        let turn = |took| Turn {
            at: took,
            took,
            ran: took,
            what: "a frame",
            part: took,
        };
        let mut t = Turns::new();
        for i in 1..=20 {
            t.add(turn(i * MS));
        }
        assert_eq!((t.n, t.long), (20, [18, 13, 5, 0]));
        let kept: Vec<_> = t.worst.iter().map(|w| w.took.as_millis()).collect();
        assert_eq!(kept, [20, 19, 18, 17, 16, 15, 14, 13]);
    }
}
