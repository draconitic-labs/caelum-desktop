//! Winit backend: Caelum in a window of another session, for manual
//! checks. One output, sized to the window; input comes from the window.
//!
//! Run it inside a headless sway to keep it off the desktop.

use smithay::backend::drm::DrmNode;
use std::time::Instant;

use smithay::backend::egl::EGLDevice;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::winit::{self, WinitEvent, WinitGraphicsBackend};
use smithay::output::Mode;
use smithay::reexports::winit::dpi::LogicalSize;
use smithay::reexports::winit::window::Window as WinitWindow;
use smithay::utils::Transform;

use crate::backend::Imp;
use crate::output::FrameEnd;
use crate::render::{clear_color, output_elements, post_render};
use crate::state::State;

pub struct Winit {
    pub backend: WinitGraphicsBackend<GlesRenderer>,
    events: Option<winit::WinitEventLoop>,
    /// Frames to draw in full (after a resize the buffer ages are void).
    full_redraw: u8,
}

const REFRESH_MHZ: i32 = 60_000;

impl Winit {
    pub fn new() -> Result<Winit, String> {
        let attrs = WinitWindow::default_attributes()
            .with_title("Caelum (nested)")
            .with_inner_size(LogicalSize::new(1280.0, 800.0))
            .with_visible(true);
        let (backend, events) = winit::init_from_attributes::<GlesRenderer>(attrs)
            .map_err(|e| format!("winit: {e}"))?;
        Ok(Winit {
            backend,
            events: Some(events),
            full_redraw: 0,
        })
    }

    pub fn render_node(&mut self) -> Option<DrmNode> {
        EGLDevice::device_for_display(self.backend.renderer().egl_context().display())
            .ok()?
            .try_get_render_node()
            .ok()?
    }
}

pub fn init_outputs(state: &mut State) -> Result<(), String> {
    let (size, events) = match &mut state.backend.imp {
        Imp::Winit(w) => (
            w.backend.window_size(),
            w.events.take().ok_or("winit already started")?,
        ),
        _ => return Err("not a winit backend".into()),
    };
    let mode = Mode {
        size,
        refresh: REFRESH_MHZ,
    };
    // GL draws bottom-up into the window; the output transform flips it.
    let physical =
        crate::output::physical("Caelum", "Winit", None, smithay::output::Subpixel::Unknown);
    let output = state.add_output("winit", physical, mode, Some(Transform::Flipped180));
    state
        .loop_handle
        .insert_source(events, move |event, _, state| match event {
            WinitEvent::Resized { size, .. } => {
                if let Imp::Winit(w) = &mut state.backend.imp {
                    w.full_redraw = 4;
                }
                state.set_output_mode(
                    &output,
                    Mode {
                        size,
                        refresh: REFRESH_MHZ,
                    },
                );
            }
            WinitEvent::Input(event) => state.process_input_event(event),
            WinitEvent::Redraw => render(state, &output),
            WinitEvent::CloseRequested => state.loop_signal.stop(),
            WinitEvent::Focus(_) => {}
        })
        .map_err(|e| format!("winit source: {e}"))?;
    Ok(())
}

fn render(state: &mut State, output: &smithay::output::Output) {
    // `None` for a redraw the host asked for (expose, resize): drawn all the same.
    let plan = state.begin_frame(output);
    let started = Instant::now();
    let clear = clear_color(&state.config);
    let result = compose(state, output, clear);
    let took = started.elapsed();
    let mut end = FrameEnd::Nothing;
    if let Some((states, damaged)) = &result {
        post_render(state, output, states);
        state.protocols_frame_rendered(output, states);
        if *damaged {
            state.protocols_frame_presented(output, states, None);
            end = FrameEnd::Shown { vblank: None };
        }
    }
    if plan.is_some() {
        state.end_frame(output, took, end);
    }
}

/// Draws `output` into the window: the element states and whether
/// anything was damaged (and so submitted).
fn compose(
    state: &mut State,
    output: &smithay::output::Output,
    clear: Color32F,
) -> Option<(RenderElementStates, bool)> {
    let parts = state.scene_parts();
    let Imp::Winit(w) = &mut parts.backend.imp else {
        return None;
    };
    let o = parts.outputs.iter_mut().find(|o| &o.output == output)?;
    let elements = output_elements(
        w.backend.renderer(),
        &parts.scene,
        parts.cursor,
        output,
        true,
    );
    let color = &parts.scene.protocols.color;
    let elements = crate::protocols::blur::manage(
        w.backend.renderer(),
        &parts.scene,
        output,
        Some(output),
        elements,
        clear,
    );
    // The nested pointer is not counted apart: it turns along.
    let elements = crate::wm::turn::manage(
        w.backend.renderer(),
        &parts.scene,
        output,
        elements,
        0,
        clear,
    );
    let clear = color.clear_color(Some(output), clear);
    w.full_redraw = w.full_redraw.saturating_sub(1);
    let age = if w.full_redraw > 0 {
        0
    } else {
        w.backend.buffer_age().unwrap_or(0)
    };
    let res = match w.backend.bind() {
        Ok((renderer, mut fb)) => o
            .damage_tracker
            .render_output(renderer, &mut fb, age, &elements, clear)
            .map(|r| (r.damage.cloned(), r.states)),
        Err(e) => {
            tracing::warn!("winit bind: {e}");
            return None;
        }
    };
    match res {
        Ok((damage, states)) => {
            let damaged = damage.is_some();
            // The damage is in the output's layout; the window's buffer
            // matches it only upright (the flip is `submit`'s). Turned, the
            // whole buffer goes.
            let upright = output.current_transform() == Transform::Flipped180;
            if let Some(damage) = damage
                && let Err(e) = w.backend.submit(upright.then_some(&damage[..]))
            {
                tracing::warn!("winit submit: {e}");
            }
            w.backend.window().set_cursor_visible(false);
            Some((states, damaged))
        }
        Err(e) => {
            tracing::warn!("winit render: {e:?}");
            None
        }
    }
}
