//! Tearing mode (async page flips), and which
//! window variable refresh follows.
//!
//! An output tears while its active window is fullscreen on it and that
//! window's surface tree asks for it (`wp_tearing_control_v1`, async
//! hint; Xwayland sets it for X11 clients presenting with
//! `PresentOptionAsync`), the config allows it (`windows.allow_tearing`,
//! imported from KWin's `AllowTearing`) and the backend
//! can flip without waiting for vblank. This is KWin's rule.
//!
//! While an output tears, the fullscreen window drives it: its commits
//! start a frame at once (T2), everything else (pointer motion, other
//! surfaces) is paced one period after the last frame start (T3), so a
//! 1000 Hz mouse costs at most one frame per refresh period. The DRM
//! backend asks Smithay's compositor for an async flip
//! (`FrameFlags::ALLOW_ASYNC_PAGE_FLIP`); headless shows the frame when it
//! is composed; winit (nested) never tears.

use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::seat::WaylandFocus;

use crate::shell::root_surface;
use crate::state::State;

impl State {
    /// The active window while it is on `output` and on top: no lock
    /// screen, no overview.
    fn active_on(&self, output: &Output) -> Option<&Window> {
        let w = self.active_window.as_ref()?;
        (!self.is_locked()
            && self.wm.overview.is_none()
            && self.space.outputs_for_element(w).contains(output))
        .then_some(w)
    }

    /// The window that drives `output` in tearing mode: the active window,
    /// fullscreen on `output` and on top (no lock screen, no overview),
    /// asking for async presentation.
    fn tearing_window(&self, output: &Output) -> Option<&Window> {
        self.active_on(output).filter(|w| {
            crate::wm::WmData::get(w).fullscreen.get()
                && crate::protocols::frame::tree_wants_async(w)
        })
    }

    /// Whether `output` wants variable refresh under the `auto` policy:
    /// its active window is fullscreen on it, Wayland or X11 alike (Proton,
    /// Wine and SDL games are X11 windows), unless an adaptive-sync window
    /// rule says otherwise. KWin's `wantsAdaptiveSync`:
    /// `rules()->checkAdaptiveSync(isFullScreen())` of the active window.
    pub fn adaptive_sync_wanted(&self, output: &Output) -> bool {
        self.active_on(output).is_some_and(|w| {
            let d = crate::wm::WmData::get(w);
            d.adaptive_sync.get().unwrap_or(d.fullscreen.get())
        })
    }

    /// Whether frames of `output` may tear now.
    pub fn tearing_wanted(&self, output: &Output) -> bool {
        self.config.windows.allow_tearing
            && self.backend.can_tear(output)
            && self.tearing_window(output).is_some()
    }

    /// At the start of a frame of `output`: decides whether it may tear and
    /// records that in its state and frame clock.
    pub fn update_tearing(&mut self, output: &Output) {
        let wanted = self.tearing_wanted(output);
        self.set_output_tearing(output, wanted);
    }

    /// At the start of a frame of `output`: records whether it wants
    /// variable refresh (the DRM backend applies it under `auto`).
    pub fn update_adaptive_sync(&mut self, output: &Output) {
        let wanted = self.adaptive_sync_wanted(output);
        let Some(o) = self.outputs.iter_mut().find(|o| &o.output == output) else {
            return;
        };
        if o.adaptive_sync == wanted {
            return;
        }
        o.adaptive_sync = wanted;
        let window = self.active_window.as_ref().map(crate::wm::app_id);
        tracing::debug!(output = output.name(), wanted, ?window, "adaptive sync");
    }

    /// After a commit of `surface` shown on `output`: a frame at once if
    /// the surface belongs to the window driving a tearing output, else a
    /// frame at the frame clock's time.
    pub fn queue_redraw_for_commit(&mut self, surface: &WlSurface, output: &Output) {
        let tearing = self
            .outputs
            .iter()
            .any(|o| &o.output == output && o.tearing);
        let driver = tearing
            && self
                .tearing_window(output)
                .is_some_and(|w| w.wl_surface().is_some_and(|s| *s == root_surface(surface)));
        if driver {
            self.queue_redraw_now(output);
        } else {
            self.queue_redraw(output);
        }
    }
}
