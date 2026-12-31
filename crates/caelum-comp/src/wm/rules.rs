//! Window rules. `CompanionDock` behaves as the KWin script
//! `market-trading-dock` does:
//! while the host is fullscreen with the title marker, guests are docked in
//! the right-hand `reserved_width` of its output; when that ends they go
//! back to where they were, unless the user moved them meanwhile.
//!
//! The script's `frameGeometry` reads are taken from the geometry the WM
//! last asked for (KWin's move-resize geometry), so a configure still in
//! flight is not mistaken for the user moving the window.

use std::collections::{HashMap, HashSet};

use caelum_config::WindowRule;
use smithay::desktop::Window;
use smithay::utils::{Logical, Rectangle};

use super::{Layout, WmData, app_id, title};
use crate::shell::window_id;
use crate::state::State;

/// One docked guest: where it was, and where the dock put it.
#[derive(Clone, Copy, Debug)]
struct Docked {
    saved: Rectangle<i32, Logical>,
    target: Rectangle<i32, Logical>,
}

/// The state of one `CompanionDock` rule.
#[derive(Default)]
struct DockState {
    docked: HashMap<u64, Docked>,
    /// Moved by the user while docked: left alone until the dock ends.
    released: HashSet<u64>,
    /// The host's frame at the last update (frame changes trigger updates
    /// only while it is fullscreen, as `frameGeometryChanged` does).
    host_frame: HashMap<u64, Rectangle<i32, Logical>>,
}

/// The compiled rules and their state.
#[derive(Default)]
pub struct Dock {
    rules: Vec<(DockRule, DockState)>,
    /// The config's `companion_dock` rules they were compiled from.
    source: Vec<WindowRule>,
    busy: bool,
}

struct DockRule {
    host: String,
    marker: Option<regex_lite::Regex>,
    guest: String,
    reserved_width: i32,
    min_output_width: i32,
    min_width: i32,
}

/// `dockGeometry(area)`: the right-hand column, or none on narrow outputs.
pub fn dock_geometry(
    area: Rectangle<i32, Logical>,
    reserved: i32,
    min_output_width: i32,
    min_width: i32,
) -> Option<Rectangle<i32, Logical>> {
    if area.size.w < min_output_width || area.size.h <= 0 {
        return None;
    }
    let width = reserved.max(min_width).min(area.size.w);
    Some(Rectangle::new(
        (area.loc.x + area.size.w - width, area.loc.y).into(),
        (width, area.size.h).into(),
    ))
}

/// `sameRect` on integer rectangles (within one pixel means equal).
fn same_rect(a: Rectangle<i32, Logical>, b: Rectangle<i32, Logical>) -> bool {
    a == b
}

/// Lowercased `resourceClass`, as the script compares it.
fn class(w: &Window) -> String {
    app_id(w).to_lowercase()
}

impl State {
    /// KWin's move-resize geometry: the frame last asked for while a
    /// configure is in flight, else the current frame.
    pub fn wm_requested_frame(&self, w: &Window) -> Rectangle<i32, Logical> {
        let d = WmData::get(w);
        match (d.pending.get(), w.toplevel()) {
            (Some(p), Some(t)) => {
                let size = t
                    .with_pending_state(|s| s.size)
                    .unwrap_or(w.geometry().size);
                let th = crate::shell::decoration::titlebar_height_next(&self.config, w);
                Rectangle::new((p.loc.x, p.loc.y - th).into(), (size.w, size.h + th).into())
            }
            _ => self.wm_frame(w),
        }
    }

    /// Recompiles the rules when the config changed.
    fn wm_dock_sync_config(&mut self) {
        let is_dock = |r: &&WindowRule| matches!(r, WindowRule::CompanionDock { .. });
        let rules = &self.config.windows.rules;
        if self.wm.dock.source.iter().eq(rules.iter().filter(is_dock)) {
            return;
        }
        self.wm.dock.source = rules.iter().filter(is_dock).cloned().collect();
        self.wm.dock.rules = self
            .wm
            .dock
            .source
            .iter()
            .filter_map(|r| match r {
                WindowRule::CompanionDock {
                    host_app_id,
                    host_title_regex,
                    guest_app_id,
                    reserved_width,
                    min_output_width,
                    min_width,
                } => {
                    let marker = match regex_lite::Regex::new(host_title_regex) {
                        Ok(r) => Some(r),
                        Err(e) => {
                            tracing::warn!("companion_dock title regex: {e}");
                            None
                        }
                    };
                    Some((
                        DockRule {
                            host: host_app_id.to_lowercase(),
                            marker,
                            guest: guest_app_id.to_lowercase(),
                            reserved_width: *reserved_width as i32,
                            min_output_width: *min_output_width as i32,
                            min_width: *min_width as i32,
                        },
                        DockState::default(),
                    ))
                }
                _ => None,
            })
            .collect();
    }

    /// Managed windows of a class, in creation order (`windowList()`).
    fn wm_windows_of(&self, class_name: &str) -> Vec<Window> {
        let mut v: Vec<Window> = self
            .wm
            .stack
            .iter()
            .filter(|w| class(w) == class_name)
            .cloned()
            .collect();
        v.sort_by_key(window_id);
        v
    }

    fn wm_is_maximized_for_dock(&self, w: &Window) -> bool {
        let d = WmData::get(w);
        if let Some(m) = d.maximize_seen.get() {
            return m;
        }
        let frame = self.wm_requested_frame(w);
        self.wm_output_of(w)
            .is_some_and(|o| same_rect(frame, self.work_area(&o)))
    }

    /// `update()` for every `CompanionDock` rule.
    pub fn wm_dock_update(&mut self) {
        self.wm_dock_sync_config();
        if self.wm.dock.busy || self.wm.dock.rules.is_empty() {
            return;
        }
        self.wm.dock.busy = true;
        for i in 0..self.wm.dock.rules.len() {
            self.wm_dock_update_rule(i);
        }
        self.wm.dock.busy = false;
    }

    fn wm_dock_update_rule(&mut self, i: usize) {
        let (host_class, guest_class, reserved, min_out, min_w) = {
            let r = &self.wm.dock.rules[i].0;
            (
                r.host.clone(),
                r.guest.clone(),
                r.reserved_width,
                r.min_output_width,
                r.min_width,
            )
        };
        let hosts = self.wm_windows_of(&host_class);
        let dashboard = hosts
            .iter()
            .find(|w| WmData::get(w).fullscreen.get())
            .or(hosts.first())
            .cloned();
        let companion_on = |s: &State, w: &Window| {
            s.wm.dock.rules[i]
                .0
                .marker
                .as_ref()
                .is_some_and(|m| m.is_match(title(w).trim()))
        };
        let target = dashboard.as_ref().and_then(|d| {
            if !(WmData::get(d).fullscreen.get() && companion_on(self, d)) {
                return None;
            }
            let output = self.wm_output_of(d)?;
            let area = self.space.output_geometry(&output)?;
            dock_geometry(area, reserved, min_out, min_w)
        });
        let dash_minimized = dashboard
            .as_ref()
            .is_some_and(|d| WmData::get(d).minimized.get());
        for k in self.wm_windows_of(&guest_class) {
            let kid = window_id(&k);
            let Some(target) = target else {
                if !dash_minimized {
                    self.wm_dock_undock(i, &k);
                    self.wm.dock.rules[i].1.released.remove(&kid);
                }
                continue;
            };
            let dash = dashboard.as_ref().expect("target implies a dashboard");
            let kd = WmData::get(&k);
            let should = WmData::get(dash).fullscreen.get()
                && !WmData::get(dash).minimized.get()
                && companion_on(self, dash)
                && !kd.minimized.get()
                && !kd.fullscreen.get()
                && !self.wm_is_maximized_for_dock(&k);
            if self.wm.dock.rules[i].1.released.contains(&kid) || !should {
                continue;
            }
            let frame = self.wm_requested_frame(&k);
            let st = &mut self.wm.dock.rules[i].1;
            if let Some(s) = st.docked.get(&kid)
                && !same_rect(frame, s.target)
            {
                st.docked.remove(&kid);
                st.released.insert(kid);
                continue;
            }
            st.docked
                .entry(kid)
                .or_insert(Docked {
                    saved: frame,
                    target,
                })
                .target = target;
            if !same_rect(frame, target) {
                self.wm_dock_set_frame(&k, target);
            }
        }
    }

    /// `undock(k)`: back to the saved frame if still where the dock put it.
    fn wm_dock_undock(&mut self, i: usize, k: &Window) {
        let Some(state) = self.wm.dock.rules[i].1.docked.remove(&window_id(k)) else {
            return;
        };
        let d = WmData::get(k);
        if same_rect(self.wm_requested_frame(k), state.target)
            && !d.minimized.get()
            && !d.fullscreen.get()
            && !self.wm_is_maximized_for_dock(k)
        {
            self.wm_dock_set_frame(k, state.saved);
        }
    }

    /// `k.frameGeometry = r`: a free frame (a tile is left, as a direct
    /// geometry change leaves it in KWin).
    fn wm_dock_set_frame(&mut self, k: &Window, r: Rectangle<i32, Logical>) {
        let d = WmData::get(k);
        if d.layout.get() != Layout::Free {
            d.layout.set(Layout::Free);
            d.restore.set(None);
        }
        self.wm_set_frame(k, r, |s| {
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xs;
            for st in [Xs::TiledLeft, Xs::TiledRight, Xs::TiledTop, Xs::TiledBottom] {
                s.states.unset(st);
            }
        });
    }

    fn wm_dock_is_host(&mut self, w: &Window) -> bool {
        self.wm_dock_sync_config();
        let c = class(w);
        self.wm.dock.rules.iter().any(|(r, _)| r.host == c)
    }

    fn wm_dock_is_guest(&mut self, w: &Window) -> bool {
        self.wm_dock_sync_config();
        let c = class(w);
        self.wm.dock.rules.iter().any(|(r, _)| r.guest == c)
    }

    /// The host's fullscreen state changed.
    pub fn wm_dock_watch_fullscreen(&mut self, w: &Window) {
        if self.wm_dock_is_host(w) {
            self.wm_dock_update();
        }
    }

    /// The host's title changed.
    pub fn wm_dock_watch_title(&mut self, w: &Window) {
        if self.wm_dock_is_host(w) {
            self.wm_dock_update();
        }
    }

    /// A frame changed: the host's counts while it is fullscreen.
    pub fn wm_dock_watch_geometry(&mut self, w: &Window) {
        if self.wm.dock.busy || !self.wm_dock_is_host(w) {
            return;
        }
        let id = window_id(w);
        let frame = self.wm_frame(w);
        let mut changed = false;
        for (_, st) in &mut self.wm.dock.rules {
            if st.host_frame.insert(id, frame) != Some(frame) {
                changed = true;
            }
        }
        if changed && WmData::get(w).fullscreen.get() {
            self.wm_dock_update();
        }
    }

    /// A window was added: a guest triggers an update.
    pub fn wm_dock_window_added(&mut self, w: &Window) {
        if self.wm_dock_is_guest(w) {
            self.wm_dock_update();
        }
    }

    /// A window closed: a host triggers an update, a guest is forgotten.
    pub fn wm_dock_window_closed(&mut self, w: &Window) {
        let id = window_id(w);
        let host = self.wm_dock_is_host(w);
        for (_, st) in &mut self.wm.dock.rules {
            st.docked.remove(&id);
            st.released.remove(&id);
            st.host_frame.remove(&id);
        }
        if host {
            self.wm_dock_update();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn geometry_matches_script() {
        assert_eq!(
            dock_geometry(r(0, 0, 1920, 1080), 440, 1440, 320),
            Some(r(1480, 0, 440, 1080))
        );
        assert_eq!(
            dock_geometry(r(1920, 0, 2560, 1440), 440, 1440, 320),
            Some(r(4040, 0, 440, 1440))
        );
        assert_eq!(dock_geometry(r(0, 0, 1280, 1024), 440, 1440, 320), None);
        assert_eq!(
            dock_geometry(r(0, 0, 1920, 1080), 100, 1440, 320),
            Some(r(1600, 0, 320, 1080))
        );
        assert_eq!(dock_geometry(r(0, 0, 1920, 0), 440, 1440, 320), None);
    }

    #[test]
    fn marker_matches_script() {
        let m = regex_lite::Regex::new(r"companion space(\s*<\d+>)?$").unwrap();
        assert!(m.is_match("Market Signal Desk — companion space"));
        assert!(m.is_match("Market Signal Desk — companion space <2>"));
        assert!(!m.is_match("Market Signal Desk"));
        assert!(!m.is_match("companion space off"));
    }
}
