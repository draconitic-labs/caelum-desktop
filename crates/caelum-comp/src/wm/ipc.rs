//! The WM's part of the IPC: complete `WindowInfo`, and the window and
//! desktop requests.

use caelum_ipc::{Rect, Request, WindowInfo};
use smithay::desktop::Window;

use super::{Layout, WmData, app_id, caption, is_x11};
use crate::shell::window_id;
use crate::state::State;

/// KWin's `skipTaskbar`, `skipPager` and `skipSwitcher` for a window, from
/// Plasma's surface (`set_skip_taskbar`, `set_skip_switcher`) or the X11
/// `_NET_WM_STATE` (`_SKIP_TASKBAR`, `_SKIP_PAGER`, KDE's `_SKIP_SWITCHER`;
/// KWin's `WinInfo::changeState`).
#[derive(Clone, Copy, Default)]
pub struct Skips {
    pub taskbar: bool,
    pub pager: bool,
    pub switcher: bool,
}

pub fn skips(w: &Window) -> Skips {
    let (taskbar, switcher) = crate::protocols::plasma_shell::skip_flags(w);
    match w.x11_surface() {
        // Special X11 windows (docks, splashes, notifications) are no
        // tasks (`xwayland::x11_special`), and one that takes no input is
        // not switched to (KWin's `wantsTabFocus`).
        Some(x) => {
            let special = crate::xwayland::x11_special(x);
            let no_input = !x.accepts_input() && !x.supports_take_focus();
            Skips {
                taskbar: taskbar || x.is_skip_taskbar() || special,
                pager: x.is_skip_pager() || special,
                switcher: switcher || x.is_skip_switcher() || special || no_input,
            }
        }
        None => Skips {
            taskbar,
            pager: false,
            switcher,
        },
    }
}

impl State {
    /// What the IPC reports about a window.
    pub fn wm_window_info(&self, w: &Window) -> WindowInfo {
        let d = WmData::get(w);
        let frame = self.wm_frame(w);
        let skip = skips(w);
        WindowInfo {
            id: window_id(w),
            app_id: app_id(w),
            title: caption(w),
            pid: self.wm_pid(w),
            desktop: d.desktop.get(),
            output: self.wm_output_of(w).map(|o| o.name()),
            geometry: Rect {
                x: frame.loc.x,
                y: frame.loc.y,
                w: frame.size.w,
                h: frame.size.h,
            },
            minimized: d.minimized.get(),
            maximized: d.layout.get() == Layout::Maximized,
            fullscreen: d.fullscreen.get(),
            urgent: d.urgent.get(),
            keep_above: d.keep_above.get(),
            xwayland: is_x11(w),
            activities: super::activities::window_activities(w),
            skip_taskbar: skip.taskbar,
            skip_switcher: skip.switcher,
            keep_below: d.keep_below.get(),
            skip_pager: skip.pager,
            parent: self.wm_parent(w).map(|p| window_id(&p)),
            no_border: d.decoration.get() == caelum_config::DecorationPolicy::None,
            exclude_from_capture: d.exclude_from_capture.get(),
            icon: self.wm_x11_icon_file(w),
        }
    }

    /// A skip flag changed: the shell's lists and an open overview follow.
    pub fn wm_skips_changed(&mut self, w: &Window) {
        self.ipc_window_changed(w);
        if self.wm.overview.is_some() {
            self.wm_overview_refresh();
        }
    }

    /// Every managed window's info, bottom of the stack first.
    pub fn wm_window_infos(&self) -> Vec<WindowInfo> {
        self.wm
            .stack
            .iter()
            .map(|w| self.wm_window_info(w))
            .collect()
    }

    /// A managed window by IPC id, shown or not.
    pub fn wm_window_by_id(&self, id: u64) -> Option<Window> {
        self.wm.stack.iter().find(|w| window_id(w) == id).cloned()
    }

    /// The window and desktop requests ("not implemented yet" in the core).
    pub fn wm_handle_request(&mut self, req: Request) -> Result<Option<String>, String> {
        let window = |state: &State, id| state.wm_window_by_id(id).ok_or("no such window");
        match req {
            Request::SetMinimized { id, minimized } => {
                let w = window(self, id)?;
                self.wm_set_minimized(&w, minimized);
                Ok(None)
            }
            Request::ToggleMaximize { id } => {
                let w = window(self, id)?;
                self.wm_toggle_maximize(&w);
                Ok(None)
            }
            Request::ShowDesktop { show } => {
                self.wm_show_desktop(show);
                Ok(None)
            }
            Request::SwitchDesktop { index } => {
                if index >= self.wm_desktop_count() {
                    return Err(format!("no desktop {index}"));
                }
                self.wm_switch_desktop(index);
                Ok(None)
            }
            Request::MoveWindowToDesktop { id, desktop } => {
                let w = window(self, id)?;
                if desktop.is_some_and(|d| d >= self.wm_desktop_count()) {
                    return Err("no such desktop".into());
                }
                self.wm_window_to_desktop(&w, desktop);
                Ok(None)
            }
            Request::WindowAction { id, action, menu } => {
                let w = window(self, id)?;
                if menu {
                    self.wm_action_prompt(&w, &action);
                }
                self.wm_run_window_action(&w, action).map(|()| None)
            }
            Request::SwitcherSelect { id } => {
                if self.wm_switcher_select(id) {
                    Ok(None)
                } else {
                    Err("switcher closed or window not in it".into())
                }
            }
            Request::SwitcherClose { activate } => {
                self.wm_switcher_close(activate);
                Ok(None)
            }
            Request::SetTileLayout {
                tiles,
                padding,
                remap,
            } => {
                self.wm_set_tile_layout(tiles, padding, &remap);
                Ok(None)
            }
            Request::SetTileSet {
                desktop,
                output,
                tiles,
                padding,
                remap,
            } => {
                self.wm_set_tile_set(desktop, output, tiles, padding, &remap);
                Ok(None)
            }
            Request::SwitchActivity { id } => self.wm_switch_activity(&id).map(|()| None),
            Request::AddActivity { name } => self.wm_add_activity(name).map(|()| None),
            Request::RemoveActivity { id } => self.wm_remove_activity(id).map(|()| None),
            Request::SetWindowActivities { id, activities } => {
                let w = self.wm_window_by_id(id).ok_or("no such window")?;
                self.wm_set_window_activities(&w, activities).map(|()| None)
            }
            Request::SetWindowShortcut { id, keys } => {
                let w = window(self, id)?;
                self.wm_set_window_shortcut(&w, keys);
                Ok(None)
            }
            Request::StartupFeedback { app_id } => {
                self.fx_startup_added(&app_id);
                Ok(None)
            }
            Request::OverviewResults { serial, matches, pending } => {
                self.wm_overview_results(serial, matches, pending);
                Ok(None)
            }
            other => Err(format!("not implemented yet: {other:?}")),
        }
    }
}
