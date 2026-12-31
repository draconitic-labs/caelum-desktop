//! When the next tick is due, and which periods are due when it fires.
//!
//! Times are whole milliseconds of the wall clock since the Unix epoch, so
//! every widget's ticks share one phase: a 60 s period lands on minute
//! boundaries, and a 1 s period on every one of them. The arithmetic is
//! proved in `proofs/Shell.lean`.

use std::time::{SystemTime, UNIX_EPOCH};

/// The first tick of period `p` strictly after `t`
/// (`next_due_is_tick`, `next_due_after`, `next_due_least`).
pub fn next_due(p: u64, t: u64) -> u64 {
    (t / p + 1) * p
}

/// Whether a tick of period `p` fell in `(last, now]` (`tick_in_span_iff`).
/// Robust to a late wakeup, unlike testing `now % p == 0`
/// (`exact_instant_test_misses`).
pub fn due_in(p: u64, last: u64, now: u64) -> bool {
    last / p < now / p
}

/// The wall clock in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_due_is_the_first_tick_after() {
        for p in [1u64, 7, 100, 1000, 60_000] {
            for t in (0..3 * p + 5).step_by((p as usize / 7).max(1)) {
                let n = next_due(p, t);
                assert!(n > t && n.is_multiple_of(p));
                assert!((t + 1..n).all(|m| !m.is_multiple_of(p)), "p {p} t {t}");
            }
        }
    }

    #[test]
    fn due_in_matches_a_scan_of_the_span() {
        for p in [3u64, 10, 250] {
            for last in 0u64..40 {
                for now in last..last + 600 {
                    let scan = (last + 1..=now).any(|m| m.is_multiple_of(p));
                    assert_eq!(due_in(p, last, now), scan, "p {p} ({last}, {now}]");
                }
            }
        }
    }
}
