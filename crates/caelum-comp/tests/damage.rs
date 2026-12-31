//! The damage tracker's promise, checked pixel by pixel on random scenes:
//! a buffer repainted only where the tracker says is the whole frame drawn
//! from scratch, at every buffer age. The vendored tracker leaves out
//! damage behind opaque regions (`vendor/smithay-hidden-damage.patch`);
//! the proof is `proofs/HiddenDamage.lean`.

use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::utils::{Buffer, Physical, Rectangle, Scale, Transform};

const N: i32 = 24;
type Rect = Rectangle<i32, Physical>;

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rectangle::new((x, y).into(), (w, h).into())
}

/// An element whose pixels carry numbers instead of colours: `ink[i]` is
/// what pixel `i` shows, `solid[i]` whether it hides what is below.
#[derive(Clone)]
struct Pane {
    id: Id,
    geo: Rect,
    ink: Vec<u32>,
    solid: Vec<bool>,
    /// The regions it declares opaque (all of their pixels are solid).
    opaque: Vec<Rect>,
    /// The damage of each commit, oldest first.
    commits: Vec<Rect>,
}

impl Element for Pane {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commits.len().into()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((self.geo.size.w as f64, self.geo.size.h as f64).into())
    }
    fn geometry(&self, _: Scale<f64>) -> Rect {
        self.geo
    }
    fn damage_since(
        &self,
        _: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self.current_commit().distance(commit) {
            Some(n) if n <= self.commits.len() => self.commits[self.commits.len() - n..]
                .iter()
                .copied()
                .collect(),
            _ => DamageSet::from_slice(&[Rectangle::from_size(self.geo.size)]),
        }
    }
    fn opaque_regions(&self, _: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.opaque.iter().copied().collect()
    }
}

/// What pixel (x, y) shows: the numbers of every pane down to the first
/// solid pixel.
fn shown(panes: &[Pane], x: i32, y: i32) -> Vec<u32> {
    let mut out = Vec::new();
    for p in panes {
        if p.geo.contains((x, y)) {
            let i = ((y - p.geo.loc.y) * p.geo.size.w + x - p.geo.loc.x) as usize;
            out.push(p.ink[i]);
            if p.solid[i] {
                break;
            }
        }
    }
    out
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: i32) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i32
    }
    fn part_of(&mut self, w: i32, h: i32) -> Rect {
        let (x, y) = (self.below(w), self.below(h));
        rect(x, y, 1 + self.below(w - x), 1 + self.below(h - y))
    }
}

fn pane(r: &mut Rng, ink: &mut u32) -> Pane {
    let (w, h) = (4 + r.below(N), 4 + r.below(N));
    let geo = rect(r.below(N) - 4, r.below(N) - 4, w, h);
    let mut p = Pane {
        id: Id::new(),
        geo,
        ink: vec![0; (w * h) as usize],
        solid: vec![false; (w * h) as usize],
        opaque: Vec::new(),
        commits: Vec::new(),
    };
    paint(&mut p, rect(0, 0, w, h), r.below(3) > 0, ink);
    declare(&mut p, r);
    p
}

/// A commit that repaints `part`, solid or not.
fn paint(p: &mut Pane, part: Rect, solid: bool, ink: &mut u32) {
    *ink += 1;
    for y in part.loc.y..part.loc.y + part.size.h {
        for x in part.loc.x..part.loc.x + part.size.w {
            let i = (y * p.geo.size.w + x) as usize;
            (p.ink[i], p.solid[i]) = (*ink, solid);
        }
    }
    p.commits.push(part);
    // A region is never declared over a pixel that is not solid.
    let (w, s) = (p.geo.size.w, p.solid.clone());
    p.opaque.retain(|o| {
        (o.loc.y..o.loc.y + o.size.h)
            .all(|y| (o.loc.x..o.loc.x + o.size.w).all(|x| s[(y * w + x) as usize]))
    });
}

/// Declares a random region opaque if its pixels are solid (without any
/// damage, as a client may), or takes every region back.
fn declare(p: &mut Pane, r: &mut Rng) {
    let part = if r.below(3) == 0 {
        r.part_of(p.geo.size.w, p.geo.size.h)
    } else {
        Rectangle::from_size(p.geo.size)
    };
    p.opaque.clear();
    let w = p.geo.size.w;
    let all = (part.loc.y..part.loc.y + part.size.h)
        .all(|y| (part.loc.x..part.loc.x + part.size.w).all(|x| p.solid[(y * w + x) as usize]));
    if all && r.below(4) > 0 {
        p.opaque.push(part);
    }
}

#[test]
fn repainting_the_damage_gives_the_whole_frame() {
    let mut quiet = 0;
    for seed in 1..400u64 {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut ink = 0;
        let mut panes: Vec<Pane> = (0..5).map(|_| pane(&mut r, &mut ink)).collect();
        let mut tracker = OutputDamageTracker::new((N, N), 1.0, Transform::Normal);
        // Three buffers drawn in turn, each with the frame it last got.
        let mut buffers: Vec<Option<(usize, Vec<Vec<u32>>)>> = vec![None; 3];
        let mut frame = 0;
        for step in 0..60 {
            for _ in 0..1 + r.below(2) {
                let i = r.below(panes.len() as i32) as usize;
                match r.below(9) {
                    0 => panes[i].geo.loc += (r.below(5) - 2, r.below(5) - 2).into(),
                    1 => {
                        let j = r.below(panes.len() as i32) as usize;
                        panes.swap(i, j);
                    }
                    2 if panes.len() > 2 => {
                        panes.remove(i);
                    }
                    3 if panes.len() < 7 => {
                        let p = pane(&mut r, &mut ink);
                        panes.insert(i, p);
                    }
                    4 => declare(&mut panes[i], &mut r),
                    _ => {
                        let size = panes[i].geo.size;
                        let part = r.part_of(size.w, size.h);
                        let solid = r.below(3) > 0;
                        paint(&mut panes[i], part, solid, &mut ink);
                    }
                }
            }
            let want: Vec<Vec<u32>> = (0..N * N).map(|i| shown(&panes, i % N, i / N)).collect();
            let slot = &mut buffers[frame % 3];
            let age = slot.as_ref().map_or(0, |(f, _)| frame - f);
            let damage = tracker.damage_output(age, &panes).unwrap().0.cloned();
            let Some(damage) = damage else {
                // Nothing to draw: the newest buffer stays on screen.
                quiet += 1;
                let newest = buffers.iter().flatten().max_by_key(|(f, _)| *f).unwrap();
                assert!(
                    newest.1 == want,
                    "seed {seed} step {step}: a change went unseen"
                );
                continue;
            };
            let old = slot
                .take()
                .map_or_else(|| vec![vec![u32::MAX]; (N * N) as usize], |(_, b)| b);
            let new: Vec<Vec<u32>> = old
                .into_iter()
                .enumerate()
                .map(|(i, was)| {
                    let at = (i as i32 % N, i as i32 / N);
                    if damage.iter().any(|d| d.contains(at)) {
                        want[i].clone()
                    } else {
                        was
                    }
                })
                .collect();
            assert!(
                new == want,
                "seed {seed} step {step} age {age}: stale pixels"
            );
            *slot = Some((frame, new));
            frame += 1;
        }
    }
    assert!(quiet > 100, "scenes with only hidden changes: {quiet}");
}

/// A wallpaper changing behind a window that leaves it two corner squares
/// damages those alone, and behind one that covers it, nothing.
#[test]
fn hidden_damage_is_left_out() {
    let mut ink = 0;
    let mut r = Rng(7);
    let full = rect(0, 0, N, N);
    let mut wall = pane(&mut r, &mut ink);
    (wall.geo, wall.ink, wall.solid) = (
        full,
        vec![0; (N * N) as usize],
        vec![true; (N * N) as usize],
    );
    wall.opaque = vec![full];
    let mut window = wall.clone();
    window.id = Id::new();
    window.opaque = vec![rect(0, 0, N, N - 5), rect(5, N - 5, N - 10, 5)];
    let mut tracker = OutputDamageTracker::new((N, N), 1.0, Transform::Normal);
    let mut panes = [window, wall];
    tracker.damage_output(0, &panes).unwrap();
    paint(&mut panes[1], full, true, &mut ink);
    let damage = tracker
        .damage_output(1, &panes)
        .unwrap()
        .0
        .cloned()
        .unwrap();
    let area: i32 = damage.iter().map(|d| d.size.w * d.size.h).sum();
    assert_eq!(area, 50, "{damage:?}");
    panes[0].opaque = vec![full];
    tracker.damage_output(1, &panes).unwrap();
    paint(&mut panes[1], full, true, &mut ink);
    assert!(tracker.damage_output(1, &panes).unwrap().0.is_none());
}

/// The slices of a shadow or a title bar, side by side, still meet when the
/// window is drawn at another size: each edge goes to its nearest pixel.
/// Their widths were rounded apart from their places, so slices overlapped
/// by a pixel, a dark line in every shadow of the window grid, or left a gap.
#[test]
fn neighbours_still_meet_when_scaled() {
    let mut r = Rng(0x2028_1228_9bb1_33a1);
    for _ in 0..2000 {
        let (origin, k) = (r.below(50), 0.05 + r.below(300) as f64 / 100.0);
        let (at, split, end) = (r.below(60), 1 + r.below(200), 1 + r.below(90));
        let slice = |x: i32, w: i32| {
            let mut p = pane(&mut Rng(1), &mut 0);
            p.geo = rect(x, 7, w, 9);
            RescaleRenderElement::from_element(p, (origin, 3).into(), Scale::from(k))
                .geometry(Scale::from(1.0))
        };
        let (a, b) = (slice(at, split), slice(at + split, end));
        assert_eq!(a.loc.x + a.size.w, b.loc.x, "{origin} {k} {at} {split}");
    }
}
