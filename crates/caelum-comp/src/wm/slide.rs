//! The virtual desktop switch slides, as KWin's Slide effect does: the
//! view moves across the desktop grid on two springs (KWin's
//! `SpringMotion`, k = 300 / factor, ζ = 1.1, RK4 in 10 ms steps), the
//! desktops `HorizontalGap` (45) px apart across and `VerticalGap` (20)
//! down. Windows on one desktop move with it, the desktop background (the
//! lower layer surfaces) is drawn on every desktop in view
//! (`SlideBackground`, else once, still); windows on all desktops, the
//! panels and the window moved along stay put. Plasma's `slideEnabled`
//! off switches at once (`effects.slide`).

use std::time::Duration;

use smithay::desktop::Window;
use smithay::utils::{Logical, Point, Rectangle, Size};

use super::WmData;
use super::fx::Clock;
use crate::render::Scene;
use crate::state::State;

/// `SpringMotion`'s time step (s) and stop distance (px, px/s).
const STEP: f64 = 0.01;
const EPSILON: f64 = 1.0;

/// KWin's `SpringMotion` on one axis: `x'' = k(a − x) − c·x'`,
/// `c = 2ζ√k`, integrated by RK4 at fixed steps with the position
/// interpolated linearly between the two samples around the time.
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    /// (position, velocity) before and after the current time.
    prev: (f64, f64),
    next: (f64, f64),
    t: f64,
    k: f64,
    c: f64,
    anchor: f64,
    /// Stop distance (`SpringMotion::setEpsilon`).
    epsilon: f64,
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a * (1.0 - t) + b * t
}

impl Spring {
    pub fn new(k: f64, zeta: f64) -> Spring {
        Spring {
            prev: (0.0, 0.0),
            next: (0.0, 0.0),
            t: 1.0,
            k,
            c: 2.0 * k.sqrt() * zeta,
            anchor: 0.0,
            epsilon: EPSILON,
        }
    }

    /// `SpringMotion::setEpsilon` (a fade spanning 0..1 stops at 0.01).
    pub fn set_epsilon(&mut self, e: f64) {
        self.epsilon = e;
    }

    pub fn position(&self) -> f64 {
        lerp(self.prev.0, self.next.0, self.t)
    }

    pub fn velocity(&self) -> f64 {
        lerp(self.prev.1, self.next.1, self.t)
    }

    pub fn set_position(&mut self, p: f64) {
        self.next = (p, self.velocity());
        self.t = 1.0;
    }

    pub fn set_anchor(&mut self, a: f64) {
        self.anchor = a;
    }

    pub fn moving(&self) -> bool {
        (self.position() - self.anchor).abs() > self.epsilon || self.velocity().abs() > self.epsilon
    }

    fn slope(&self, s: (f64, f64), dt: f64, k: (f64, f64)) -> (f64, f64) {
        let (p, v) = (s.0 + k.0 * dt, s.1 + k.1 * dt);
        (v, (self.anchor - p) * self.k - v * self.c)
    }

    fn integrate(&self, s: (f64, f64), dt: f64) -> (f64, f64) {
        let k1 = self.slope(s, 0.0, (0.0, 0.0));
        let k2 = self.slope(s, 0.5 * dt, k1);
        let k3 = self.slope(s, 0.5 * dt, k2);
        let k4 = self.slope(s, dt, k3);
        let dp = (k1.0 + 2.0 * k2.0 + 2.0 * k3.0 + k4.0) / 6.0;
        let dv = (k1.1 + 2.0 * k2.1 + 2.0 * k3.1 + k4.1) / 6.0;
        (s.0 + dp * dt, s.1 + dv * dt)
    }

    pub fn advance(&mut self, ms: u32) {
        if !self.moving() {
            return;
        }
        // Animation speed 0: straight to the anchor.
        if self.k.is_infinite() {
            self.next = (self.anchor, 0.0);
            return;
        }
        self.t += ms as f64 / 1000.0 / STEP;
        while self.t > 1.0 {
            self.prev = self.next;
            self.next = self.integrate(self.next, STEP);
            self.t -= 1.0;
        }
    }
}

/// A desktop switch in motion.
pub struct Slide {
    x: Spring,
    y: Spring,
    clock: Clock,
    /// The virtual screen's size: the springs move in its pixels.
    span: Size<f64, Logical>,
    /// The window that went along (not moved by the slide).
    pub with: Option<Window>,
    /// Grid columns.
    cols: u32,
    /// `HorizontalGap`, `VerticalGap`.
    gap: (f64, f64),
}

impl Slide {
    pub fn tick(&mut self, at: Duration, cap: u32) {
        let ms = self.clock.tick(at, cap);
        self.x.advance(ms);
        self.y.advance(ms);
    }

    pub fn moving(&self) -> bool {
        self.x.moving() || self.y.moving()
    }

    /// Where the view is, in desktop grid coordinates.
    fn position(&self) -> (f64, f64) {
        (
            self.x.position() / self.span.w,
            self.y.position() / self.span.h,
        )
    }

    fn coords(&self, desktop: u32) -> (f64, f64) {
        ((desktop % self.cols) as f64, (desktop / self.cols) as f64)
    }

    /// Where desktop `desktop` is drawn on an output of `out` size, if in
    /// view (`SlideEffectScreen::getDrawCoords`, whole pixels).
    pub fn offset(&self, desktop: u32, out: Size<i32, Logical>) -> Option<Point<i32, Logical>> {
        let (gx, gy) = self.coords(desktop);
        let (px, py) = self.position();
        let (dx, dy) = (gx - px, gy - py);
        if dx.abs() >= 1.0 || dy.abs() >= 1.0 {
            return None;
        }
        Some(Point::from((
            (dx * (out.w as f64 + self.gap.0)) as i32,
            (dy * (out.h as f64 + self.gap.1)) as i32,
        )))
    }

    /// The desktops in view.
    fn visible(&self, count: u32) -> impl Iterator<Item = u32> + '_ {
        (0..count).filter(|&d| self.offset(d, Size::from((1, 1))).is_some())
    }
}

fn count(scene: &Scene) -> u32 {
    scene.config.windows.desktops.len().max(1) as u32
}

/// Where window `w` (frame `geo` in the space, or out of it) is drawn on
/// an output of `out` size during a slide: `None` when it is not moved.
pub fn offset(scene: &Scene, w: &Window, out: Size<i32, Logical>) -> Option<Point<i32, Logical>> {
    let slide = scene.wm.fx.slide.as_ref()?;
    if slide.with.as_ref() == Some(w) {
        return None;
    }
    slide.offset(WmData::get(w).desktop.get()?, out)
}

/// Hidden windows a slide shows: on another desktop in view, not
/// minimized, not hidden by "show desktop" (KWin's slide only lifts the
/// desktop's own hiding).
pub fn shown_hidden(scene: &Scene, w: &Window) -> bool {
    let Some(slide) = &scene.wm.fx.slide else {
        return false;
    };
    let d = WmData::get(w);
    d.managed.get()
        && !d.minimized.get()
        && !scene.wm.show_desktop
        && d.desktop
            .get()
            .is_some_and(|k| k != scene.wm.desktop && slide.visible(count(scene)).any(|v| v == k))
}

/// Where the desktop background is drawn on output `out_geo`: once per
/// desktop in view (`SlideBackground`), else once in place.
pub fn background_offsets(
    scene: &Scene,
    out_geo: Rectangle<i32, Logical>,
) -> Vec<Point<i32, Logical>> {
    match &scene.wm.fx.slide {
        Some(slide) if scene.config.effects.slide.slide_background => slide
            .visible(count(scene))
            .filter_map(|d| slide.offset(d, out_geo.size))
            .collect(),
        _ => vec![Point::default()],
    }
}

impl State {
    /// Hook (`wm_switch_desktop`): the view slides from desktop `old` (or
    /// from where a slide in motion is) to the current one. Not while the
    /// overview is up (KWin's active full-screen effect).
    pub fn fx_desktop_switched(&mut self, old: u32, with: Option<Window>) {
        self.fx_tints_desktop();
        if self.wm.overview.is_some() || self.wm.fx.overview_out.is_some() {
            return;
        }
        let cfg = &self.config.effects.slide;
        if !cfg.enabled {
            self.wm.fx.slide = None;
            return;
        }
        let gap = (cfg.horizontal_gap as f64, cfg.vertical_gap as f64);
        let span = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .reduce(|a, b| a.merge(b))
            .map_or(Size::from((1.0, 1.0)), |r| r.size.to_f64());
        let n = self.wm_desktop_count();
        let cols = n.div_ceil(self.config.windows.desktop_rows.clamp(1, n));
        let start = match &self.wm.fx.slide {
            Some(s) => s.position(),
            None => ((old % cols) as f64, (old / cols) as f64),
        };
        let k = 300.0 / self.config.windows.animation_factor;
        let mut slide = self.wm.fx.slide.take().unwrap_or(Slide {
            x: Spring::new(k, 1.1),
            y: Spring::new(k, 1.1),
            clock: Clock::default(),
            span,
            with: None,
            cols,
            gap,
        });
        let end = slide.coords(self.wm.desktop);
        slide.span = span;
        slide.gap = gap;
        slide.x.set_anchor(end.0 * span.w);
        slide.x.set_position(start.0 * span.w);
        slide.y.set_anchor(end.1 * span.h);
        slide.y.set_position(start.1 * span.h);
        slide.clock = Clock::default();
        slide.with = with;
        self.wm.fx.slide = Some(slide);
        self.queue_redraw_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The port against the closed form of the overdamped oscillator it
    /// integrates (ζ = 1.1: no overshoot), from rest at distance D.
    #[test]
    fn spring_follows_the_overdamped_solution() {
        let (k, zeta, d) = (300.0f64, 1.1f64, 1965.0f64);
        let mut s = Spring::new(k, zeta);
        s.set_anchor(d);
        s.set_position(0.0);
        let w = k.sqrt();
        let r = (zeta * zeta - 1.0).sqrt();
        let (l1, l2) = (-w * (zeta - r), -w * (zeta + r));
        // x(t) = d + A e^{l1 t} + B e^{l2 t}, x(0) = 0, x'(0) = 0.
        let a = d * l2 / (l1 - l2);
        let b = -d * l1 / (l1 - l2);
        let exact = |t: f64| d + a * (l1 * t).exp() + b * (l2 * t).exp();
        // At its own 10 ms steps the RK4 port tracks the solution.
        let mut ms: u32 = 0;
        let mut last = 0.0;
        while s.moving() {
            s.advance(10);
            ms += 10;
            let p = s.position();
            assert!(
                (p - exact(ms as f64 / 1000.0)).abs() < 0.5,
                "at {ms} ms: {p}"
            );
            assert!(p >= last - 1e-9 && p <= d + 1e-9, "no overshoot");
            last = p;
            assert!(ms < 5000);
        }
        // Settles (within 1 px, under 1 px/s) in about 0.95 s at the
        // default speed: e^{l1 t}·|A·l1| = 1.
        let settle = ((a * l1).abs().ln() / -l1 * 1000.0) as u32;
        assert!(ms.abs_diff(settle) <= 20, "{ms} ms against {settle} ms");
        // Between steps the position is the straight line between samples.
        let mut s = Spring::new(k, zeta);
        s.set_anchor(d);
        s.set_position(0.0);
        s.advance(10);
        let p10 = s.position();
        s.advance(10);
        let p20 = s.position();
        let mut s = Spring::new(k, zeta);
        s.set_anchor(d);
        s.set_position(0.0);
        s.advance(10);
        s.advance(4);
        assert!((s.position() - (p10 + 0.4 * (p20 - p10))).abs() < 1e-9);
        // Speed 0: there at once.
        let mut s = Spring::new(300.0 / 0.0, zeta);
        s.set_anchor(d);
        s.set_position(0.0);
        s.advance(0);
        assert!(!s.moving() && s.position() == d);
    }

    #[test]
    fn offsets_follow_the_grid() {
        let slide = Slide {
            x: Spring::new(300.0, 1.1),
            y: Spring::new(300.0, 1.1),
            clock: Clock::default(),
            span: Size::from((1920.0, 1080.0)),
            with: None,
            cols: 2,
            gap: (45.0, 20.0),
        };
        let mut s = slide;
        s.x.set_position(0.5 * 1920.0);
        let out = Size::from((1920, 1080));
        assert_eq!(s.offset(0, out), Some(Point::from((-982, 0))));
        assert_eq!(s.offset(1, out), Some(Point::from((982, 0))));
        assert_eq!(s.offset(2, out), None);
        assert_eq!(s.visible(4).collect::<Vec<_>>(), vec![0, 1]);
    }
}
