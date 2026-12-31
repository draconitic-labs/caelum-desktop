//! When to look in the mailbox for the next frame.
//!
//! The mailbox cannot wake anyone, so Caelum looks, but only while the
//! wallpaper plays and is shown. After a hit the next look is one renderer
//! period later: with periodic publishing that is again a hit at the same
//! latency (`hit_keeps_phase`). After a miss it retries `RETRY_MS` later,
//! so a late frame is shown less than `RETRY_MS` after it appears
//! (`retry_latency_lt`). A whole period of misses means the renderer has
//! stopped (a static scene, a manual pause, a dead process): the interval
//! then doubles from one period up to `SLOWEST_MS`.

use std::time::Duration;

/// Retry interval after a miss (`r` in Desktop.lean §3).
pub const RETRY_MS: u32 = 2;
/// The slowest look while the renderer seems stopped.
pub const SLOWEST_MS: u32 = 1000;

/// What a look found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// A frame newer than the one shown.
    Hit,
    Miss,
}

#[derive(Clone, Debug)]
pub struct Schedule {
    period_ms: u32,
    /// Misses since the last hit.
    misses: u32,
}

impl Schedule {
    /// For a renderer that publishes every `period_ms`.
    pub fn new(period_ms: u32) -> Schedule {
        Schedule {
            period_ms: period_ms.max(1),
            misses: 0,
        }
    }

    /// Deskloop's renderer interval for an fps setting: `max(5, 1000/fps)`
    /// milliseconds (`renderer.cpp`, integer division as there).
    pub fn period_for_fps(fps: u32) -> u32 {
        (1000 / fps.max(1)).max(5)
    }

    pub fn period_ms(&self) -> u32 {
        self.period_ms
    }

    pub fn set_period(&mut self, period_ms: u32) {
        self.period_ms = period_ms.max(1);
    }

    /// Start over, as after resuming: the next look is a fresh search.
    pub fn reset(&mut self) {
        self.misses = 0;
    }

    /// True once a whole period has passed without a frame.
    pub fn slow(&self) -> bool {
        self.misses > self.period_ms / RETRY_MS
    }

    /// Records a look and returns how long to wait before the next one.
    pub fn after(&mut self, look: Look) -> Duration {
        let ms = match look {
            Look::Hit => {
                self.misses = 0;
                self.period_ms
            }
            Look::Miss => {
                self.misses = self.misses.saturating_add(1);
                let retries = self.period_ms / RETRY_MS;
                if self.misses <= retries {
                    RETRY_MS
                } else {
                    let doublings = (self.misses - retries).min(16);
                    self.period_ms
                        .saturating_mul(1 << doublings)
                        .min(SLOWEST_MS)
                }
            }
        };
        Duration::from_millis(u64::from(ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(d: Duration) -> u64 {
        d.as_millis() as u64
    }

    #[test]
    fn deskloop_periods() {
        assert_eq!(Schedule::period_for_fps(60), 16);
        assert_eq!(Schedule::period_for_fps(144), 6);
        assert_eq!(Schedule::period_for_fps(1000), 5);
        assert_eq!(Schedule::period_for_fps(0), 1000);
    }

    /// Simulates a renderer publishing every 16 ms from t = 5 and counts the
    /// looks the schedule makes over one second, and the worst latency.
    #[test]
    fn one_look_per_frame_with_latency_under_the_retry() {
        let mut s = Schedule::new(16);
        let (mut t, mut seen, mut looks, mut worst) = (0u64, 0u64, 0u32, 0u64);
        while t < 1000 {
            looks += 1;
            // Frames published at 5, 21, 37, ...: the newest at or before t.
            let newest = if t >= 5 { (t - 5) / 16 + 1 } else { 0 };
            let look = if newest > seen {
                worst = worst.max(t - (5 + (newest - 1) * 16));
                seen = newest;
                Look::Hit
            } else {
                Look::Miss
            };
            t += ms(s.after(look));
        }
        // 63 frames (at 5, 21, …, 997), 3 misses while finding the phase.
        assert_eq!(seen, 63);
        assert_eq!(looks, 63 + 3);
        assert!(worst < u64::from(RETRY_MS), "latency {worst} ms");
    }

    #[test]
    fn a_stopped_renderer_backs_off_to_one_look_a_second() {
        let mut s = Schedule::new(16);
        let delays: Vec<u64> = (0..16).map(|_| ms(s.after(Look::Miss))).collect();
        assert_eq!(&delays[..8], &[2; 8], "one period of retries");
        assert!(!s.slow() || delays[8] > 2);
        assert_eq!(&delays[8..], &[32, 64, 128, 256, 512, 1000, 1000, 1000]);
        assert!(s.slow());
        assert_eq!(ms(s.after(Look::Hit)), 16, "a hit restores the period");
        assert!(!s.slow());
    }
}
