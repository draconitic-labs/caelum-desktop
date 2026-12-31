//! KWin's `shakecursor` effect: shaking the pointer magnifies the cursor, so it is easy
//! to find; it shrinks back two seconds after the last shake.
//!
//! The detector keeps the pointer's turning points of the last second
//! (same-direction motion within a pixel of slack merges into one point).
//! The path through them, over the diagonal of their bounding box, is the
//! shake factor; above the sensitivity (4) with a diagonal of at least
//! 100 px, it is a shake. Pressed buttons and warps reset it; a constrained
//! pointer is ignored.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::input::pointer::CursorIcon;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Physical, Point, Scale};

use caelum_config::ShakeCursorEffect;

use super::fx::{Curve, Tween};
use crate::cursor::{Cursor, CursorImage};
use crate::render::CaelumElement;
use crate::state::State;

/// `ShakeCursorConfig` defaults (`effects.shakecursor` has Plasma's).
const INTERVAL_MS: u64 = 1000;
const SENSITIVITY: f64 = 4.0;
#[cfg(test)]
const MAGNIFICATION: f64 = 3.0;
#[cfg(test)]
const OVER_MAGNIFICATION: f64 = 1.0;
/// Not scaled by the animation speed ("not an animation from user
/// perspective").
const SCALE_MS: u64 = 200;
const DEFLATE_MS: u64 = 2000;
/// The size the large cursor is loaded at, per nominal pixel
/// (`prefetchDevicePixelRatio` = magnification + 8 × over-magnification).
fn prefetch(cfg: &ShakeCursorEffect) -> u32 {
    (cfg.magnification + 8.0 * cfg.over_magnification).ceil().clamp(1.0, 64.0) as u32
}

/// `ShakeDetector`, with `TimeInterval` and `Sensitivity`.
pub struct Detector {
    history: VecDeque<(Point<f64, Logical>, u64)>,
    interval_ms: u64,
    sensitivity: f64,
}

impl Default for Detector {
    fn default() -> Detector {
        Detector {
            history: VecDeque::new(),
            interval_ms: INTERVAL_MS,
            sensitivity: SENSITIVITY,
        }
    }
}

/// KWin's `sameSign` with one pixel of tolerance.
fn same_sign(a: f64, b: f64) -> bool {
    const T: f64 = 1.0;
    (a >= -T && b >= -T) || (a <= T && b <= T)
}

impl Detector {
    pub fn reset(&mut self) {
        self.history.clear();
    }

    /// The pointer moved to `pos` at `ms`: whether that completed a shake.
    pub fn update(&mut self, pos: Point<f64, Logical>, ms: u64) -> bool {
        while self
            .history
            .front()
            .is_some_and(|&(_, t)| ms.saturating_sub(t) >= self.interval_ms)
        {
            self.history.pop_front();
        }
        let n = self.history.len();
        if n >= 2 {
            let (last, _) = self.history[n - 1];
            let (prev, _) = self.history[n - 2];
            if same_sign(last.x - prev.x, pos.x - last.x)
                && same_sign(last.y - prev.y, pos.y - last.y)
            {
                self.history[n - 1] = (pos, ms);
                return false;
            }
        }
        self.history.push_back((pos, ms));
        let first = self.history[0].0;
        let (mut l, mut t, mut r, mut b) = (first.x, first.y, first.x, first.y);
        let mut distance = 0.0;
        for (i, &(p, _)) in self.history.iter().enumerate().skip(1) {
            let q = self.history[i - 1].0;
            distance += ((p.x - q.x).powi(2) + (p.y - q.y).powi(2)).sqrt();
            l = l.min(p.x);
            t = t.min(p.y);
            r = r.max(p.x);
            b = b.max(p.y);
        }
        let diagonal = ((r - l).powi(2) + (b - t).powi(2)).sqrt();
        if diagonal < 100.0 {
            return false;
        }
        if distance / diagonal > self.sensitivity {
            self.history.clear();
            return true;
        }
        false
    }
}

/// The effect's state (part of `Wm`'s effects).
pub struct Shake {
    detector: Detector,
    /// The magnification animating, from its start.
    scale: Option<Tween>,
    current: f64,
    target: f64,
    /// Which deflate timer is the live one.
    generation: u64,
    /// The arrow, loaded large.
    big: RefCell<Option<Cursor>>,
    /// The size `big` is loaded at, per nominal pixel.
    prefetch: u32,
}

impl Default for Shake {
    fn default() -> Shake {
        Shake {
            detector: Detector::default(),
            scale: None,
            current: 1.0,
            target: 1.0,
            generation: 0,
            big: RefCell::new(None),
            prefetch: prefetch(&ShakeCursorEffect::default()),
        }
    }
}

impl Shake {
    /// The cursor's magnification now (1: the effect is idle).
    pub fn magnification(&self, now: Instant) -> f64 {
        self.scale.as_ref().map_or(self.current, |t| t.value(now))
    }

    /// Whether the magnification is still changing.
    pub fn moving(&self, now: Instant) -> bool {
        self.scale.as_ref().is_some_and(|t| !t.done(now))
    }

    /// `animateTo`.
    fn animate_to(&mut self, m: f64, now: Instant) {
        if self.target == m {
            return;
        }
        let from = self.magnification(now);
        self.scale = Some(Tween::new(
            from,
            m,
            now,
            Duration::from_millis(SCALE_MS),
            Curve::InOutCubic,
        ));
        self.target = m;
    }

    /// The effect unloaded: the arrow is back to its size at once and a
    /// pending deflate does nothing.
    pub fn stop(&mut self) {
        self.detector.reset();
        self.scale = None;
        self.current = 1.0;
        self.target = 1.0;
        self.generation += 1;
    }

    /// Drops a finished animation, keeping its end value.
    pub fn settle(&mut self, now: Instant) {
        if let Some(t) = &self.scale
            && t.done(now)
        {
            self.current = t.value(now);
            self.scale = None;
            if self.current == 1.0 {
                self.big.replace(None);
            }
        }
    }
}

/// The large arrow and the scale it is drawn at (the normal one's size
/// times the magnification); `None` when the effect is idle.
pub fn picture(
    shake: &Shake,
    theme: &str,
    size: u32,
    normal: &mut Cursor,
) -> Option<(CursorImage, f64)> {
    let m = shake.magnification(Instant::now());
    if m == 1.0 {
        return None;
    }
    let base = normal.named(CursorIcon::Default)?;
    let big = shake
        .big
        .borrow_mut()
        .get_or_insert_with(|| Cursor::new(theme, size.max(1) * shake.prefetch))
        .named(CursorIcon::Default)?;
    let s = base.size.0.max(1) as f64 * m / big.size.0.max(1) as f64;
    Some((big, s))
}

/// `pixels` (premultiplied, 4 bytes a pixel, rows packed, `from` in size)
/// scaled bilinearly to `to`, of which the top-left `keep` is returned.
pub fn resample(pixels: &[u8], from: (u32, u32), to: (u32, u32), keep: (u32, u32)) -> Vec<u8> {
    let (fw, fh) = (from.0.max(1) as usize, from.1.max(1) as usize);
    let (kw, kh) = (keep.0.min(to.0) as usize, keep.1.min(to.1) as usize);
    let (sx, sy) = (fw as f64 / to.0.max(1) as f64, fh as f64 / to.1.max(1) as f64);
    let at = |x: usize, y: usize, c: usize| pixels.get((y * fw + x) * 4 + c).copied().unwrap_or(0) as f64;
    let mut out = vec![0u8; kw * kh * 4];
    for y in 0..kh {
        // The source position of the pixel's centre.
        let v = ((y as f64 + 0.5) * sy - 0.5).clamp(0.0, (fh - 1) as f64);
        let (y0, ty) = (v.floor() as usize, v.fract());
        let y1 = (y0 + 1).min(fh - 1);
        for x in 0..kw {
            let u = ((x as f64 + 0.5) * sx - 0.5).clamp(0.0, (fw - 1) as f64);
            let (x0, tx) = (u.floor() as usize, u.fract());
            let x1 = (x0 + 1).min(fw - 1);
            for c in 0..4 {
                let top = at(x0, y0, c) * (1.0 - tx) + at(x1, y0, c) * tx;
                let bottom = at(x0, y1, c) * (1.0 - tx) + at(x1, y1, c) * tx;
                out[(y * kw + x) * 4 + c] = (top * (1.0 - ty) + bottom * ty).round() as u8;
            }
        }
    }
    out
}

/// The magnified arrow drawn in place of the cursor at `pos` (physical,
/// output-local), scaled about its hotspot; `None` when the effect is idle.
pub fn elements(
    renderer: &mut GlesRenderer,
    shake: &Shake,
    theme: &str,
    size: u32,
    normal: &mut Cursor,
    pos: Point<f64, Physical>,
) -> Option<Vec<CaelumElement<GlesRenderer>>> {
    let (big, s) = picture(shake, theme, size, normal)?;
    let loc = pos - big.hotspot.to_f64();
    let e = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        loc,
        &big.buffer,
        None,
        None,
        None,
        Kind::Cursor,
    )
    .ok()?;
    let mut out = Vec::with_capacity(1);
    super::fx::push_scaled(
        &mut out,
        CaelumElement::from(e),
        pos.to_i32_round(),
        Scale::from(s),
    );
    Some(out)
}

impl State {
    /// The magnified arrow while the effect runs and the pointer shows:
    /// the large image and the scale it is drawn at (`render.rs` draws it
    /// in place of the shape; a cast that sends the pointer as metadata
    /// sends it too, `protocols/pointer_meta.rs`).
    pub fn shake_picture(&mut self) -> Option<(CursorImage, f64)> {
        if matches!(
            self.cursor.status,
            smithay::input::pointer::CursorImageStatus::Hidden
        ) {
            return None;
        }
        let theme = &self.config.theme;
        picture(
            &self.wm.fx.shake,
            &theme.cursor_theme,
            theme.cursor_size,
            &mut self.cursor,
        )
    }

    /// Hook: the pointer moved by a device (not a warp). `constrained`: a
    /// client holds it locked or confined.
    pub fn wm_shake_motion(&mut self, pos: Point<f64, Logical>, ms: u64, constrained: bool) {
        let cfg = self.config.effects.shakecursor.clone();
        if self.pointer.is_grabbed() || !cfg.enabled {
            self.wm.fx.shake.detector.reset();
            return;
        }
        // `reconfigure`: the detector's settings; the large arrow loads
        // again at a new size.
        let shake = &mut self.wm.fx.shake;
        shake.detector.interval_ms = cfg.interval_ms as u64;
        shake.detector.sensitivity = cfg.sensitivity;
        if shake.prefetch != prefetch(&cfg) {
            shake.prefetch = prefetch(&cfg);
            shake.big.borrow_mut().take();
        }
        if constrained || !self.wm.fx.shake.detector.update(pos, ms) {
            return;
        }
        // `inflate`: `Magnification`, then `OverMagnification` more per
        // further shake (each read as it inflates).
        let now = Instant::now();
        let shake = &mut self.wm.fx.shake;
        let m = if shake.target == 1.0 {
            cfg.magnification
        } else {
            shake.target + cfg.over_magnification
        };
        shake.animate_to(m, now);
        shake.generation += 1;
        let generation = shake.generation;
        let timer = Timer::from_duration(Duration::from_millis(DEFLATE_MS));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            if state.wm.fx.shake.generation == generation {
                state.wm.fx.shake.animate_to(1.0, Instant::now());
                state.queue_redraw_pointer_output();
            }
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("shake timer: {e}");
        }
        self.queue_redraw_pointer_output();
    }

    /// Hook: the pointer was warped (moved by the compositor).
    pub fn wm_shake_warp(&mut self) {
        self.wm.fx.shake.detector.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f64, y: f64) -> Point<f64, Logical> {
        (x, y).into()
    }

    #[test]
    fn back_and_forth_is_a_shake() {
        let mut d = Detector::default();
        let mut shook = false;
        // 200 px strokes, 50 ms apart: the path grows by 200 per stroke
        // over a 200 px diagonal.
        for i in 0..12u64 {
            let x = if i % 2 == 0 { 100.0 } else { 300.0 };
            shook |= d.update(p(x, 100.0), i * 50);
        }
        assert!(shook);
    }

    #[test]
    fn straight_motion_merges_and_is_no_shake() {
        let mut d = Detector::default();
        for i in 0..50u64 {
            assert!(!d.update(p(i as f64 * 20.0, 100.0), i * 10));
        }
        // One stroke: the merged points are the start and the end.
        assert!(d.history.len() <= 2);
    }

    #[test]
    fn small_wiggle_is_no_shake() {
        let mut d = Detector::default();
        for i in 0..40u64 {
            let x = if i % 2 == 0 { 100.0 } else { 140.0 };
            assert!(!d.update(p(x, 100.0), i * 20));
        }
    }

    #[test]
    fn old_points_expire() {
        let mut d = Detector::default();
        for i in 0..4u64 {
            let x = if i % 2 == 0 { 100.0 } else { 300.0 };
            d.update(p(x, 100.0), i * 600);
        }
        assert!(d.history.len() <= 2);
    }

    #[test]
    fn inflates_then_over_magnifies() {
        let mut s = Shake::default();
        let t0 = Instant::now();
        s.animate_to(MAGNIFICATION, t0);
        assert_eq!(s.magnification(t0), 1.0);
        let t1 = t0 + Duration::from_millis(SCALE_MS);
        assert_eq!(s.magnification(t1), 3.0);
        s.settle(t1);
        assert_eq!(s.magnification(t1), 3.0);
        s.animate_to(s.target + OVER_MAGNIFICATION, t1);
        assert_eq!(s.magnification(t1 + Duration::from_millis(SCALE_MS)), 4.0);
    }
}
