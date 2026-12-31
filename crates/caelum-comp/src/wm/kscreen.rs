//! KWin's `kscreen` effect (`plugins/kscreen/kscreen.cpp`): before DPMS
//! turns the screens off they fade to black, and when they come back they
//! fade in.
//!
//! KWin multiplies every window's brightness by `k` in linear light (the
//! sRGB output's gamma 2.2). On opaque pixels that is the same as one black
//! quad over the output with alpha `1 − k^(1/2.2)` (M10), so the fade is
//! one solid element under the cursor instead of a tint on every window.

use std::cell::RefCell;
use std::time::Duration;

use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point, Rectangle, Scale};

use super::fx::{Curve, Timeline};
use crate::render::{CaelumElement, Scene};
use crate::state::State;

// The time is `workspace.cpp` `requestDpmsState`'s: `[Effect-Kscreen]
// Duration` (`effects.kscreen.duration_ms`, default 250), in plain
// milliseconds, not scaled by the animation speed. With Plasma's
// `kscreenEnabled` off the screens blank and light at once.

/// The fade on every output (KWin keeps one per screen; all start
/// together).
pub struct ScreenFade {
    pub timeline: Timeline,
    /// Fading out (towards the blank) rather than in.
    pub out: bool,
    /// Which fade-out a blank timer belongs to.
    generation: u64,
    bufs: RefCell<Vec<(String, SolidColorBuffer)>>,
}

impl ScreenFade {
    /// KWin's brightness factor now: `1 − t` fading out, `t` fading in.
    pub fn brightness(&self) -> f64 {
        let t = self.timeline.value();
        if self.out { 1.0 - t } else { t }
    }

    /// Whether the fade still changes (the output draws again).
    pub fn moving(&self) -> bool {
        !self.timeline.done()
    }
}

/// M10: the alpha of a black quad that darkens opaque pixels as brightness
/// `k` does in gamma 2.2 light: `(1 − a)·x = (k·x^2.2)^(1/2.2)`.
pub fn overlay_alpha(k: f64) -> f32 {
    (1.0 - k.clamp(0.0, 1.0).powf(1.0 / 2.2)) as f32
}

/// The fade's black quad over `output` (pushed under the cursor and over
/// everything else, the lock screen included).
pub fn push_elements(
    scene: &Scene,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let Some(fade) = &scene.wm.fx.screen else {
        return;
    };
    let alpha = overlay_alpha(fade.brightness());
    if alpha <= 0.0 {
        return;
    }
    let mut bufs = fade.bufs.borrow_mut();
    let name = output.name();
    let i = match bufs.iter().position(|(n, _)| *n == name) {
        Some(i) => i,
        None => {
            let buf = SolidColorBuffer::new(out_geo.size, Color32F::new(0.0, 0.0, 0.0, 1.0));
            bufs.push((name, buf));
            bufs.len() - 1
        }
    };
    let buf = &mut bufs[i].1;
    buf.update(out_geo.size, Color32F::new(0.0, 0.0, 0.0, 1.0));
    out.push(CaelumElement::from(SolidColorRenderElement::from_buffer(
        buf,
        Point::from((0, 0)),
        scale,
        alpha,
        Kind::Unspecified,
    )));
}

impl State {
    /// DPMS off was asked for (`AboutToTurnOff`): fade out, then blank.
    /// False when there is nothing to fade on (the caller blanks at once).
    pub fn fx_screens_fade_out(&mut self) -> bool {
        let fx = &self.config.effects.kscreen;
        if self.outputs.is_empty() || !fx.enabled {
            return false;
        }
        let ms = fx.duration_ms;
        let generation = self.wm.fx.screen.as_ref().map_or(0, |f| f.generation + 1);
        self.wm.fx.screen = Some(ScreenFade {
            timeline: Timeline::new(ms, Curve::Linear),
            out: true,
            generation,
            bufs: RefCell::default(),
        });
        let timer = Timer::from_duration(Duration::from_millis(ms as u64));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            let current = state
                .wm
                .fx
                .screen
                .as_ref()
                .is_some_and(|f| f.out && f.generation == generation);
            if current && state.protocols.idle.screens_off {
                state.set_outputs_power(false);
            }
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("screen fade timer: {e}");
            self.wm.fx.screen = None;
            return false;
        }
        self.queue_redraw_all();
        true
    }

    /// DPMS on: the screens light and fade in from black (KWin resets the
    /// time line, so a fade-out cut short starts the fade-in from black).
    pub fn fx_screens_fade_in(&mut self) {
        let fx = &self.config.effects.kscreen;
        if !fx.enabled {
            self.wm.fx.screen = None;
            return;
        }
        let ms = fx.duration_ms;
        let generation = self.wm.fx.screen.as_ref().map_or(0, |f| f.generation + 1);
        self.wm.fx.screen = Some(ScreenFade {
            timeline: Timeline::new(ms, Curve::Linear),
            out: false,
            generation,
            bufs: RefCell::default(),
        });
        self.queue_redraw_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_matches_linear_brightness() {
        // (1 − a)·x equals (k·x^2.2)^(1/2.2) for opaque x.
        for k in [0.0, 0.1, 0.25, 0.5, 0.9, 1.0] {
            let a = overlay_alpha(k) as f64;
            for x in [0.0, 0.2, 0.5, 1.0] {
                let kwin = (k * f64::powf(x, 2.2)).powf(1.0 / 2.2);
                assert!(((1.0 - a) * x - kwin).abs() < 1e-6, "k {k} x {x}");
            }
        }
        assert_eq!(overlay_alpha(1.0), 0.0);
        assert_eq!(overlay_alpha(0.0), 1.0);
    }
}
