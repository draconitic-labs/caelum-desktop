//! The focus chain (MRU), activation, focus fallback, the Alt+Tab switcher
//! and focus by direction.
//!
//! One list, most recently activated first, gives both the switcher's
//! order (KWin's `SwitchingMode` 0) and the window that gets focus when
//! the active one closes or is minimized.

use caelum_config::Direction;
use caelum_ipc::Event;
use smithay::desktop::Window;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use super::{WmData, app_id};
use crate::shell::window_id;
use crate::state::State;

/// Whether `w` stays out of the switcher and the overview: a Plasma role
/// other than normal, or a skip-switcher flag (Plasma's or X11's).
pub fn skips_switcher(w: &Window) -> bool {
    crate::protocols::plasma_shell::skips_switcher(w) || super::ipc::skips(w).switcher
}

/// The Alt+Tab switcher while it is open. The shell draws it from
/// `Event::Switcher`; the order and selection live here.
#[derive(Clone, Debug)]
pub struct Switcher {
    pub windows: Vec<Window>,
    pub selected: usize,
    /// The modifiers that keep it open (the shortcut's, without Shift).
    pub hold_alt: bool,
    pub hold_super: bool,
    pub hold_ctrl: bool,
    pub same_app: bool,
}

impl State {
    /// Hook: `set_active_window` made `window` active (or none).
    pub fn wm_activated(&mut self, old: Option<&Window>, window: Option<&Window>, raise: bool) {
        self.wm_layers_on_activation(old, window);
        self.wm_x11_popups_follow(old, window);
        let Some(w) = window else {
            // A fullscreen window may leave the fullscreen layer.
            self.wm_restack();
            return;
        };
        if let Some(i) = self.wm.mru.iter().position(|x| x == w) {
            let w = self.wm.mru.remove(i);
            self.wm.mru.insert(0, w);
        }
        WmData::get(w).urgent.set(false);
        self.wm_x11_window_changed(w);
        self.fx_activated(w);
        // KWin pings a window that takes focus (`takeFocus`).
        self.wm_ping(w);
        // Its start is over (`startupfeedback`).
        self.fx_startup_clear(Some(&super::app_id(w)));
        if self.wm.show_desktop && self.wm.stack.contains(w) {
            // KWin leaves "show desktop" when a window is activated.
            self.wm.show_desktop = false;
            self.wm_restack();
            self.fx_show_desktop(&[], false);
            self.ipc_broadcast(&Event::ShowDesktopChanged { shown: false });
        }
        if raise {
            self.wm_raise(w);
        }
    }

    /// Activates `w` the way KWin does: unminimize, switch to its desktop,
    /// leave "show desktop", raise, focus.
    pub fn wm_activate(&mut self, w: &Window) {
        let d = WmData::get(w);
        if !self.wm.stack.contains(w) {
            return;
        }
        if d.minimized.get() {
            // KWin's `setMinimized(false)`: its transients come back with
            // it, and it is activated then.
            self.wm_set_minimized(w, false);
            return;
        }
        // The activity first: it lands on the window's desktop, and the
        // activity left keeps the desktop it was on.
        self.wm_activities_activating(w);
        if let Some(desk) = d.desktop.get()
            && desk != self.wm.desktop
        {
            self.wm_switch_desktop(desk);
        }
        if self.wm.show_desktop {
            self.wm.show_desktop = false;
            self.ipc_broadcast(&Event::ShowDesktopChanged { shown: false });
        }
        self.wm_restack();
        self.focus_window(w, SERIAL_COUNTER.next_serial());
        self.ipc_window_changed(w);
    }

    /// Focuses the most recently used shown window, or nothing.
    pub fn wm_focus_fallback(&mut self) {
        let next = self
            .wm
            .mru
            .iter()
            .find(|w| {
                self.wm_is_shown(w)
                    && self.space.element_location(w).is_some()
                    && crate::protocols::plasma_shell::takes_focus(w)
                    && crate::xwayland::takes_fallback_focus(w)
            })
            .cloned();
        let serial = SERIAL_COUNTER.next_serial();
        match next {
            Some(w) => self.focus_window(&w, serial),
            None => {
                self.set_active_window(None);
                self.set_keyboard_focus(None, serial);
            }
        }
    }

    /// The switcher's list, as KWin's TabBox builds it from `[TabBox]`
    /// (`ClientModel::createClientList`, `clientToAddToList`): the focus
    /// chain or the stacking order, filtered by desktop, screen, minimized
    /// state and application. `same_app` (the "current application"
    /// shortcuts) lists only the active window's application.
    fn switcher_windows(&self, same_app: bool) -> Vec<Window> {
        use caelum_config::{SwitcherApplications as Apps, SwitcherFilter, SwitcherMinimized};
        let cfg = &self.config.windows.switcher;
        let apps = if same_app {
            Apps::CurrentApplication
        } else {
            cfg.applications
        };
        let active_app = self.active_window.as_ref().map(app_id);
        let screen = self.output_at(self.pointer.current_location());
        let order: Vec<Window> = if cfg.stacking_order {
            // KWin walks the stacking order from the bottom and puts the
            // active window first.
            let mut v = self.wm.stack.clone();
            if let Some(a) = &self.active_window
                && let Some(i) = v.iter().position(|w| w == a)
            {
                let a = v.remove(i);
                v.insert(0, a);
            }
            v
        } else {
            self.wm.mru.clone()
        };
        let keep = |f: SwitcherFilter, here: bool| match f {
            SwitcherFilter::All => true,
            SwitcherFilter::Current => here,
            SwitcherFilter::Others => !here,
        };
        let mut out: Vec<Window> = Vec::new();
        for w in order {
            let d = WmData::get(&w);
            if !d.managed.get()
                || skips_switcher(&w)
                || !keep(cfg.desktops, self.wm.on_current_desktop(&w))
            {
                continue;
            }
            if cfg.screens != SwitcherFilter::All
                && !keep(cfg.screens, self.wm_output_of(&w) == screen)
            {
                continue;
            }
            let minimized = d.minimized.get();
            let min_ok = match cfg.minimized {
                SwitcherMinimized::Include => true,
                SwitcherMinimized::Exclude => !minimized,
                SwitcherMinimized::Only => minimized,
            };
            let app_ok = match apps {
                Apps::All => true,
                Apps::OnePerApplication => !out.iter().any(|o| app_id(o) == app_id(&w)),
                Apps::CurrentApplication => active_app.as_deref() == Some(app_id(&w).as_str()),
            };
            if !(min_ok && app_ok) {
                continue;
            }
            // A window waiting on a modal dialog is listed as the dialog,
            // once (KWin's `clientToAddToList`).
            let w = self.wm_find_modal(&w).unwrap_or(w);
            if !out.contains(&w) {
                out.push(w);
            }
        }
        if cfg.minimized_last {
            // A stable partition: shown windows first.
            out.sort_by_key(|w| WmData::get(w).minimized.get());
        }
        out
    }

    /// Alt+Tab (and its variants): opens the switcher on the next window,
    /// or moves the selection while it is open.
    pub fn wm_walk_windows(&mut self, reverse: bool, same_app: bool, hold: (bool, bool, bool)) {
        if self
            .wm
            .switcher
            .as_ref()
            .is_some_and(|s| s.same_app != same_app)
        {
            // KWin restarts the switcher in the other mode.
            self.wm_switcher_close(false);
        }
        if let Some(s) = &mut self.wm.switcher {
            let n = s.windows.len().max(1);
            s.selected = if reverse {
                (s.selected + n - 1) % n
            } else {
                (s.selected + 1) % n
            };
        } else {
            let windows = self.switcher_windows(same_app);
            if windows.is_empty() {
                return;
            }
            let n = windows.len();
            // KWin opens on the previous window (the second of the chain).
            let selected = if reverse { n - 1 } else { 1 % n };
            let (hold_alt, hold_super, hold_ctrl) = hold;
            self.wm.switcher = Some(Switcher {
                windows,
                selected,
                hold_alt,
                hold_super,
                hold_ctrl,
                same_app,
            });
        }
        self.wm_switcher_send();
    }

    fn wm_switcher_send(&mut self) {
        if let Some(s) = &self.wm.switcher {
            let event = Event::Switcher {
                windows: s.windows.iter().map(window_id).collect(),
                selected: s.selected as u32,
            };
            self.ipc_broadcast(&event);
        }
        self.wm_switcher_view_update();
        self.queue_redraw_all();
    }

    /// Keeps an open switcher's list current when windows come and go.
    pub fn wm_switcher_refresh(&mut self) {
        let Some(s) = &self.wm.switcher else {
            return;
        };
        let same_app = s.same_app;
        let selected = s.windows.get(s.selected).cloned();
        let windows = self.switcher_windows(same_app);
        if windows.is_empty() {
            self.wm_switcher_close(false);
            return;
        }
        let idx = selected
            .and_then(|sel| windows.iter().position(|w| *w == sel))
            .unwrap_or(0);
        if let Some(s) = &mut self.wm.switcher {
            s.windows = windows;
            s.selected = idx;
        }
        self.wm_switcher_send();
    }

    /// Selects `id` in an open switcher (the shell's pointer).
    pub fn wm_switcher_select(&mut self, id: u64) -> bool {
        let Some(s) = &mut self.wm.switcher else {
            return false;
        };
        match s.windows.iter().position(|w| window_id(w) == id) {
            Some(i) => {
                s.selected = i;
                self.wm_switcher_send();
                true
            }
            None => false,
        }
    }

    /// Closes the switcher, activating the selection when `commit`.
    pub fn wm_switcher_close(&mut self, commit: bool) {
        let Some(s) = self.wm.switcher.take() else {
            return;
        };
        self.ipc_broadcast(&Event::SwitcherClosed);
        if commit && let Some(w) = s.windows.get(s.selected) {
            self.wm_activate(w);
        }
        // After the activation, so the highlighted window fades back to
        // shown instead of to its old hidden state.
        self.wm_switcher_view_close();
        self.queue_redraw_all();
    }

    /// Meta+Alt+arrows: KWin's `switchWindow(direction)` scoring.
    pub fn wm_focus_direction(&mut self, dir: Direction) {
        let cur: Point<i32, Logical> = match &self.active_window {
            Some(a) => {
                let f = self.wm_frame(a);
                f.loc + Point::from((f.size.w / 2, f.size.h / 2))
            }
            None => self.pointer.current_location().to_i32_round(),
        };
        let mut best: Option<(Window, i32)> = None;
        for w in self.space.elements().rev() {
            if self.active_window.as_ref() == Some(w) {
                continue;
            }
            let f = self.wm_frame(w);
            let c = f.loc + Point::from((f.size.w / 2, f.size.h / 2));
            let (distance, offset) = match dir {
                Direction::Up => (cur.y - c.y, (c.x - cur.x).abs()),
                Direction::Right => (c.x - cur.x, (c.y - cur.y).abs()),
                Direction::Down => (c.y - cur.y, (c.x - cur.x).abs()),
                Direction::Left => (cur.x - c.x, (c.y - cur.y).abs()),
            };
            if distance > 0 {
                let score = distance + offset + (offset * offset) / distance;
                if best.as_ref().is_none_or(|(_, b)| score < *b) {
                    best = Some((w.clone(), score));
                }
            }
        }
        if let Some((w, _)) = best {
            self.wm_activate(&w);
        }
    }

    /// The urgent window to activate (Meta+Ctrl+A): the first one that
    /// demands attention, in focus-chain order.
    pub fn wm_activate_urgent(&mut self) -> Result<(), String> {
        let w = self
            .wm
            .mru
            .iter()
            .find(|w| WmData::get(w).urgent.get())
            .cloned()
            .ok_or("no window demands attention")?;
        self.wm_activate(&w);
        Ok(())
    }

    /// Marks a window as demanding attention (xdg-activation from another
    /// client, X11 urgency hints). The activation handler
    /// calls this for requests it does not grant focus to.
    pub fn wm_set_urgent(&mut self, w: &Window, urgent: bool) {
        let d = WmData::get(w);
        if d.urgent.get() != urgent && self.active_window.as_ref() != Some(w) {
            d.urgent.set(urgent);
            self.ipc_window_changed(w);
        }
    }
}
