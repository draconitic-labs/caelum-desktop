//! Whether each output shows any of its background layer (the wallpaper),
//! taken from the frame's own occlusion result and sent to IPC subscribers
//! when it changes (`Event::BackgroundVisible`). A live wallpaper uses it to
//! animate exactly while some of it is on screen, whatever has focus.
//!
//! The damage tracker already computes each element's visible area (its
//! output rectangle minus the opaque regions above it) for every frame, so
//! this costs one sum over the background layer's surfaces per frame and
//! nothing between frames: when nothing changes on an output, neither can
//! the answer. Locking replaces every element with the lock surfaces, so
//! the background drops out of the states; an output turned off reports
//! false at once.
//!
//! A window's rounded corners (its title bar's and `wm::corners`) leave a
//! few pixels of the wallpaper showing beside them, even when windows and
//! panels cover the whole screen. That much alone counts as covered
//! ([`shows`]): the wallpaper holds its frame there instead of drawing a
//! whole screen for a handful of pixels.

use crate::state::State;
use caelum_ipc::Event;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::desktop::layer_map_for_output;
use smithay::output::Output;
use smithay::wayland::shell::wlr_layer::Layer;

/// Visible pixels of `output`'s background layer surfaces (subsurfaces
/// included) in the frame whose states these are.
pub fn background_area(output: &Output, states: &RenderElementStates) -> usize {
    let map = layer_map_for_output(output);
    let mut area = 0;
    for l in map.layers_on(Layer::Background) {
        l.with_surfaces(|surface, _| {
            area += states
                .element_render_state(surface)
                .map_or(0, |s| s.visible_area);
        });
    }
    area
}

/// Whether `area` visible pixels at `scale` are more wallpaper than the
/// corners of a few windows leave showing: over four windows' worth of
/// corner squares (side `decoration::RADIUS`, four to a window).
fn shows(area: usize, scale: f64) -> bool {
    let side = (f64::from(crate::shell::decoration::RADIUS) * scale).ceil();
    area as f64 > 4.0 * 4.0 * side * side
}

impl State {
    /// After a frame of `output` (from `render::post_render`).
    pub fn background_after_render(&mut self, output: &Output, states: &RenderElementStates) {
        let scale = output.current_scale().fractional_scale();
        let visible = self.output_powered(output) && shows(background_area(output, states), scale);
        self.background_set(output, visible);
    }

    /// Records the background's visibility on `output`; tells subscribers
    /// when it changed.
    pub fn background_set(&mut self, output: &Output, visible: bool) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        if o.background_visible == Some(visible) {
            return;
        }
        o.background_visible = Some(visible);
        self.ipc_broadcast(&Event::BackgroundVisible {
            output: output.name(),
            visible,
        });
    }

    /// The current state of every output that has drawn, for a new
    /// subscriber (after its snapshot).
    pub fn background_events(&self) -> Vec<Event> {
        self.outputs
            .iter()
            .filter_map(|o| {
                o.background_visible
                    .map(|visible| Event::BackgroundVisible {
                        output: o.output.name(),
                        visible,
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_alone_do_not_show_the_wallpaper() {
        assert!(!shows(0, 1.0));
        // One window's corner squares, and four windows' (a tiled screen).
        assert!(!shows(100, 1.0) && !shows(400, 1.0));
        assert!(!shows(4 * 4 * 8 * 8, 1.5));
        // A one pixel wide strip beside a window does show.
        assert!(shows(1034, 1.0) && shows(401, 1.0));
    }
}
