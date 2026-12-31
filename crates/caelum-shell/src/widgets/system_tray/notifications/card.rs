//! Small wisp widgets the notification cards need: measuring a card
//! before its surface exists, clamping text to a number of lines, the
//! countdown ring, and hover tracking.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wisp::event::Event;
use wisp::render::path::{LineCap, Path};
use wisp::ui::{Constraints, Element, EventCx, LayoutCx, PaintCx, Widget};
use wisp::{Color, Point, Size};

/// Lays its child out at a fixed width and records the height, taking no
/// space and drawing nothing: a card is measured with the panel's layout
/// pass before its surface opens at exactly that height.
pub struct Measure<M> {
    child: Element<M>,
    width: f32,
    out: Rc<Cell<f32>>,
}

impl<M: 'static> Measure<M> {
    pub fn wrap(child: Element<M>, width: f32, out: Rc<Cell<f32>>) -> Element<M> {
        Element::new(Measure { child, width, out })
    }
}

impl<M: 'static> Widget<M> for Measure<M> {
    fn layout(&mut self, cx: &mut LayoutCx, _bc: Constraints) -> Size {
        cx.adopt(&mut self.child, 0);
        let s = self.child.layout(
            cx,
            Constraints {
                min: Size::new(self.width, 0.0),
                max: Size::new(self.width, f32::INFINITY),
            },
        );
        self.out.set(s.h.ceil());
        Size::ZERO
    }
}

/// Shows at most `max_h` of its child (whole lines when `max_h` is a
/// multiple of the line height), as Plasma limits bodies to 8 lines in a
/// popup and 5 in the history.
pub struct Clamp<M> {
    child: [Element<M>; 1],
    max_h: f32,
}

impl<M: 'static> Clamp<M> {
    pub fn wrap(child: impl Into<Element<M>>, max_h: f32) -> Element<M> {
        Element::new(Clamp {
            child: [child.into()],
            max_h,
        })
    }
}

impl<M: 'static> Widget<M> for Clamp<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let c = Constraints {
            min: Size::new(bc.min.w, 0.0),
            max: Size::new(bc.max.w, f32::INFINITY),
        };
        let s = self.child[0].layout(cx, c);
        bc.constrain(Size::new(s.w, s.h.min(self.max_h)))
    }

    fn clips(&self) -> bool {
        true
    }

    fn children(&self) -> &[Element<M>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

/// Its children side by side, on further lines when a line is full: one
/// notification can have any number of actions, and a row drew those past
/// its end over each other.
pub struct Flow<M> {
    children: Vec<Element<M>>,
    gap: f32,
}

impl<M: 'static> Flow<M> {
    pub fn wrap(children: Vec<Element<M>>, gap: f32) -> Element<M> {
        Element::new(Flow { children, gap })
    }
}

impl<M: 'static> Widget<M> for Flow<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let (mut x, mut y, mut line, mut used) = (0.0, 0.0, 0.0f32, 0.0f32);
        for c in &mut self.children {
            let s = c.layout(
                cx,
                Constraints {
                    min: Size::ZERO,
                    max: Size::new(bc.max.w, f32::INFINITY),
                },
            );
            if x > 0.0 && x + s.w > bc.max.w {
                (x, y, line) = (0.0, y + line + self.gap, 0.0);
            }
            c.set_pos(Point::new(x, y));
            x += s.w + self.gap;
            line = line.max(s.h);
            used = used.max(x - self.gap);
        }
        bc.constrain(Size::new(used, y + line))
    }

    fn children(&self) -> &[Element<M>] {
        &self.children
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.children
    }
}

/// The time left of a popup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Countdown {
    /// Running until this instant.
    Until(Instant),
    /// Paused (hovered) with this much left.
    Paused(Duration),
}

const RING_TIMER: u64 = 0x5249_4e47;

/// A ring whose arc shows the time left, drawn around the close button.
/// It repaints only when the arc's length in device pixels changes, at the
/// instant `Tray.lean`'s `px_below_iff` gives: at most `C` repaints for a
/// ring of circumference `C`, instead of one per display refresh.
pub struct Ring {
    pub countdown: Countdown,
    pub total: Duration,
    pub color: Color,
    pub size: f32,
}

/// Pixels of arc shown with `r` ms left of `t`, for circumference `c`.
pub fn arc_px(c: u64, t: u64, r: u64) -> u64 {
    c * r.min(t) / t.max(1)
}

/// Milliseconds until the arc next shrinks, with `r` ms left
/// (`Tray.lean`: `px c t r < k ↔ r ≤ (k·t − 1) / c`, `k = px c t r`).
pub fn next_change(c: u64, t: u64, r: u64) -> Option<u64> {
    let k = arc_px(c, t, r);
    if k == 0 || c == 0 {
        return None;
    }
    let below = (k * t.max(1) - 1) / c;
    Some(r.min(t) - below)
}

impl<M: 'static> Widget<M> for Ring {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        bc.constrain(Size::new(self.size, self.size))
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let left = match self.countdown {
            Countdown::Until(t) => t.saturating_duration_since(cx.now),
            Countdown::Paused(d) => d,
        };
        let total = self.total.as_millis().max(1) as u64;
        let r = left.as_millis() as u64;
        let radius = size.w.min(size.h) / 2.0 - 1.5;
        let c = (std::f32::consts::TAU * radius * cx.painter.scale())
            .round()
            .max(1.0) as u64;
        let k = arc_px(c, total, r);
        if k > 0 {
            let a0 = -std::f32::consts::FRAC_PI_2;
            let sweep = std::f32::consts::TAU * k as f32 / c as f32;
            let mut p = Path::new();
            p.arc(
                Point::new(size.w / 2.0, size.h / 2.0),
                radius,
                a0,
                a0 + sweep,
                true,
            );
            cx.painter
                .path(&Rc::new(p), Some((2.0, LineCap::Round)), self.color);
        }
        if let Countdown::Until(_) = self.countdown
            && let Some(ms) = next_change(c, total, r)
        {
            cx.request_timer(Duration::from_millis(ms.max(1)), RING_TIMER);
        }
    }

    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        if let Event::Timer(RING_TIMER) = ev {
            cx.request_paint();
            return true;
        }
        false
    }
}

const HOVER_TIMER: u64 = 0x484f_5652;

/// Reports when the pointer enters or leaves its child. wisp tells
/// widgets about hover only while painting (the window's pointer leave is
/// not routed to widgets), so the paint pass notes the hover state and a
/// zero-delay timer turns a change into a message.
pub struct Hover<M> {
    child: [Element<M>; 1],
    /// What the item believes; a change from it is reported.
    believed: bool,
    seen: Cell<bool>,
    on_change: Box<dyn Fn(bool) -> M>,
}

impl<M: 'static> Hover<M> {
    pub fn wrap(
        child: impl Into<Element<M>>,
        believed: bool,
        on_change: impl Fn(bool) -> M + 'static,
    ) -> Element<M> {
        Element::new(Hover {
            child: [child.into()],
            believed,
            seen: Cell::new(believed),
            on_change: Box::new(on_change),
        })
    }
}

impl<M: 'static> Widget<M> for Hover<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        bc.constrain(s)
    }

    fn paint(&self, cx: &mut PaintCx, _size: Size) {
        let now = cx.is_hovered();
        self.seen.set(now);
        if now != self.believed {
            cx.request_timer(Duration::ZERO, HOVER_TIMER);
        }
    }

    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        if let Event::Timer(HOVER_TIMER) = ev {
            let now = self.seen.get();
            if now != self.believed {
                self.believed = now;
                cx.emit((self.on_change)(now));
            }
            return true;
        }
        false
    }

    fn children(&self) -> &[Element<M>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

/// The tray icon's job ring (Plasma's `PieChart`, thickness 5): an arc
/// from the top, clockwise, for `percent` of 100.
pub struct Pie {
    pub percent: u32,
    pub color: Color,
    pub thickness: f32,
}

impl<M: 'static> Widget<M> for Pie {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        bc.max
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let p = self.percent.min(100);
        if p == 0 {
            return;
        }
        let radius = (size.w.min(size.h) - self.thickness) / 2.0;
        let a0 = -std::f32::consts::FRAC_PI_2;
        let sweep = std::f32::consts::TAU * p as f32 / 100.0;
        let mut path = Path::new();
        path.arc(
            Point::new(size.w / 2.0, size.h / 2.0),
            radius,
            a0,
            a0 + sweep,
            true,
        );
        cx.painter.path(
            &Rc::new(path),
            Some((self.thickness, LineCap::Butt)),
            self.color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The derived next-change instant against a scan of every millisecond.
    #[test]
    fn the_ring_wakes_exactly_when_its_arc_shrinks() {
        for &(c, t) in &[(63u64, 5000u64), (126, 5000), (63, 10_000), (7, 3)] {
            let mut wakes = 0;
            let mut r = t;
            while let Some(d) = next_change(c, t, r) {
                let k = arc_px(c, t, r);
                // Nothing changes before the wake...
                for s in (r - d + 1)..=r {
                    assert_eq!(arc_px(c, t, s), k, "c={c} t={t} r={r} s={s}");
                }
                // ...and the arc is shorter at it.
                assert!(arc_px(c, t, r - d) < k);
                r -= d;
                wakes += 1;
            }
            assert!(wakes <= c, "at most one wake per pixel: {wakes} > {c}");
            assert_eq!(arc_px(c, t, r), 0);
        }
    }
}
