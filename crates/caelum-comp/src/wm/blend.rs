//! KWin's `blendchanges` effect: when the look changes (Plasma's colour, desktop theme
//! and global theme settings call `org.kde.KWin.BlendChanges.start`), every
//! window that is not fullscreen shows its old frame for a moment, then
//! the new look fades in over it.
//!
//! Caelum's look changes when a config reload changes the theme; the old
//! frames, title bars included, are the maximize cross-fade's
//! [`super::fx::Previous`]. Panels, the desktop and the shell's overlays
//! (windows in KWin's stacking order, layer surfaces here) keep their old
//! look as a snapshot too ([`super::fx::Fx::held_layers`]).

use std::time::Duration;

use smithay::desktop::layer_map_for_output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Rectangle, Scale};
use smithay::wayland::seat::WaylandFocus;

use super::WmData;
use super::fx::{Anim, Attr, Curve, Key, Previous, Tag, Timeline, snapshot};
use crate::shell::decoration;
use crate::state::State;

/// `start(delay)`: the settings modules pass 300 ms.
const DELAY_MS: u64 = 300;
/// `animationTime(400ms)`, InOutCubic.
const BLEND_MS: u32 = 400;

impl State {
    /// Hook (`reload_config`, before the new theme applies): `start`,
    /// while Plasma has `blendchanges` on (`on`: the new settings' flag).
    pub fn fx_blend_changes(&mut self, on: bool) {
        if self.fx_held() || self.wm.fx.blending || !on {
            return;
        }
        let Some(ctx) = self.wm.fx.context() else {
            return;
        };
        let mut any = false;
        for w in self.wm.stack.clone() {
            if WmData::get(&w).fullscreen.get() || !self.wm_is_shown(&w) {
                continue;
            }
            let (Some((geo, frame)), Some(surface)) = (self.fx_frame(&w), w.wl_surface()) else {
                continue;
            };
            let root = geo.loc.to_f64() - w.geometry().loc.to_f64();
            let snap = snapshot(&surface, &ctx, root, frame).rounded(
                decoration::bottom_radius(&self.config, &w),
                decoration::top_rounded(&self.config, &w),
            );
            if snap.surfaces.is_empty() {
                continue;
            }
            // Clients draw their new look during the hold.
            let snap = snap.owned(self.backend.renderer());
            let scale = self
                .wm_output_of(&w)
                .map_or(1.0, |o| o.current_scale().fractional_scale());
            let active = self.active_window.as_ref() == Some(&w);
            let deco = decoration::pieces(&self.config, &self.wm, &w, Scale::from(scale), active);
            self.wm.fx.previous.retain(|p| p.window != w);
            self.wm.fx.previous.push(Previous {
                window: w.clone(),
                snap,
                waiting: false,
                deco,
                solids: Default::default(),
            });
            self.fx_blend_hold(Key::Window(w.clone()));
            any = true;
        }
        let mut layers = Vec::new();
        for o in self.space.outputs() {
            let Some(og) = self.space.output_geometry(o) else {
                continue;
            };
            let map = layer_map_for_output(o);
            for l in map.layers() {
                if let Some(g) = map.layer_geometry(l) {
                    let frame = Rectangle::new((og.loc + g.loc).to_f64(), g.size.to_f64());
                    layers.push((l.wl_surface().clone(), frame));
                }
            }
        }
        for (surface, frame) in layers {
            let snap = snapshot(&surface, &ctx, frame.loc, frame);
            if snap.surfaces.is_empty() {
                continue;
            }
            let snap = snap.owned(self.backend.renderer());
            self.wm.fx.held_layers.retain(|(s, _)| *s != surface);
            self.wm.fx.held_layers.push((surface.clone(), snap));
            self.fx_blend_hold(Key::Surface(surface));
            any = true;
        }
        if !any {
            return;
        }
        self.wm.fx.blending = true;
        let timer = Timer::from_duration(Duration::from_millis(DELAY_MS));
        let armed = self.loop_handle.insert_source(timer, |_, _, state| {
            state.fx_blend_start();
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("blend timer: {e}");
            self.fx_blend_start();
        }
        self.fx_started();
    }

    /// The cache alone until the delay is over (progress 0).
    fn fx_blend_hold(&mut self, key: Key) {
        self.wm.fx.cancel(&key, Tag::Blend);
        let mut hold = Anim::new(
            Tag::Blend,
            Attr::CrossFade,
            [0.0; 2],
            [0.0; 2],
            Timeline::new(1, Curve::Linear),
        );
        hold.keep = true;
        self.wm.fx.animate(key, vec![hold]);
    }

    /// The delay is over: the new look fades in.
    fn fx_blend_start(&mut self) {
        self.wm.fx.blending = false;
        let ms = self.fx_ms(BLEND_MS);
        for key in self.wm.fx.keys_with(Tag::Blend) {
            self.wm.fx.cancel(&key, Tag::Blend);
            let tl = Timeline::new(ms, Curve::InOutCubic);
            self.wm.fx.animate(
                key,
                vec![Anim::new(
                    Tag::Blend,
                    Attr::CrossFade,
                    [0.0; 2],
                    [1.0; 2],
                    tl,
                )],
            );
        }
        self.fx_started();
    }
}
