//! The window menu's "No Titlebar and Frame" and "Hide from Screenshots and
//! Screen Recordings" (KWin 6.8.4 `Window::setNoBorder`,
//! `XdgToplevelWindow::setDecorationPolicy`, `Window::setExcludeFromCapture`).

use caelum_config::DecorationPolicy;
use smithay::desktop::Window;

use super::WmData;
use crate::state::State;

impl State {
    /// KWin's `setDecorationPolicy`: the rules have the last word, and the
    /// frame keeps its place and size, so the client area takes or gives
    /// back the title bar's room. A Wayland client is told the decoration
    /// mode that goes with the policy, through xdg-decoration or KDE's
    /// protocol.
    pub fn wm_set_decoration(&mut self, w: &Window, policy: DecorationPolicy) {
        let policy = self.wm_rules_decoration(w, policy);
        let d = WmData::get(w);
        if d.decoration.get() == policy {
            return;
        }
        let frame = self.wm_frame(w);
        d.decoration.set(policy);
        if let Some(t) = w.toplevel() {
            self.kde_decoration_send(t.wl_surface());
        }
        if d.managed.get() {
            // Before the frame, whose client size depends on it.
            if let Some(t) = w.toplevel() {
                let mode = self.decoration_mode_for(t);
                t.with_pending_state(|s| s.decoration_mode = s.decoration_mode.and(Some(mode)));
            }
            self.wm_set_frame(w, frame, |_| {});
        }
        self.ipc_window_changed(w);
        self.queue_redraw_all();
        self.wm_action_prompt_check(w);
    }

    /// KWin's `NoBorderOp`: take the title bar and frame away, or give them
    /// back, unless a rule decides the decoration.
    pub fn wm_toggle_no_border(&mut self, w: &Window) {
        if self.wm_rules_decoration_forced(w) {
            return;
        }
        let policy = match WmData::get(w).decoration.get() {
            DecorationPolicy::None => DecorationPolicy::ClientPreference,
            _ => DecorationPolicy::None,
        };
        self.wm_set_decoration(w, policy);
    }

    /// Hook (`wm_map`, after the rules): a Wayland client is told the mode
    /// its window's decoration policy asks for, if it has another.
    pub fn wm_decoration_mapped(&mut self, w: &Window) {
        let Some(t) = w.toplevel() else {
            return;
        };
        self.kde_decoration_send(t.wl_surface());
        let mode = self.decoration_mode_for(t);
        let changed = t.with_pending_state(|s| {
            let changed = s.decoration_mode.is_some_and(|m| m != mode);
            if changed {
                s.decoration_mode = Some(mode);
            }
            changed
        });
        if changed && t.is_initial_configure_sent() {
            t.send_pending_configure();
        }
    }

    /// KWin's `setExcludeFromCapture`: the rules have the last word, and the
    /// window's transients follow it.
    pub fn wm_set_exclude_from_capture(&mut self, w: &Window, on: bool) {
        let on = self.wm_rules_exclude_from_capture(w, on);
        let d = WmData::get(w);
        if d.exclude_from_capture.get() == on {
            return;
        }
        d.exclude_from_capture.set(on);
        let transients: Vec<Window> = self
            .wm
            .stack
            .iter()
            .filter(|c| self.wm_parent(c).as_ref() == Some(w))
            .cloned()
            .collect();
        for c in transients {
            self.wm_set_exclude_from_capture(&c, on);
        }
        self.ipc_window_changed(w);
        self.queue_redraw_all();
    }

    /// KWin's `ExcludeFromCaptureOp`.
    pub fn wm_toggle_exclude_from_capture(&mut self, w: &Window) {
        let on = !WmData::get(w).exclude_from_capture.get();
        self.wm_set_exclude_from_capture(w, on);
    }

    /// Hook (`wm_map`, before the rules): a transient starts hidden from
    /// screenshots when its parent is (KWin's `setTransientFor`).
    pub fn wm_capture_inherited(&mut self, w: &Window) {
        let parent_hidden = self
            .wm_parent(w)
            .is_some_and(|p| WmData::get(&p).exclude_from_capture.get());
        if parent_hidden {
            WmData::get(w).exclude_from_capture.set(true);
        }
    }
}
