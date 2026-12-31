//! Backends: what drives the outputs and owns the renderer.
//!
//! - `headless`: offscreen on a GPU render node (GBM + EGL + GLES), virtual
//!   vblanks; for automated tests and the NVIDIA GBM/EGL path.
//! - `winit`: a window in another session, for manual checks.
//! - `udev`: DRM/KMS, libinput and libseat, for the real session.
//!
//! Everything backend-specific stays behind [`Backend`]; the rest of the
//! compositor sees a `GlesRenderer`, outputs and `schedule_frame`.

pub mod edid;
pub mod fence;
pub mod gamma;
pub mod gpu;
pub mod headless;
pub mod input_devices;
pub mod kms;
pub mod modeset;
pub mod multigpu;
pub mod shaders;
pub mod udev;
pub mod vkcopy;
pub mod winit;

use std::time::Instant;

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::drm::{DrmNode, NodeType};
use smithay::backend::egl::EGLContext;
use smithay::backend::renderer::gles::{Capability, GlesError, GlesRenderer};
use smithay::backend::renderer::utils::{import_surface, with_renderer_surface_state};
use smithay::backend::renderer::{ImportDma, ImportMemWl, Renderer};
use smithay::delegate_dmabuf;
use smithay::output::Output;
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::with_states;
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::shm::ShmState;

use crate::state::State;
use crate::{Args, BackendKind};

/// The renderer for `context`, without per-texture GL fences.
///
/// Smithay makes one fence for every textured draw and upload, for textures
/// shared between GL contexts. Caelum has one context per process and never
/// shares it, and GL orders the commands of one context by itself. NVIDIA's
/// driver (seen on 620.85.02) keeps 16 bytes for every fence ever made,
/// deleted or not, which added up to gigabytes a day. `ExportFence` (one
/// fence per frame, for KMS and clients) stays.
///
/// # Safety
///
/// `context` must be current on no other thread, and must not be shared
/// (`EGLContext::new_shared`).
pub unsafe fn gles_renderer(context: EGLContext) -> Result<GlesRenderer, GlesError> {
    // SAFETY: passed on to the caller.
    unsafe {
        let mut caps = GlesRenderer::supported_capabilities(&context)?;
        caps.retain(|c| *c != Capability::Fencing);
        GlesRenderer::with_capabilities(context, caps)
    }
}

pub enum Imp {
    Headless(Box<headless::Headless>),
    Winit(Box<winit::Winit>),
    Udev(Box<udev::Udev>),
}

pub struct Backend {
    pub imp: Imp,
    pub dmabuf_state: DmabufState,
    dmabuf_global: Option<DmabufGlobal>,
}

impl Backend {
    pub fn new(
        kind: BackendKind,
        args: &Args,
        config: &caelum_config::Config,
        handle: &LoopHandle<'static, State>,
    ) -> Result<Backend, String> {
        let imp = match kind {
            BackendKind::Headless => Imp::Headless(Box::new(headless::Headless::new(
                args.render_node.as_deref(),
                config,
            )?)),
            BackendKind::Winit => Imp::Winit(Box::new(winit::Winit::new()?)),
            BackendKind::Udev => Imp::Udev(Box::new(
                udev::Udev::new(config, handle).map_err(|e| format!("udev backend: {e}"))?,
            )),
        };
        Ok(Backend {
            imp,
            dmabuf_state: DmabufState::new(),
            dmabuf_global: None,
        })
    }

    pub fn seat_name(&self) -> String {
        match &self.imp {
            Imp::Udev(u) => u.seat_name(),
            _ => "seat0".to_owned(),
        }
    }

    pub fn renderer(&mut self) -> &mut GlesRenderer {
        match &mut self.imp {
            Imp::Headless(h) => &mut h.renderer,
            Imp::Winit(w) => w.backend.renderer(),
            Imp::Udev(u) => &mut u.renderer,
        }
    }

    /// Gives the GPU the picture `surface` just committed now, not in the
    /// frame that shows it: that frame starts as late as it can, and a
    /// window drawn in shared memory may take a millisecond to copy.
    pub fn import_early(&mut self, surface: &WlSurface) {
        let renderer = self.renderer();
        let context = renderer.context_id();
        let new = with_renderer_surface_state(surface, |s| {
            s.buffer().is_some() && s.texture(context).is_none()
        });
        if new != Some(true) {
            return;
        }
        // An error comes up again in the frame, which reports it.
        let imported = with_states(surface, |states| import_surface(renderer, states)).is_ok();
        if imported {
            // The copy starts with the flush.
            let _ = renderer.with_context(|gl| unsafe { gl.Flush() });
        }
    }

    /// The render node clients should allocate on (dmabuf feedback).
    fn render_node(&mut self) -> Option<DrmNode> {
        match &mut self.imp {
            Imp::Headless(h) => Some(h.node),
            Imp::Winit(w) => w.render_node(),
            Imp::Udev(u) => Some(u.render_node),
        }
    }

    /// Advertises the renderer's shm and dmabuf formats.
    pub fn init_globals(&mut self, dh: &DisplayHandle, shm: &mut ShmState) {
        shm.update_formats(self.renderer().shm_formats());
        let formats = self.renderer().dmabuf_formats();
        let global = match self.render_node() {
            // No GPU for clients to allocate on: they draw into shm.
            Some(node) if node.ty() != NodeType::Render => return,
            Some(node) => {
                match DmabufFeedbackBuilder::new(node.dev_id(), formats.clone()).build() {
                    Ok(feedback) => self
                        .dmabuf_state
                        .create_global_with_default_feedback::<State>(dh, &feedback),
                    Err(e) => {
                        tracing::warn!("dmabuf feedback: {e}; offering linux-dmabuf v3");
                        self.dmabuf_state.create_global::<State>(dh, formats)
                    }
                }
            }
            None => self.dmabuf_state.create_global::<State>(dh, formats),
        };
        self.dmabuf_global = Some(global);
    }

    /// DPMS: blanks `output` or lights it again. Headless and winit have
    /// nothing to switch; `State::set_output_power` stops their frames.
    pub fn set_power(&mut self, output: &Output, on: bool) {
        if let Imp::Udev(u) = &mut self.imp {
            u.set_power(output, on);
        }
    }

    /// Whether outputs take custom modes: DRM ones (made of the timings)
    /// and headless ones (any size).
    pub fn custom_modes(&self) -> bool {
        matches!(self.imp, Imp::Udev(_) | Imp::Headless(_))
    }

    /// Switches `output` to `mode` (output management). Winit outputs keep
    /// the size of their window.
    pub fn set_output_mode(
        &mut self,
        output: &Output,
        mode: smithay::output::Mode,
    ) -> Result<(), String> {
        match &mut self.imp {
            Imp::Udev(u) => u.set_mode(output, mode),
            Imp::Headless(h) => h.set_mode(output, mode),
            _ if output.current_mode() == Some(mode) => Ok(()),
            _ => Err("this backend's outputs keep their mode".into()),
        }
    }

    /// Applies a VRR policy to `output` now; returns whether VRR is on.
    pub fn set_output_vrr(
        &mut self,
        output: &Output,
        vrr: caelum_config::Vrr,
    ) -> Result<bool, String> {
        match &mut self.imp {
            Imp::Udev(u) => u.set_vrr(output, vrr),
            _ if vrr == caelum_config::Vrr::On => Err("no variable refresh on this backend".into()),
            _ => Ok(false),
        }
    }

    /// Entries per ramp of `output`'s gamma table; 0 when it has none
    /// (winit, a CRTC without `GAMMA_LUT`).
    pub fn gamma_size(&self, output: &Output) -> u32 {
        match &self.imp {
            Imp::Udev(u) => u.gamma_size(output),
            Imp::Headless(h) => h.gamma_size(output),
            Imp::Winit(_) => 0,
        }
    }

    /// Sets `output`'s gamma table (`None`: the display's own). Returns
    /// whether it changed; the backend commits it at the output's next
    /// frame start (`backend/gamma.rs`).
    pub fn set_gamma(&mut self, output: &Output, table: Option<gamma::Table>) -> bool {
        match &mut self.imp {
            Imp::Udev(u) => u.set_gamma(output, table),
            Imp::Headless(h) => h.set_gamma(output, table),
            Imp::Winit(_) => false,
        }
    }

    /// The next frame of `output` repaints everything (udev: the swapchain
    /// forgets its buffers' ages; the other backends use the output's
    /// damage tracker, which the caller replaces).
    pub fn reset_damage(&mut self, output: &Output) {
        if let Imp::Udev(u) = &mut self.imp {
            u.reset_damage(output);
        }
    }

    /// 10 bits per channel on `output` (`deep`) or 8 (udev only).
    pub fn set_deep(&mut self, output: &Output, deep: bool) {
        if let Imp::Udev(u) = &mut self.imp {
            u.set_deep(output, deep);
        }
    }

    /// Keyboard LEDs (Caps/Num/Scroll Lock) follow the seat's state.
    pub fn update_leds(&mut self, leds: smithay::input::keyboard::LedState) {
        if let Imp::Udev(u) = &mut self.imp {
            u.update_leds(leds);
        }
    }

    /// Applies a reloaded config to what the backend configures itself
    /// (input devices, VRR policy).
    /// The libinput devices, for `caelum-kwin` (none without a seat).
    pub fn input_devices(&self) -> Vec<crate::kwin::devices::InputDevice> {
        match &self.imp {
            Imp::Udev(u) => u.input_devices(),
            _ => Vec::new(),
        }
    }

    pub fn config_reloaded(&mut self, config: &caelum_config::Config) {
        if let Imp::Udev(u) = &mut self.imp {
            u.config_reloaded(config);
        }
    }

    /// Ctrl+Alt+F`n` (only a real session has VTs).
    pub fn change_vt(&mut self, vt: i32) {
        if let Imp::Udev(u) = &mut self.imp {
            u.change_vt(vt);
        }
    }

    /// Asks for a frame of `output` at `deadline` (headless, udev) or at the
    /// host's next frame (winit). Returns the timer, if there is one.
    pub fn schedule_frame(
        &mut self,
        handle: &LoopHandle<'static, State>,
        output: &Output,
        deadline: Instant,
    ) -> Option<RegistrationToken> {
        match &mut self.imp {
            Imp::Headless(_) => headless::schedule_frame(handle, output, deadline),
            Imp::Winit(w) => {
                w.backend.window().request_redraw();
                None
            }
            Imp::Udev(_) => udev::schedule_frame(handle, output, deadline),
        }
    }

    /// Whether every frame that is queued soon starts and ends: not while
    /// switched to another VT, and in a window only while its host wants
    /// frames.
    pub fn frames_run(&self) -> bool {
        match &self.imp {
            Imp::Headless(_) => true,
            Imp::Winit(_) => false,
            Imp::Udev(u) => u.is_active(),
        }
    }

    /// Whether frames of `output` can tear: the DRM driver flips without
    /// waiting for vblank; headless shows frames when they are composed;
    /// winit draws into another compositor's window.
    pub fn can_tear(&self, output: &Output) -> bool {
        match &self.imp {
            Imp::Headless(_) => true,
            Imp::Winit(_) => false,
            Imp::Udev(u) => u.can_tear(output),
        }
    }
}

/// The frame in flight on `output` has not ended for `ms` ms, `looks` checks
/// of the watchdog (`watchdog.rs`): gives it up, so another can start.
/// `false` to wait longer.
pub fn flip_lost(state: &mut State, output: &Output, ms: u64, looks: u32) -> bool {
    if matches!(state.backend.imp, Imp::Udev(_)) {
        return udev::flip_lost(state, output, ms, looks);
    }
    tracing::error!(output = output.name(), ms, "frozen: a frame never ended");
    true
}

/// Turns `output` off in the backend: its CRTC goes dark (udev) or its
/// swapchain goes (headless); `State::output_turn_off` does the rest.
pub fn output_off(state: &mut State, output: &Output) {
    match &mut state.backend.imp {
        Imp::Udev(u) => u.output_off(output),
        Imp::Headless(h) => h.output_off(output),
        Imp::Winit(_) => {}
    }
}

/// Lights the turned-off output `name` again (`State::output_turn_on`).
pub fn output_on(state: &mut State, name: &str) -> Result<Output, String> {
    match &state.backend.imp {
        Imp::Udev(_) => udev::light_named(state, name),
        Imp::Headless(_) => headless::light_named(state, name),
        Imp::Winit(_) => Err("the winit backend has one output".into()),
    }
}

/// Creates the backend's outputs and event sources.
pub fn init_outputs(state: &mut State) -> Result<(), String> {
    match &state.backend.imp {
        Imp::Headless(_) => headless::init_outputs(state),
        Imp::Winit(_) => winit::init_outputs(state),
        Imp::Udev(_) => udev::init_outputs(state),
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.backend.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        crate::stats::part("a new client buffer");
        if self.backend.renderer().import_dmabuf(&dmabuf, None).is_ok() {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}
delegate_dmabuf!(State);
