//! wlr-layer-shell: the panel, the desktop, popups and overlays of the
//! Caelum shell, on all four layers.
//!
//! Smithay's `LayerMap` arranges anchors, margins and exclusive zones; the
//! zones shrink the work area that placement uses and the IPC reports.
//! Keyboard interactivity: `exclusive` surfaces on the top and overlay
//! layers take the keyboard while mapped and keep it; `on_demand` surfaces
//! get it when clicked; `none` never.

use smithay::delegate_layer_shell;
use smithay::desktop::{LayerSurface, WindowSurfaceType, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, SERIAL_COUNTER};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::wlr_layer::{
    KeyboardInteractivity, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData,
    WlrLayerShellHandler, WlrLayerShellState,
};

use crate::seat::KeyboardFocusTarget;
use crate::state::State;

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.output_at(self.pointer.current_location()));
        let Some(output) = output else {
            tracing::warn!(namespace, "layer surface without any output; closing it");
            surface.send_close();
            return;
        };
        let layer = LayerSurface::new(surface, namespace);
        // KWin puts a new layer surface at the top of the raise order.
        self.wm_stamp_layer(&layer);
        let mut map = layer_map_for_output(&output);
        if let Err(e) = map.map_layer(&layer) {
            tracing::warn!("mapping layer surface: {e}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        // Its slide or fade out (`wm::effects`), while it is still mapped.
        self.fx_layer_closed(surface.wl_surface());
        let mut found = None;
        for o in &self.outputs {
            let mut map = layer_map_for_output(&o.output);
            let layer = map
                .layers()
                .find(|l| l.layer_surface() == &surface)
                .cloned();
            if let Some(layer) = layer {
                map.unmap_layer(&layer);
                found = Some(o.output.clone());
                break;
            }
        }
        if let Some(output) = found {
            self.queue_redraw(&output);
            self.check_work_areas();
        }
        self.restore_focus_after_layer(surface.wl_surface());
    }
}
delegate_layer_shell!(State);

/// Arranges the layer's output and sends the initial configure; takes or
/// releases keyboard focus as the surface's interactivity says.
pub fn handle_commit(state: &mut State, surface: &WlSurface) {
    let Some(output) = state.outputs.iter().map(|o| o.output.clone()).find(|o| {
        layer_map_for_output(o)
            .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .is_some()
    }) else {
        return;
    };
    let layer = {
        let mut map = layer_map_for_output(&output);
        map.arrange();
        map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .cloned()
    };
    let Some(layer) = layer else { return };
    let configured = with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .is_some_and(|d| d.lock().unwrap().initial_configure_sent)
    });
    if !configured {
        layer.layer_surface().send_configure();
    }
    state.check_work_areas();
    state.fx_layer_commit(surface);

    let wants_exclusive = matches!(layer.layer(), Layer::Top | Layer::Overlay)
        && layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
        && has_buffer(surface);
    let focused = state.seat.get_keyboard().and_then(|k| k.current_focus());
    let has_focus = matches!(&focused, Some(KeyboardFocusTarget::Layer(l)) if l == &layer);
    if wants_exclusive && !has_focus {
        let serial = SERIAL_COUNTER.next_serial();
        state.set_keyboard_focus(Some(layer.into()), serial);
    } else if has_focus && !layer.can_receive_keyboard_focus() {
        state.restore_focus_after_layer(surface);
    }
}

fn has_buffer(surface: &WlSurface) -> bool {
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
        s.buffer().is_some()
    })
    .unwrap_or(false)
}

impl State {
    /// A mapped top or overlay layer surface with exclusive keyboard
    /// interactivity (overlay wins), which keeps the keyboard while it exists.
    pub fn exclusive_layer(&self) -> Option<LayerSurface> {
        for layer in [Layer::Overlay, Layer::Top] {
            for o in &self.outputs {
                let map = layer_map_for_output(&o.output);
                let found = map
                    .layers_on(layer)
                    .rev()
                    .find(|l| {
                        l.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                            && has_buffer(l.wl_surface())
                    })
                    .cloned();
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }

    /// When a layer surface that had the keyboard goes away or gives it up,
    /// the keyboard returns to the active window.
    pub fn restore_focus_after_layer(&mut self, surface: &WlSurface) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let holds = match keyboard.current_focus() {
            Some(KeyboardFocusTarget::Layer(l)) => l.wl_surface() == surface || !l.alive(),
            None => true,
            _ => false,
        };
        if holds {
            let target = self.active_window.clone().map(KeyboardFocusTarget::from);
            let serial = SERIAL_COUNTER.next_serial();
            // Clear first so an exclusive layer that is going away is not chosen again.
            keyboard.set_focus(self, None, serial);
            self.set_keyboard_focus(target, serial);
        }
    }
}
