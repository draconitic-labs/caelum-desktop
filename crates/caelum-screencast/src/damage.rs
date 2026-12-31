//! Which pixels a buffer must be given again: the damage journal.
//!
//! Every buffer of a stream remembers the journal position its contents were
//! last written at. What it must be repaired with is the union of the damage
//! recorded since then (`Screencast.lean`, `unchanged_outside_union` and
//! `changed_pixels_in_union`): copying less leaves stale pixels, copying
//! more is wasted bandwidth. A buffer never written, or older than the
//! journal remembers, is repaired whole.

use std::collections::VecDeque;

/// A rectangle in buffer pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn area(&self) -> i64 {
        if self.is_empty() {
            0
        } else {
            i64::from(self.w) * i64::from(self.h)
        }
    }

    /// The part of `self` inside `bounds` (empty when they do not meet).
    pub fn clip(&self, bounds: Rect) -> Rect {
        let x0 = self.x.max(bounds.x);
        let y0 = self.y.max(bounds.y);
        let x1 = (self.x + self.w).min(bounds.x + bounds.w);
        let y1 = (self.y + self.h).min(bounds.y + bounds.h);
        Rect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    /// The smallest rectangle holding both.
    pub fn hull(&self, o: Rect) -> Rect {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return *self;
        }
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn contains(&self, o: Rect) -> bool {
        o.x >= self.x
            && o.y >= self.y
            && o.x + o.w <= self.x + self.w
            && o.y + o.h <= self.y + self.h
    }
}

/// Past this many rectangles a region is replaced by its bounding box: a
/// superset, so still a correct repair, and cheaper to issue than many
/// small copies.
pub const MAX_RECTS: usize = 32;

/// Adds `r` (clipped to `bounds`) to `region`, keeping it short.
pub fn add_rect(region: &mut Vec<Rect>, r: Rect, bounds: Rect) {
    let r = r.clip(bounds);
    if r.is_empty() || region.iter().any(|x| x.contains(r)) {
        return;
    }
    region.retain(|x| !r.contains(*x));
    region.push(r);
    if region.len() > MAX_RECTS {
        let hull = region.iter().fold(Rect::default(), |h, x| h.hull(*x));
        region.clear();
        region.push(hull);
    }
}

/// The damage of one stream's source, by sequence number.
#[derive(Debug)]
pub struct Journal {
    /// Sequence number of the next entry.
    next: u64,
    /// `(seq, damage)`, oldest first.
    entries: VecDeque<(u64, Vec<Rect>)>,
    bounds: Rect,
}

/// How many changes the journal remembers. A buffer older than that is
/// repaired whole, which is what it would cost anyway once that much has
/// changed.
const DEPTH: usize = 16;

impl Journal {
    pub fn new(width: u32, height: u32) -> Journal {
        Journal {
            next: 1,
            entries: VecDeque::new(),
            bounds: Rect::new(0, 0, width as i32, height as i32),
        }
    }

    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Records a change; returns its sequence number. A resize forgets
    /// everything (every buffer is then repaired whole).
    pub fn add(&mut self, rects: &[Rect]) -> u64 {
        let mut region = Vec::new();
        for r in rects {
            add_rect(&mut region, *r, self.bounds);
        }
        let seq = self.next;
        self.next += 1;
        if self.entries.len() == DEPTH {
            self.entries.pop_front();
        }
        self.entries.push_back((seq, region));
        seq
    }

    /// The sequence number of the latest change (0 before any).
    pub fn head(&self) -> u64 {
        self.next - 1
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.bounds = Rect::new(0, 0, width as i32, height as i32);
        self.entries.clear();
    }

    /// What a buffer whose contents are as of `written` (`None`: never
    /// written) must be repaired with to show the latest state.
    pub fn repair(&self, written: Option<u64>) -> Vec<Rect> {
        self.between(written, self.head())
    }

    /// What changed after `after` (`None`: since the beginning, so
    /// everything) up to and including `upto`.
    pub fn between(&self, after: Option<u64>, upto: u64) -> Vec<Rect> {
        let Some(w) = after else {
            return vec![self.bounds];
        };
        if w >= upto {
            return Vec::new();
        }
        // The journal must still hold every entry after `w`.
        match self.entries.front() {
            Some(&(oldest, _)) if oldest <= w + 1 => {}
            _ => return vec![self.bounds],
        }
        let mut region = Vec::new();
        for (_, rects) in self.entries.iter().filter(|(s, _)| *s > w && *s <= upto) {
            for r in rects {
                add_rect(&mut region, *r, self.bounds);
            }
        }
        region
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(region: &[Rect], x: i32, y: i32) -> bool {
        region.iter().any(|r| r.contains(Rect::new(x, y, 1, 1)))
    }

    #[test]
    fn repair_is_the_union_since_the_buffer_was_written() {
        let mut j = Journal::new(100, 100);
        let a = j.add(&[Rect::new(0, 0, 10, 10)]);
        j.add(&[Rect::new(50, 50, 10, 10)]);
        j.add(&[Rect::new(90, 0, 20, 5)]); // clipped to the bounds
        assert_eq!(j.repair(None), [Rect::new(0, 0, 100, 100)]);
        assert_eq!(j.repair(Some(j.head())), []);
        let r = j.repair(Some(a));
        assert_eq!(r, [Rect::new(50, 50, 10, 10), Rect::new(90, 0, 10, 5)]);
        assert!(
            !covered(&r, 5, 5),
            "what the buffer already has is not copied"
        );
    }

    #[test]
    fn every_changed_pixel_is_repaired() {
        // Exhaustive over a small grid: after any sequence of changes, a
        // buffer written at any point gets every pixel changed since.
        let mut j = Journal::new(8, 8);
        let mut changes: Vec<Rect> = Vec::new();
        let mut seed = 7u32;
        for _ in 0..40 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let r = Rect::new(
                (seed >> 8) as i32 % 8,
                (seed >> 12) as i32 % 8,
                1 + (seed >> 16) as i32 % 4,
                1 + (seed >> 20) as i32 % 4,
            );
            changes.push(r);
            j.add(&[r]);
            for w in 0..=j.head() {
                let region = j.repair(Some(w));
                for (i, c) in changes.iter().enumerate() {
                    if (i as u64 + 1) > w {
                        for y in c.y..(c.y + c.h).min(8) {
                            for x in c.x..(c.x + c.w).min(8) {
                                assert!(
                                    covered(&region, x, y),
                                    "pixel ({x},{y}) changed at {} missed for a buffer written at {w}",
                                    i + 1
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn long_regions_become_their_hull() {
        let mut region = Vec::new();
        let bounds = Rect::new(0, 0, 1000, 1000);
        for i in 0..=MAX_RECTS as i32 {
            add_rect(&mut region, Rect::new(i * 20, i * 20, 5, 5), bounds);
        }
        assert_eq!(region, [Rect::new(0, 0, 645, 645)]);
    }

    #[test]
    fn contained_rects_are_merged() {
        let mut region = Vec::new();
        let bounds = Rect::new(0, 0, 100, 100);
        add_rect(&mut region, Rect::new(10, 10, 5, 5), bounds);
        add_rect(&mut region, Rect::new(0, 0, 50, 50), bounds);
        add_rect(&mut region, Rect::new(20, 20, 5, 5), bounds);
        assert_eq!(region, [Rect::new(0, 0, 50, 50)]);
    }
}
