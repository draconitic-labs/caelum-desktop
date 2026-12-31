//! When to send a frame: as soon as something changed, but never closer to
//! the previous frame than the consumer's frame period.
//!
//! A change at `t` is sent at `max(t, last + period)` (`Screencast.lean`,
//! `sendAt`): frames keep their spacing (`sendAt_spacing`), a change after a
//! quiet spell goes out at once (`sendAt_fresh`), and a change that arrives
//! too early is deferred rather than dropped, because dropping it can lose
//! the last change before the screen goes still
//! (`dropping_loses_the_last_change`). Nothing is sent while nothing
//! changes, so a static desktop costs no frames at all.

use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Pacer {
    period: Duration,
    /// When the last frame went out (at first, when the pacer was made).
    last: Instant,
    /// No frame has gone out yet: the first one is due at once.
    first: bool,
    /// A change not yet sent.
    pending: bool,
    /// No buffer was free: do not try again before this.
    not_before: Option<Instant>,
}

impl Pacer {
    /// `max_fps` 0 means no limit.
    pub fn new(max_fps: u32) -> Pacer {
        let mut p = Pacer {
            period: Duration::ZERO,
            last: Instant::now(),
            first: true,
            pending: true,
            not_before: None,
        };
        p.set_max_fps(max_fps);
        p
    }

    pub fn set_max_fps(&mut self, max_fps: u32) {
        self.period = if max_fps == 0 {
            Duration::ZERO
        } else {
            Duration::from_nanos(1_000_000_000 / u64::from(max_fps))
        };
    }

    /// Something changed.
    pub fn changed(&mut self) {
        self.pending = true;
    }

    /// The earliest time the next frame may go out: `None` when there is
    /// nothing to send.
    pub fn deadline(&self) -> Option<Instant> {
        if !self.pending {
            return None;
        }
        let d = if self.first {
            self.last
        } else {
            self.last + self.period
        };
        Some(self.not_before.map_or(d, |n| n.max(d)))
    }

    /// A frame should be produced now.
    pub fn due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|d| now >= d)
    }

    /// No buffer was free for a due frame: try again at `at`, so the change
    /// is still sent even if nothing else changes.
    pub fn retry_at(&mut self, at: Instant) {
        self.not_before = Some(at);
    }

    /// A frame went out at `now`.
    pub fn sent(&mut self, now: Instant) {
        self.not_before = None;
        self.last = now;
        self.first = false;
        self.pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_changes_wait_late_ones_go_at_once() {
        let mut p = Pacer::new(50); // 20 ms
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert!(p.due(t0), "the first frame goes at once");
        p.sent(t0);
        assert!(!p.due(t0 + ms(30)), "nothing changed, nothing to send");
        assert_eq!(p.deadline(), None);
        p.changed();
        assert!(!p.due(t0 + ms(5)));
        assert_eq!(
            p.deadline(),
            Some(t0 + ms(20)),
            "deferred to last + period, not dropped"
        );
        assert!(p.due(t0 + ms(20)));
        p.sent(t0 + ms(20));
        p.changed();
        assert!(p.due(t0 + ms(100)), "after a quiet spell, at once");
        p.retry_at(t0 + ms(104));
        assert!(!p.due(t0 + ms(100)), "no buffer: wait");
        assert_eq!(p.deadline(), Some(t0 + ms(104)), "but keep the change");
    }

    #[test]
    fn unlimited() {
        let mut p = Pacer::new(0);
        let t0 = Instant::now();
        p.sent(t0);
        p.changed();
        assert!(p.due(t0));
    }
}
