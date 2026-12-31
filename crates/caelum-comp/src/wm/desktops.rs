//! Virtual desktops (`windows.desktops`, laid out in `desktop_rows` rows,
//! no roll-over, as KWin's defaults) and "show desktop".
//!
//! Windows not on the current desktop leave the `Space`, so their clients
//! get no frame callbacks beyond the core's 1 Hz keepalive (D10).

use caelum_config::Direction;
use caelum_ipc::{DesktopInfo, Event};
use smithay::desktop::Window;

use super::WmData;
use crate::state::State;

/// A desktop inserted into or removed from the configured list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopEdit {
    Insert { index: u32 },
    Remove { index: u32 },
}

impl State {
    pub fn wm_desktop_count(&self) -> u32 {
        self.config.windows.desktops.len().max(1) as u32
    }

    pub fn wm_desktop_infos(&self) -> Vec<DesktopInfo> {
        let names = &self.config.windows.desktops;
        (0..self.wm_desktop_count())
            .map(|i| DesktopInfo {
                index: i,
                name: names
                    .get(i as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("Desktop {}", i + 1)),
            })
            .collect()
    }

    fn wm_desktops_changed(&mut self) {
        self.wm_restore_dirty();
        let event = Event::DesktopsChanged {
            desktops: self.wm_desktop_infos(),
            current: self.wm.desktop,
        };
        self.ipc_broadcast(&event);
        self.kwin_settings_changed();
        self.wm_x11_desktops_changed();
    }

    /// Switches to desktop `index`; focus goes to its most recent window.
    pub fn wm_switch_desktop(&mut self, index: u32) -> bool {
        if index >= self.wm_desktop_count() || index == self.wm.desktop {
            return false;
        }
        self.wm_switcher_close(false);
        let old = self.wm.desktop;
        self.wm.desktop = index;
        // A window being moved goes along (KWin's move-resize window).
        if let Some(w) = self.wm_grabbed_window() {
            WmData::get(&w)
                .desktop
                .set(WmData::get(&w).desktop.get().map(|_| index));
        }
        self.wm_restack();
        self.wm_tiles_follow_desktop();
        self.fx_desktop_switched(old, self.wm_grabbed_window());
        let active_gone = self
            .active_window
            .as_ref()
            .is_some_and(|a| !self.wm_is_shown(a));
        if active_gone || self.active_window.is_none() {
            self.wm_focus_fallback();
        }
        self.wm_desktops_changed();
        let ids: Vec<Window> = self.wm.stack.clone();
        for w in &ids {
            self.ipc_window_changed(w);
        }
        true
    }

    /// The desktop next to the current one in `dir`, if there is one.
    pub fn wm_desktop_in_direction(&self, dir: Direction) -> Option<u32> {
        let n = self.wm_desktop_count();
        let rows = self.config.windows.desktop_rows.clamp(1, n);
        let cols = n.div_ceil(rows);
        let (r, c) = (self.wm.desktop / cols, self.wm.desktop % cols);
        let (r, c) = match dir {
            Direction::Left => (r, c.checked_sub(1)?),
            Direction::Right => (r, c + 1),
            Direction::Up => (r.checked_sub(1)?, c),
            Direction::Down => (r + 1, c),
        };
        if c >= cols {
            return None;
        }
        let i = r * cols + c;
        (i < n).then_some(i)
    }

    /// A desktop inserted or removed at an index of the config's list
    /// (System Settings, `kwin/settings.rs`, which has written the new
    /// list): windows and the current desktop keep their desktops, and a
    /// removed desktop's windows go to the one that takes its place, or the
    /// new last (KWin `removeVirtualDesktop`, `slotDesktopRemoved`). Then
    /// the config is reloaded; its clamp moves what is past the new last.
    pub fn wm_desktops_edit(&mut self, edit: DesktopEdit) -> Result<(), String> {
        let map = |d: u32| match edit {
            DesktopEdit::Insert { index } if d >= index => d + 1,
            DesktopEdit::Remove { index } if d > index => d - 1,
            _ => d,
        };
        let mut moved = Vec::new();
        for w in self.wm.stack.clone() {
            let data = WmData::get(&w);
            if let Some(d) = data.desktop.get()
                && map(d) != d
            {
                data.desktop.set(Some(map(d)));
                moved.push(w);
            }
        }
        self.wm.desktop = map(self.wm.desktop);
        self.wm_tiles_desktop_edit(edit);
        self.wm_activities_desktop_edit(edit);
        self.reload_config()?;
        self.wm_restack();
        if self.active_window.as_ref().is_some_and(|a| !self.wm_is_shown(a)) {
            self.wm_focus_fallback();
        }
        for w in moved {
            self.ipc_window_changed(&w);
        }
        Ok(())
    }

    /// Hook (config reloaded): desktops past a shorter list go to the new
    /// last one; subscribers get the names and the current desktop.
    pub fn wm_desktops_config_reloaded(&mut self) {
        let last = self.wm_desktop_count() - 1;
        let mut moved = Vec::new();
        for w in self.wm.stack.clone() {
            let data = WmData::get(&w);
            if data.desktop.get().is_some_and(|d| d > last) {
                data.desktop.set(Some(last));
                moved.push(w);
            }
        }
        let current_gone = self.wm.desktop > last;
        if current_gone {
            self.wm.desktop = last;
        }
        if current_gone || !moved.is_empty() {
            self.wm_restack();
            if self.active_window.as_ref().is_some_and(|a| !self.wm_is_shown(a)) {
                self.wm_focus_fallback();
            }
        }
        for w in moved {
            self.ipc_window_changed(&w);
        }
        self.wm_desktops_changed();
    }

    /// Puts `w` on `desktop` (`None`: all desktops).
    pub fn wm_window_to_desktop(&mut self, w: &Window, desktop: Option<u32>) {
        if desktop.is_some_and(|d| d >= self.wm_desktop_count()) {
            return;
        }
        WmData::get(w).desktop.set(desktop);
        self.wm_restack();
        self.wm_tiles_follow_desktop();
        if self.active_window.as_ref() == Some(w) && !self.wm_is_shown(w) {
            self.wm_focus_fallback();
        }
        self.ipc_window_changed(w);
        self.wm_switcher_refresh();
    }

    /// Meta+Ctrl+Shift+arrow: the active window moves one desktop over and
    /// the view follows it (KWin's `windowToDesktop`).
    pub fn wm_window_to_desktop_relative(&mut self, dir: Direction) -> Result<(), String> {
        let w = self.active_window.clone().ok_or("no active window")?;
        let Some(target) = self.wm_desktop_in_direction(dir) else {
            return Ok(());
        };
        if WmData::get(&w).desktop.get().is_some() {
            WmData::get(&w).desktop.set(Some(target));
        }
        self.wm_switch_desktop(target);
        // It went along: the slide leaves it in place (KWin's `with`).
        if let Some(slide) = &mut self.wm.fx.slide {
            slide.with = Some(w.clone());
        }
        self.wm_activate(&w);
        Ok(())
    }

    pub fn wm_toggle_on_all_desktops(&mut self, w: &Window) {
        let d = WmData::get(w).desktop.get();
        let new = match d {
            Some(_) => None,
            None => Some(self.wm.desktop),
        };
        self.wm_window_to_desktop(w, new);
    }

    /// "Show desktop": hides every window; activating one ends it.
    pub fn wm_show_desktop(&mut self, show: Option<bool>) {
        let show = show.unwrap_or(!self.wm.show_desktop);
        if show == self.wm.show_desktop {
            return;
        }
        let hidden: Vec<Window> = match show {
            true => self
                .wm
                .stack
                .iter()
                .filter(|w| self.wm_is_shown(w))
                .cloned()
                .collect(),
            false => Vec::new(),
        };
        self.wm.show_desktop = show;
        self.wm_restack();
        self.fx_show_desktop(&hidden, show);
        if show {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            self.set_active_window(None);
            self.set_keyboard_focus(None, serial);
        } else {
            self.wm_focus_fallback();
        }
        self.ipc_broadcast(&Event::ShowDesktopChanged { shown: show });
    }
}
