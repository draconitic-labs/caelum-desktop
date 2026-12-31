//! The compositor's window and session actions (shortcuts, IPC
//! `RunAction`, the shell's window menu through `WindowAction`).

use caelum_config::{Action, Direction, ZoomStep};
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::utils::{Logical, Point, Rectangle};

use super::states::MaximizeOp;
use super::tile::Quick;
use super::{Layout, WmData, app_id, close};
use crate::shell::window_id;
use crate::state::State;

impl State {
    /// Runs a compositor action the core does not handle itself.
    pub fn wm_run_action(&mut self, action: Action) -> Result<(), String> {
        use Action as A;
        match action {
            A::WalkWindows { reverse, same_app } => {
                let m = self
                    .seat
                    .get_keyboard()
                    .map(|k| k.modifier_state())
                    .unwrap_or_default();
                self.wm_walk_windows(reverse, same_app, (m.alt, m.logo, m.ctrl));
                if !(m.alt || m.logo || m.ctrl) {
                    // Nothing held (an IPC request): switch at once.
                    self.wm_switcher_close(true);
                }
                Ok(())
            }
            A::FocusDirection { direction } => {
                self.wm_focus_direction(direction);
                Ok(())
            }
            A::ActivateUrgent => self.wm_activate_urgent(),
            A::ActivateApp { app_id: id } => {
                let id = id.to_lowercase();
                let mut ws: Vec<Window> = self
                    .wm
                    .stack
                    .iter()
                    .filter(|w| app_id(w).to_lowercase() == id)
                    .cloned()
                    .collect();
                ws.sort_by_key(window_id);
                let w = ws.first().ok_or_else(|| format!("no {id} window"))?.clone();
                self.wm_activate(&w);
                Ok(())
            }
            A::ShowDesktop => {
                self.wm_show_desktop(None);
                Ok(())
            }
            A::Overview => {
                self.wm_toggle_overview();
                Ok(())
            }
            A::Grid => {
                self.wm_toggle_grid();
                Ok(())
            }
            A::PresentWindows { scope } => {
                self.wm_present_windows(scope);
                Ok(())
            }
            A::SwitchDesktop { index } => {
                self.wm_switch_desktop(index);
                Ok(())
            }
            A::SwitchDesktopRelative { direction } => {
                if let Some(i) = self.wm_desktop_in_direction(direction) {
                    self.wm_switch_desktop(i);
                }
                Ok(())
            }
            A::WindowToDesktopRelative { direction } => {
                self.wm_window_to_desktop_relative(direction)
            }
            A::MoveMouseToCenter => {
                let o = self
                    .output_at(self.pointer.current_location())
                    .ok_or("no output")?;
                let g = self.space.output_geometry(&o).ok_or("no output")?;
                self.wm_warp_pointer(center(g));
                Ok(())
            }
            A::MoveMouseToFocus => {
                let w = self.active_window.clone().ok_or("no active window")?;
                let f = self.wm_frame(&w);
                self.wm_warp_pointer(center(f));
                Ok(())
            }
            A::Zoom { step } => {
                self.wm_zoom(step);
                Ok(())
            }
            A::KeyboardLayoutNext => self.wm_keyboard_layout(true),
            A::KeyboardLayoutLast => self.wm_keyboard_layout(false),
            A::KillWindow => {
                self.wm_start_kill();
                Ok(())
            }
            A::Lock => self.spawn(&["caelum-lock".to_string()]),
            A::Suspend => self.wm_systemctl("suspend"),
            A::Hibernate => self.wm_systemctl("hibernate"),
            A::PowerOff => self.wm_systemctl("poweroff"),
            A::Reboot => self.wm_systemctl("reboot"),
            A::CloseWindow
            | A::ToggleMaximize
            | A::MaximizeVertical
            | A::MaximizeHorizontal
            | A::Minimize
            | A::Restore
            | A::ToggleFullscreen
            | A::WindowMenu
            | A::QuickTile { .. }
            | A::WindowToOutput { .. }
            | A::WindowToScreen { .. }
            | A::WindowRules { .. }
            | A::ToggleKeepAbove
            | A::ToggleKeepBelow
            | A::ToggleNoBorder
            | A::ToggleExcludeFromCapture
            | A::SetupWindowShortcut
            | A::ToggleOnAllDesktops
            | A::WindowToDesktop { .. }
            | A::InteractiveMove
            | A::InteractiveResize => {
                let w = self.active_window.clone().ok_or("no active window")?;
                self.wm_run_window_action(&w, action)
            }
            // The shell's actions, spawning and config reload are the core's (action.rs).
            other => Err(format!("not a window-management action: {other:?}")),
        }
    }

    /// Runs an action on `w` (the active window for shortcuts, any window
    /// for the shell's window menu).
    pub fn wm_run_window_action(&mut self, w: &Window, action: Action) -> Result<(), String> {
        use Action as A;
        match action {
            A::CloseWindow => close(w),
            A::KillWindow => self.wm_kill(w)?,
            A::ToggleMaximize => self.wm_toggle_maximize(w),
            A::MaximizeVertical => self.wm_maximize_op(w, MaximizeOp::Vertical),
            A::MaximizeHorizontal => self.wm_maximize_op(w, MaximizeOp::Horizontal),
            A::Minimize => self.wm_set_minimized(w, true),
            A::Restore => self.wm_restore(w),
            A::ToggleFullscreen => self.wm_toggle_fullscreen(w),
            A::WindowMenu => {
                let loc = self.wm_loc(w);
                self.wm_show_window_menu(w, loc);
            }
            A::QuickTile { edge } => {
                let mode = match edge {
                    Direction::Left => Quick::LEFT,
                    Direction::Right => Quick::RIGHT,
                    Direction::Up => Quick::TOP,
                    Direction::Down => Quick::BOTTOM,
                };
                self.wm_quick_tile_shortcut(w, mode);
            }
            A::WindowToOutput { next } => self.wm_window_to_next_output(w, next),
            A::WindowToScreen { index } => {
                let target = self.output_order().get(index as usize).cloned();
                let target = target.ok_or_else(|| format!("no screen {index}"))?;
                self.wm_send_to_output(w, &target);
            }
            A::WindowRules { whole_app } => {
                let uuid = crate::kwin::window_uuid(window_id(w));
                let token = self.ipc_activation_token();
                self.spawn_with(
                    &rules_argv(&uuid, whole_app),
                    &[("XDG_ACTIVATION_TOKEN", token)],
                )?;
            }
            A::ToggleKeepAbove => self.wm_keep_op(w, true),
            A::ToggleKeepBelow => self.wm_keep_op(w, false),
            A::ToggleNoBorder => self.wm_toggle_no_border(w),
            A::ToggleExcludeFromCapture => self.wm_toggle_exclude_from_capture(w),
            A::SetupWindowShortcut => self.wm_setup_window_shortcut(w),
            A::ToggleOnAllDesktops => self.wm_toggle_on_all_desktops(w),
            A::WindowToDesktop { index } => {
                if index >= self.wm_desktop_count() {
                    return Err(format!("no desktop {index}"));
                }
                self.wm_window_to_desktop(w, Some(index));
            }
            A::InteractiveMove => self.wm_start_keyboard_move(w, false),
            A::InteractiveResize => self.wm_start_keyboard_move(w, true),
            // Not about one window (from the menu): run it as a plain action.
            other => return self.run_action(other),
        }
        Ok(())
    }

    /// "Window to Next Screen" / "…Previous Screen" (KWin's `findOutput`
    /// in the outputs' own order, wrapping).
    pub fn wm_window_to_next_output(&mut self, w: &Window, next: bool) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        if outputs.len() < 2 {
            return;
        }
        let Some(cur) = self.wm_output_of(w) else {
            return;
        };
        let i = outputs.iter().position(|o| *o == cur).unwrap_or(0);
        let n = outputs.len();
        let target = outputs[if next { (i + 1) % n } else { (i + n - 1) % n }].clone();
        self.wm_send_to_output(w, &target);
    }

    /// KWin's `sendToOutput`: the same place relative to the work area on
    /// `target`, with maximize and tiles recomputed; nothing moves when it
    /// is there already (the fullscreen layers are updated first).
    pub fn wm_send_to_output(&mut self, w: &Window, target: &Output) {
        let Some(cur) = self.wm_output_of(w) else {
            return;
        };
        self.wm_layers_on_send_to_output(w, target);
        self.wm_restack();
        if cur == *target {
            return;
        }
        let target = target.clone();
        let from = self.work_area(&cur);
        let to = self.work_area(&target);
        let d = WmData::get(w);
        let relocate = |r: Rectangle<i32, Logical>| -> Rectangle<i32, Logical> {
            let dx = r.loc.x - from.loc.x;
            let dy = r.loc.y - from.loc.y;
            let x = (to.loc.x + dx)
                .min(to.loc.x + to.size.w - r.size.w)
                .max(to.loc.x);
            let y = (to.loc.y + dy)
                .min(to.loc.y + to.size.h - r.size.h)
                .max(to.loc.y);
            Rectangle::new((x, y).into(), r.size)
        };
        if let Some(r) = d.restore.get() {
            d.restore.set(Some(relocate(r)));
        }
        if let Some(r) = d.fs_restore.get() {
            d.fs_restore.set(Some(relocate(r)));
        }
        if d.fullscreen.get() {
            d.fullscreen.set(false);
            self.wm_set_fullscreen(w, true, Some(target));
            return;
        }
        match d.layout.get() {
            Layout::Free => {
                let f = relocate(self.wm_frame(w));
                self.wm_set_frame(w, f, |_| {});
            }
            l => {
                let f = self.wm_layout_frame(w, l, &target);
                let th = crate::shell::decoration::titlebar_height_next(&self.config, w);
                self.wm_configure(w, super::geometry::client_rect(f, th), |_| {});
            }
        }
    }

    /// Moves the pointer (Meta+F5/F6).
    pub fn wm_warp_pointer(&mut self, p: Point<i32, Logical>) {
        self.wm_shake_warp();
        let time = self.clock.now().as_millis();
        self.pointer_motion_to(p.to_f64(), time);
    }

    fn wm_systemctl(&mut self, verb: &str) -> Result<(), String> {
        // `sessionquit`: the session is going down; hold the desktop as the
        // shell exits (until a new desktop shows: the request failed).
        if matches!(verb, "reboot" | "poweroff") {
            self.wm.fx.quitting = true;
        }
        self.spawn(&["systemctl".to_string(), verb.to_string()])
    }

    /// Next or previously used keyboard layout.
    fn wm_keyboard_layout(&mut self, next: bool) -> Result<(), String> {
        let kb = self.seat.get_keyboard().ok_or("no keyboard")?;
        let last = self.wm.last_layout;
        let before = kb.with_xkb_state(self, |mut ctx| {
            let before = ctx.xkb().lock().unwrap().active_layout();
            if next {
                ctx.cycle_next_layout();
            } else if let Some(l) = last {
                ctx.set_layout(smithay::input::keyboard::Layout(l));
            }
            before
        });
        self.wm.last_layout = Some(before.0);
        Ok(())
    }

    /// KWin's `zoomIn`, `zoomOut` and `actualSize`, by `ZoomFactor`,
    /// while Plasma has the zoom on.
    fn wm_zoom(&mut self, step: ZoomStep) {
        let cfg = &self.config.effects.zoom;
        if !cfg.enabled {
            return;
        }
        let f = cfg.factor;
        let ms = self.fx_ms((150.0 * f) as u32);
        let z = &mut self.wm.fx.zoom;
        let target = match step {
            ZoomStep::In => z.target() * f,
            ZoomStep::Out => {
                let t = z.target() / f;
                if (f > 1.0 && t < 1.01) || (f < 1.0 && t > 0.99) {
                    1.0
                } else {
                    t
                }
            }
            ZoomStep::Reset => 1.0,
        };
        z.set_target(target, ms);
        self.queue_redraw_all();
    }
}

fn center(r: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    r.loc + Point::from((r.size.w / 2, r.size.h / 2))
}

/// KWin's `RuleBook::edit`: the window-rules settings page for the window
/// `uuid`, or for its whole application.
fn rules_argv(uuid: &str, whole_app: bool) -> Vec<String> {
    let mut args = format!("uuid={uuid}");
    if whole_app {
        args.push_str(" whole-app");
    }
    ["kcmshell6", "kcm_kwinrules", "--args", args.as_str()]
        .map(str::to_owned)
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::rules_argv;

    #[test]
    fn rules_page_arguments_are_kwins() {
        let u = "{0000002a-0000-4000-8000-000000000000}";
        let args = format!("uuid={u}");
        assert_eq!(
            rules_argv(u, false),
            ["kcmshell6", "kcm_kwinrules", "--args", args.as_str()]
        );
        assert_eq!(rules_argv(u, true)[3], format!("uuid={u} whole-app"));
    }
}
