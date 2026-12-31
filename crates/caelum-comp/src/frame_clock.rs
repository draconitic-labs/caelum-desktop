//! When to compose a frame.
//!
//! A frame started at `s` reads input and client buffers up to `s` and must
//! be on the screen at the vblank `v`; with `r̂` an upper bound on the time
//! from start to a successful commit, the latest start that still makes
//! `v` is `v − r̂` (`latest_start_is_feasible`), and every earlier start
//! reads a subset of what it reads (`latest_start_reads_more`). So the
//! clock starts at `v − r̂`. `v` is the earliest vblank a typical frame
//! (their median) can still make; if `v − r̂` has passed already, the frame
//! starts at once. Waiting for a vblank that `r̂` surely makes would skip
//! one that most frames make: with `r̂` near a whole period, as on a busy
//! machine, that was every second one.
//!
//! `r̂` is the largest of the last [`WINDOW`] measured frames, each from its
//! start until the GPU was done with it (the kernel holds a flip back until
//! then), plus a margin. The margin covers what cannot be measured (the
//! kernel's commit deadline): it doubles when a frame lands after its
//! target vblank and decays back while frames land on time.
//!
//! With variable refresh the display waits for the frame, so there is no
//! grid to aim at: the frame starts at once. So does the first one after a
//! rest, when the last vblank is too long ago to predict the next
//! ([`GRID_MAX_AGE`]).
//!
//! Under tearing a frame is
//! shown when it is flipped, so waiting for `v − r̂` only adds latency: a
//! frame for the fullscreen surface's commit starts at once
//! ([`FrameClock::plan_now`], T2), and any other frame one period after
//! the last frame start ([`FrameClock::plan`], T3). An async flip is not a
//! vblank, so it teaches the clock nothing about the grid.
//!
//! A content update with a commit-timing target `T` is released ahead of the frame that
//! shows it: [`FrameClock::release_at`] says when, [`FrameClock::latch`]
//! which targets a release at a given moment may carry. Content applied at
//! `w` reaches the screen at a vblank after `w`, so on the grid a release
//! may carry every target up to the first vblank after `w` (CT3), and
//! releasing at `v* − (r̂ + L)` (`v*` the first vblank at or after `T`)
//! still leaves the frame for `v*` its whole `r̂` (CT4). Without a usable
//! grid (VRR, tearing, unknown or stale phase) the release waits for `T`
//! itself (CT6).
//!
//! Times are `Duration`s on `CLOCK_MONOTONIC`, the clock of DRM page-flip
//! timestamps and of Smithay's `Clock<Monotonic>`.

use std::time::Duration;

/// Frames remembered for `r̂`.
pub const WINDOW: usize = 64;
/// The margin's floor: room for the kernel to latch the commit.
pub const BASE_MARGIN: Duration = Duration::from_micros(500);
/// `r̂` before any frame was measured.
pub const INITIAL_ESTIMATE: Duration = Duration::from_millis(2);
/// `L`: room left before a frame's start to apply a released timed update
/// (timer wake-up, the client's transaction, queueing the frame).
pub const RELEASE_LEAD: Duration = Duration::from_millis(1);
/// `ε`: how far a predicted vblank may be from the real one.
pub const GRID_SLACK: Duration = Duration::from_micros(500);
/// A vblank grid older than this is not trusted: a
/// mode's nominal refresh drifts against the real one by microseconds a
/// second.
pub const GRID_MAX_AGE: Duration = Duration::from_secs(1);
/// Timed updates further ahead than this are looked at again this long
/// before their target.
pub const FAR_TARGET: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct FrameClock {
    period: Duration,
    last_vblank: Option<Duration>,
    samples: [Duration; WINDOW],
    filled: usize,
    next: usize,
    margin: Duration,
    vrr: bool,
    /// Async page flips allowed (tearing).
    tearing: bool,
    /// When the last frame started (paces frames under tearing).
    last_start: Option<Duration>,
    /// The vblank the frame in flight aims at.
    target: Option<Duration>,
}

impl FrameClock {
    pub fn new(refresh_mhz: i32) -> FrameClock {
        FrameClock {
            period: period_of(refresh_mhz),
            last_vblank: None,
            samples: [Duration::ZERO; WINDOW],
            filled: 0,
            next: 0,
            margin: BASE_MARGIN,
            vrr: false,
            tearing: false,
            last_start: None,
            target: None,
        }
    }

    /// A new mode: the vblank grid is unknown until the next vblank.
    pub fn set_refresh(&mut self, refresh_mhz: i32) {
        self.period = period_of(refresh_mhz);
        self.last_vblank = None;
        self.target = None;
    }

    pub fn period(&self) -> Duration {
        self.period
    }

    pub fn set_vrr(&mut self, vrr: bool) {
        self.vrr = vrr;
    }

    pub fn vrr(&self) -> bool {
        self.vrr
    }

    /// Tearing on or off. Async flips taught the clock no grid, so after
    /// tearing it learns the grid again from the next vblank.
    pub fn set_tearing(&mut self, on: bool) {
        if self.tearing && !on {
            self.last_vblank = None;
            self.target = None;
        }
        self.tearing = on;
    }

    pub fn tearing(&self) -> bool {
        self.tearing
    }

    /// A frame started at `at`.
    pub fn started(&mut self, at: Duration) {
        self.last_start = Some(at);
    }

    /// When the last frame started.
    pub fn last_start(&self) -> Option<Duration> {
        self.last_start
    }

    /// The bound on composition time, never more than one period.
    pub fn r_hat(&self) -> Duration {
        let measured = self.samples[..self.filled]
            .iter()
            .max()
            .copied()
            .unwrap_or(INITIAL_ESTIMATE);
        (measured + self.margin).min(self.period)
    }

    /// The time that half of the measured frames took at most, with the
    /// least margin.
    fn typical(&self) -> Duration {
        let mut samples = self.samples;
        let samples = &mut samples[..self.filled];
        if samples.is_empty() {
            return self.r_hat();
        }
        let mid = (samples.len() - 1) / 2;
        let (_, median, _) = samples.select_nth_unstable(mid);
        (*median + BASE_MARGIN).min(self.r_hat())
    }

    /// When to start the next frame if it is wanted at `now`, and the
    /// vblank it aims at.
    pub fn plan(&self, now: Duration) -> Plan {
        if self.tearing {
            // T3: one period after the last start, so causes other than the
            // fullscreen surface ride along with its frames.
            let start = self.last_start.map_or(now, |s| (s + self.period).max(now));
            return self.plan_now(start);
        }
        let fresh = |last: &Duration| now.saturating_sub(*last) <= GRID_MAX_AGE;
        let Some(last) = self.last_vblank.filter(|l| !self.vrr && fresh(l)) else {
            return Plan {
                start: now,
                target: now + self.period,
            };
        };
        let period = self.period.as_nanos().max(1);
        // Smallest k ≥ 1 with last + k·period − typical ≥ now.
        let need = (now + self.typical()).saturating_sub(last).as_nanos();
        let k = need.div_ceil(period).max(1);
        let target = last + Duration::from_nanos((k * period) as u64);
        Plan {
            start: (target - self.r_hat()).max(now),
            target,
        }
    }

    /// Under tearing, the frame for a commit of the fullscreen surface:
    /// it starts at once (T2). There is no vblank to aim at; the target is
    /// when it should be on screen.
    pub fn plan_now(&self, now: Duration) -> Plan {
        Plan {
            start: now,
            target: now + self.r_hat(),
        }
    }

    /// A frame was composed and committed, taking `took`, aiming at `target`.
    pub fn committed(&mut self, took: Duration, target: Duration) {
        self.samples[self.next] = took;
        self.next = (self.next + 1) % WINDOW;
        self.filled = (self.filled + 1).min(WINDOW);
        self.target = Some(target);
    }

    /// The GPU was done with the frame just committed `took` after its start.
    pub fn drawn(&mut self, took: Duration) {
        let last = &mut self.samples[(self.next + WINDOW - 1) % WINDOW];
        *last = took.max(*last);
    }

    /// A vblank (page flip) happened at `at`. Returns whether the frame in
    /// flight missed its target.
    pub fn presented(&mut self, at: Duration) -> bool {
        self.last_vblank = Some(at);
        let missed = self
            .target
            .take()
            .is_some_and(|t| !self.vrr && !self.tearing && at > t + self.period / 2);
        if missed {
            self.margin = (self.margin * 2 + BASE_MARGIN).min(self.period / 2);
        } else {
            self.margin = (self.margin - self.margin / 16).max(BASE_MARGIN);
        }
        missed
    }

    /// An async page flip completed: not a vblank, so neither the grid nor
    /// the margin learns from it.
    pub fn presented_async(&mut self) {
        self.target = None;
    }

    /// The last vblank, if timed updates may be placed on its grid at
    /// `now`: known, not under VRR or tearing, and fresh.
    fn grid(&self, now: Duration) -> Option<Duration> {
        self.last_vblank
            .filter(|&last| !self.vrr && !self.tearing && now.saturating_sub(last) <= GRID_MAX_AGE)
    }

    /// When to release a timed update with target `t` (CT4): early enough
    /// that the frame for `v*`, the first vblank at or after `t`, still
    /// starts on time once it is applied, and after the vblank before
    /// `v*`, so it cannot be shown earlier. Without a grid, at `t` (CT6).
    pub fn release_at(&self, t: Duration, now: Duration) -> Duration {
        if t <= now {
            return now;
        }
        if t - now > FAR_TARGET {
            return t - FAR_TARGET;
        }
        let Some(last) = self.grid(now) else {
            return t;
        };
        let v = on_grid(last, self.period, t, true);
        let before_frame = v.saturating_sub(self.r_hat() + RELEASE_LEAD);
        let after_previous = (v + GRID_SLACK).saturating_sub(self.period);
        before_frame.max(after_previous).max(now)
    }

    /// The latest target an update released at `now` may carry (CT3): the
    /// first vblank after `now`, or `now` itself without a grid.
    pub fn latch(&self, now: Duration) -> Duration {
        match self.grid(now) {
            Some(last) => on_grid(last, self.period, now, false),
            None => now,
        }
    }
}

/// The first point of the grid `last + k·period` (any integer `k`: in the
/// headless backend the last vblank can lie ahead) at or after `t`
/// (`inclusive`) or strictly after it. Spans here are seconds at most.
fn on_grid(last: Duration, period: Duration, t: Duration, inclusive: bool) -> Duration {
    let p = period.as_nanos().max(1) as i128;
    let d = t.as_nanos() as i128 - last.as_nanos() as i128;
    let k = if inclusive {
        d.div_euclid(p) + i128::from(d.rem_euclid(p) != 0)
    } else {
        d.div_euclid(p) + 1
    };
    let ns = last.as_nanos() as i128 + k * p;
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

/// A frame's start time and the vblank it aims at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub start: Duration,
    pub target: Duration,
}

fn period_of(refresh_mhz: i32) -> Duration {
    let mhz = refresh_mhz.max(1000) as u64;
    Duration::from_nanos(1_000_000_000_000 / mhz)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const US: Duration = Duration::from_micros(1);

    fn clock_240() -> FrameClock {
        let mut c = FrameClock::new(239_760);
        c.presented(100 * MS);
        c
    }

    #[test]
    fn period_from_refresh() {
        assert_eq!(
            FrameClock::new(239_760).period(),
            Duration::from_nanos(4_170_837)
        );
        assert_eq!(
            FrameClock::new(60_000).period(),
            Duration::from_nanos(16_666_666)
        );
    }

    #[test]
    fn starts_r_hat_before_the_next_vblank() {
        let c = clock_240();
        let p = c.plan(100 * MS + 100 * US);
        assert_eq!(p.target, 100 * MS + c.period());
        assert_eq!(p.start, p.target - c.r_hat());
        assert!(p.start >= 100 * MS + 100 * US);
    }

    #[test]
    fn too_late_for_this_vblank_aims_at_the_next() {
        let c = clock_240();
        // r̂ before measurements is 2.5 ms; 2 ms after the vblank only
        // 2.17 ms remain, so the frame aims one period later.
        let now = 100 * MS + 2 * MS;
        let p = c.plan(now);
        assert_eq!(p.target, 100 * MS + c.period() * 2);
        assert!(p.start >= now);
        // And it is the latest start for that vblank.
        assert_eq!(p.start + c.r_hat(), p.target);
    }

    #[test]
    fn start_is_never_in_the_past() {
        let c = clock_240();
        for step in 0..200u64 {
            let now = 100 * MS + Duration::from_micros(step * 37);
            let p = c.plan(now);
            assert!(p.start >= now, "step {step}");
            assert_eq!(p.start + c.r_hat(), p.target);
            // Earliest such vblank: one period earlier would start in the past.
            assert!(p.target - c.period() < now + c.r_hat() || p.target - c.period() <= 100 * MS);
        }
    }

    #[test]
    fn one_slow_frame_does_not_skip_vblanks() {
        let mut c = clock_240();
        for _ in 0..WINDOW {
            c.committed(MS, Duration::ZERO);
        }
        c.committed(20 * MS, Duration::ZERO);
        assert_eq!(c.r_hat(), c.period());
        // Wanted just after a vblank: at once, for the next.
        let now = 100 * MS + 50 * US;
        let next = 100 * MS + c.period();
        assert_eq!(
            c.plan(now),
            Plan {
                start: now,
                target: next
            }
        );
        // Too late for a typical frame: the one after.
        let p = c.plan(next - MS);
        assert_eq!(p.target, next + c.period());
        assert_eq!(p.start, next);
    }

    #[test]
    fn r_hat_follows_the_slowest_recent_frame() {
        let mut c = clock_240();
        c.committed(MS, Duration::ZERO);
        c.committed(3 * MS / 2, Duration::ZERO);
        c.committed(MS, Duration::ZERO);
        assert_eq!(c.r_hat(), 3 * MS / 2 + BASE_MARGIN);
        for _ in 0..WINDOW {
            c.committed(MS / 2, Duration::ZERO);
        }
        assert_eq!(c.r_hat(), MS / 2 + BASE_MARGIN);
    }

    #[test]
    fn r_hat_is_at_most_one_period() {
        let mut c = clock_240();
        c.committed(20 * MS, Duration::ZERO);
        assert_eq!(c.r_hat(), c.period());
    }

    #[test]
    fn a_miss_widens_the_margin_and_hits_shrink_it() {
        let mut c = clock_240();
        c.committed(MS, 100 * MS + c.period());
        assert!(
            c.presented(100 * MS + c.period() * 2),
            "landed a period late"
        );
        assert_eq!(c.r_hat(), MS + BASE_MARGIN * 3);
        for i in 0..200u32 {
            let t = 100 * MS + c.period() * (3 + i);
            c.committed(MS, t);
            assert!(!c.presented(t));
        }
        assert_eq!(c.r_hat(), MS + BASE_MARGIN);
    }

    #[test]
    fn vrr_starts_at_once() {
        let mut c = clock_240();
        c.set_vrr(true);
        let now = 100 * MS + MS;
        assert_eq!(c.plan(now).start, now);
    }

    #[test]
    fn after_a_rest_a_frame_starts_at_once() {
        let mut c = clock_240();
        let now = 100 * MS + GRID_MAX_AGE + MS;
        assert_eq!(c.plan(now).start, now);
        c.presented(now + 2 * MS);
        assert!(c.plan(now + 2 * MS).start > now + 2 * MS);
    }

    #[test]
    fn the_gpus_time_counts() {
        let mut c = clock_240();
        c.committed(MS, Duration::ZERO);
        c.drawn(3 * MS);
        assert_eq!(c.r_hat(), 3 * MS + BASE_MARGIN);
        // The GPU was done before the CPU.
        c.committed(MS / 2, Duration::ZERO);
        c.drawn(Duration::ZERO);
        for _ in 0..WINDOW - 1 {
            c.committed(MS / 4, Duration::ZERO);
        }
        assert_eq!(c.r_hat(), MS / 2 + BASE_MARGIN);
    }

    #[test]
    fn unknown_grid_starts_at_once() {
        let mut c = clock_240();
        c.set_refresh(60_000);
        assert_eq!(c.plan(5 * MS).start, 5 * MS);
    }

    #[test]
    fn tearing_driver_frames_start_at_once() {
        let mut c = clock_240();
        c.set_tearing(true);
        let now = 100 * MS + MS;
        let p = c.plan_now(now);
        assert_eq!(p.start, now);
        assert_eq!(p.target, now + c.r_hat());
    }

    #[test]
    fn tearing_paces_other_frames_a_period_after_the_last_start() {
        let mut c = clock_240();
        c.set_tearing(true);
        // No frame started yet: at once.
        assert_eq!(c.plan(101 * MS).start, 101 * MS);
        c.started(101 * MS);
        // T3: a pointer motion right after waits for the period to pass ...
        assert_eq!(c.plan(101 * MS + 10 * US).start, 101 * MS + c.period());
        // ... and once it has passed starts at once.
        let later = 101 * MS + c.period() + 10 * US;
        assert_eq!(c.plan(later).start, later);
    }

    #[test]
    fn async_flips_teach_the_clock_nothing() {
        let mut c = clock_240();
        c.set_tearing(true);
        let r_hat = c.r_hat();
        c.committed(MS, 101 * MS + r_hat);
        c.presented_async();
        assert_eq!(c.last_vblank, Some(100 * MS));
        assert_eq!(c.margin, BASE_MARGIN);
        // A vsync fallback flip far from any target is no miss under tearing.
        c.committed(MS, 101 * MS);
        assert!(!c.presented(200 * MS));
        assert_eq!(c.margin, BASE_MARGIN);
    }

    #[test]
    fn leaving_tearing_relearns_the_grid() {
        let mut c = clock_240();
        c.set_tearing(true);
        c.set_tearing(false);
        assert_eq!(c.plan(103 * MS).start, 103 * MS);
        c.presented(104 * MS);
        assert_eq!(c.plan(104 * MS + US).target, 104 * MS + c.period());
    }

    /// The first vblank at or after `t` on `c`'s grid from 100 ms.
    fn vstar(c: &FrameClock, t: Duration) -> Duration {
        let p = c.period().as_nanos();
        let k = (t - 100 * MS).as_nanos().div_ceil(p);
        100 * MS + Duration::from_nanos((k * p) as u64)
    }

    #[test]
    fn a_grid_exact_target_is_shown_at_that_vblank() {
        let c = clock_240();
        let now = 100 * MS + 10 * US;
        let t = 100 * MS + c.period() * 2;
        let w = c.release_at(t, now);
        // Released with r̂ + L to spare, after the vblank before t ...
        assert_eq!(w, t - c.r_hat() - RELEASE_LEAD);
        assert!(w > t - c.period());
        // ... so its latch is t itself (KWin aims one period later, CT2).
        assert_eq!(c.latch(w), t);
        // And the frame queued right after the release aims at t.
        assert_eq!(c.plan(w + RELEASE_LEAD / 2).target, t);
    }

    #[test]
    fn a_mid_period_target_rounds_up_to_the_next_vblank() {
        let c = clock_240();
        let now = 100 * MS + 10 * US;
        // Mesa's target: half a millisecond before a vblank.
        let v = 100 * MS + c.period() * 3;
        let t = v - 500 * US;
        let w = c.release_at(t, now);
        assert_eq!(c.latch(w), v);
        assert_eq!(c.plan(w).target, v);
    }

    #[test]
    fn a_release_never_shows_an_update_before_its_target() {
        // CT3/CT4 over a sweep: latch(release) ≥ t, and the latch is the
        // first vblank at or after t whenever that vblank is still ahead.
        let mut c = clock_240();
        for r in [0u64, 900, 2_500, 4_000] {
            c.committed(Duration::from_micros(r), Duration::ZERO);
            let now = 100 * MS + 700 * US;
            for step in 0..400u64 {
                let t = now + Duration::from_micros(step * 29);
                let w = c.release_at(t, now);
                assert!(w >= now);
                let latch = c.latch(w);
                assert!(latch >= t, "r {r} step {step}");
                if vstar(&c, t) > now {
                    assert_eq!(latch, vstar(&c, t), "r {r} step {step}");
                }
            }
        }
    }

    #[test]
    fn past_targets_go_at_once_and_far_ones_are_looked_at_later() {
        let c = clock_240();
        let now = 200 * MS;
        assert_eq!(c.release_at(150 * MS, now), now);
        assert_eq!(c.release_at(now, now), now);
        let far = now + Duration::from_secs(300);
        assert_eq!(c.release_at(far, now), far - FAR_TARGET);
    }

    #[test]
    fn without_a_usable_grid_release_waits_for_the_target() {
        let t = 100 * MS + 3 * MS;
        let now = 100 * MS + US;
        let mut vrr = clock_240();
        vrr.set_vrr(true);
        assert_eq!(vrr.release_at(t, now), t);
        assert_eq!(vrr.latch(t), t);
        let mut tearing = clock_240();
        tearing.set_tearing(true);
        assert_eq!(tearing.release_at(t, now), t);
        assert_eq!(tearing.latch(t + US), t + US);
        let unknown = FrameClock::new(239_760);
        assert_eq!(unknown.release_at(t, now), t);
        // A grid last seen more than GRID_MAX_AGE ago has drifted.
        let stale = clock_240();
        let later = 100 * MS + GRID_MAX_AGE + MS;
        assert_eq!(stale.release_at(later + 2 * MS, later), later + 2 * MS);
        assert_eq!(stale.latch(later), later);
    }

    #[test]
    fn a_slow_compositor_releases_after_the_previous_vblank() {
        // r̂ near a whole period: the release cannot leave r̂ + L, so it
        // waits for the vblank before v* (plus ε) and may show the update
        // a period late, but never early.
        let mut c = clock_240();
        c.committed(4 * MS, Duration::ZERO);
        let t = 100 * MS + c.period() * 2;
        let w = c.release_at(t, 100 * MS + US);
        assert_eq!(w, t + GRID_SLACK - c.period());
        assert_eq!(c.latch(w), t);
    }

    #[test]
    fn a_vblank_ahead_of_now_still_places_targets() {
        // Headless reports its virtual vblank, which can lie ahead of now.
        let c = clock_240();
        let now = 100 * MS - 2 * MS;
        assert_eq!(c.latch(now), 100 * MS);
        assert_eq!(c.latch(100 * MS - c.period()), 100 * MS);
        let t = 100 * MS - c.period() + US;
        assert_eq!(c.latch(c.release_at(t, now)), 100 * MS);
    }
}
