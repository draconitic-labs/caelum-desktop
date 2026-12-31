//! Pointer buttons and hover for window management, following KWin's
//! defaults: on the title bar a left press activates and raises (a drag
//! moves, a double click maximizes), a right press opens the window
//! menu, the middle does nothing; a border press resizes (a double click
//! on a side maximizes horizontally, on the top or bottom vertically, on
//! a corner fully); decoration buttons act on release over the same
//! button (KDecoration) and do not activate, the maximize button's middle
//! and right clicks maximize vertically and horizontally; Meta+left drag
//! moves, Meta+right drag resizes (by the ninth of the window under the
//! pointer), Meta+middle raises or lowers. Also the kill mode's click.

use caelum_config::TitleButton;
use smithay::backend::input::ButtonState;
use smithay::desktop::Window;
use smithay::input::pointer::{CursorIcon, GrabStartData};
use smithay::utils::{Logical, Point, Serial};

use super::grabs::{Kind, edge_cursor};
use super::states::MaximizeOp;
use crate::input::{BTN_LEFT, Under};
use crate::shell::decoration::{self, Part};
use crate::state::State;

pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
/// KDE's default double-click interval (ms).
const DOUBLE_CLICK_MS: u32 = 400;

/// The mouse buttons a decoration button answers (KDecoration's
/// `acceptedButtons`).
fn accepts(b: TitleButton, button: u32) -> bool {
    match b {
        TitleButton::Menu => matches!(button, BTN_LEFT | BTN_RIGHT),
        TitleButton::Maximize => matches!(button, BTN_LEFT | BTN_MIDDLE | BTN_RIGHT),
        _ => button == BTN_LEFT,
    }
}

impl State {
    /// Hook at the top of `on_button`. Returns true when the WM kept the
    /// event from clients (the core then does nothing more with it).
    pub fn wm_on_button(
        &mut self,
        button: u32,
        state: ButtonState,
        serial: Serial,
        time: u32,
    ) -> bool {
        let pointer = self.pointer.clone();
        let pos = pointer.current_location();
        if state == ButtonState::Released {
            if self.wm.swallowed == Some(button) {
                self.wm.swallowed = None;
                self.wm_overview_release(pos);
                return true;
            }
            if let Some((w, b)) = self.wm.pressed.take() {
                self.wm_redraw_window(&w);
                let over = matches!(&self.wm.hover,
                    Some((hw, Part::Button(hb))) if *hw == w && *hb == b);
                if over && accepts(b, button) {
                    self.wm_title_button(&w, b, button);
                }
            }
            return false;
        }
        // Meta+click is not a Meta tap (kglobalacceld `pointerPressed`).
        self.wm.keys.cancel_tap();
        // While locked clicks go to the lock surface only.
        if pointer.is_grabbed() || self.is_locked() {
            return false;
        }
        if self.wm.overview.is_some() {
            self.wm.swallowed = Some(button);
            self.wm_overview_click(pos, button);
            return true;
        }
        if self.wm_switcher_click(pos) {
            self.wm.swallowed = Some(button);
            return true;
        }
        if self.wm.kill_mode {
            self.wm_end_kill();
            self.wm.swallowed = Some(button);
            if button == BTN_LEFT
                && let (Under::Window(w) | Under::Titlebar(w, _), _) = self.under(pos)
                && let Err(e) = self.wm_kill(&w)
            {
                tracing::info!("kill window: {e}");
            }
            return true;
        }
        let (under, _) = self.under(pos);
        let start = GrabStartData {
            focus: None,
            button,
            location: pos,
        };
        let meta = self
            .seat
            .get_keyboard()
            .is_some_and(|k| k.modifier_state().logo);
        if meta && let Under::Window(w) | Under::Titlebar(w, _) = &under {
            match button {
                BTN_LEFT | BTN_RIGHT => {
                    let kind = if button == BTN_LEFT {
                        Kind::Move
                    } else {
                        Kind::Resize(self.wm_resize_edges_at(w, pos))
                    };
                    self.wm_begin_grab(w, kind, start, serial, true);
                    if self.wm.grab.is_none() {
                        // Not movable or resizable: the click is still the WM's.
                        self.wm.swallowed = Some(button);
                    }
                    return true;
                }
                BTN_MIDDLE => {
                    self.wm.swallowed = Some(button);
                    self.wm_raise_or_lower(w);
                    return true;
                }
                _ => {}
            }
        }
        self.wm_click_raise(&under, button);
        let Under::Titlebar(w, part) = under else {
            return false;
        };
        match (part, button) {
            (Part::Button(b), _) if accepts(b, button) => {
                self.wm.pressed = Some((w.clone(), b));
                self.wm_redraw_window(&w);
            }
            (Part::Title | Part::Resize(_), BTN_RIGHT) => {
                if self.active_window.as_ref() == Some(&w) {
                    self.wm_raise(&w);
                }
                self.wm_show_window_menu(&w, pos.to_i32_round());
            }
            (Part::Title | Part::Resize(_), BTN_LEFT) => {
                let double = self
                    .wm
                    .last_click
                    .take()
                    .is_some_and(|(lw, t)| lw == w && time.wrapping_sub(t) <= DOUBLE_CLICK_MS);
                if double {
                    // KWin's decoration double click, by the section under
                    // the second press: the title bar maximizes; with
                    // `DoubleClickBorderToMaximize` (default on) a side
                    // maximizes horizontally, the top or bottom vertically,
                    // a corner fully. The click is the decoration's.
                    let op = match part {
                        Part::Resize(e) if (e.left || e.right) && !(e.top || e.bottom) => {
                            MaximizeOp::Horizontal
                        }
                        Part::Resize(e) if (e.top || e.bottom) && !(e.left || e.right) => {
                            MaximizeOp::Vertical
                        }
                        _ => MaximizeOp::Full,
                    };
                    self.wm_maximize_op(&w, op);
                    self.wm.swallowed = Some(button);
                    return true;
                }
                // The decoration's double-click wait starts at either press.
                self.wm.last_click = Some((w.clone(), time));
                self.focus_window(&w, serial);
                let kind = match part {
                    Part::Resize(edges) => Kind::Resize(edges),
                    _ => Kind::Move,
                };
                self.wm_begin_grab(&w, kind, start, serial, false);
            }
            _ => {}
        }
        false
    }

    /// Hook in `pointer_motion_to`: the decoration part under the pointer
    /// (for hover looks) and the cursor over decorations.
    pub fn wm_hover(&mut self, under: &Under, pos: Point<f64, Logical>) {
        self.wm_switcher_hover(pos);
        if self.wm.overview.is_some() {
            self.wm_overview_hover(pos);
        }
        self.wm_hover_part(under);
    }

    /// [`State::wm_hover`]'s decoration part, which a pointer that stands
    /// still updates too (`State::pointer_refresh`); the switcher and the
    /// overview choose only where the pointer is moved.
    pub fn wm_hover_part(&mut self, under: &Under) {
        if self.wm.overview.is_some() || self.wm.grab.is_some() || self.wm.kill_mode {
            return;
        }
        let new = match under {
            Under::Titlebar(w, p) => Some((w.clone(), *p)),
            _ => None,
        };
        if new != self.wm.hover {
            let old = std::mem::replace(&mut self.wm.hover, new.clone());
            for (w, p) in [old, new].into_iter().flatten() {
                if matches!(p, Part::Button(_)) {
                    self.wm_redraw_window(&w);
                }
            }
        }
        match under {
            Under::Titlebar(_, Part::Resize(e)) => self.wm_set_cursor(edge_cursor(*e)),
            Under::Titlebar(..) | Under::Nothing => self.wm_set_cursor(CursorIcon::Default),
            _ => {}
        }
    }

    /// A decoration button was clicked with `button`.
    fn wm_title_button(&mut self, w: &Window, b: TitleButton, button: u32) {
        match b {
            TitleButton::Close => self.wm_close(w),
            TitleButton::Minimize => self.wm_set_minimized(w, true),
            // KWin's `MaximizeButton*ClickCommand` defaults: left full,
            // middle vertical only, right horizontal only.
            TitleButton::Maximize => {
                let op = match button {
                    BTN_MIDDLE => MaximizeOp::Vertical,
                    BTN_RIGHT => MaximizeOp::Horizontal,
                    _ => MaximizeOp::Full,
                };
                self.wm_maximize_op(w, op);
            }
            TitleButton::KeepAbove => self.wm_keep_op(w, true),
            TitleButton::KeepBelow => self.wm_keep_op(w, false),
            TitleButton::ExcludeFromCapture => self.wm_toggle_exclude_from_capture(w),
            TitleButton::OnAllDesktops => self.wm_toggle_on_all_desktops(w),
            TitleButton::Menu => {
                // Below the button, as KWin shows it for the menu button.
                let frame = self.wm_frame(w);
                let at = decoration::button_rect(&self.config, w, b)
                    .map(|r| frame.loc + Point::from((r.loc.x, r.loc.y + r.size.h)))
                    .unwrap_or(frame.loc);
                self.wm_show_window_menu(w, at);
            }
        }
        self.wm_redraw_window(w);
    }

    /// KWin's "toggle raise and lower": lowers the topmost window, raises
    /// any other.
    fn wm_raise_or_lower(&mut self, w: &Window) {
        let top = self
            .wm
            .stack
            .iter()
            .rev()
            .find(|x| self.wm_is_shown(x))
            .cloned();
        if top.as_ref() != Some(w) {
            self.wm_raise(w);
            return;
        }
        self.wm_lower(w);
    }

    /// Redraws the outputs `w` is on.
    pub fn wm_redraw_window(&mut self, w: &Window) {
        for o in self.space.outputs_for_element(w) {
            self.queue_redraw(&o);
        }
    }
}
