//! Managing windows: mapping (placement, desktop, rules, focus),
//! unmanaging (focus fallback), and the xdg-shell requests.

use caelum_ipc::Event;
use smithay::desktop::Window;
use smithay::input::Seat;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size};
use smithay::wayland::shell::xdg::ToplevelSurface;

use super::{Edges, Layout, WmData};
use crate::shell::{decoration, window_id};
use crate::state::State;

impl State {
    /// Maps a toplevel that has committed its first buffer: places it
    /// (KWin's Centered placement, or the layout it asked for before
    /// mapping), puts it on the current desktop and focuses it.
    pub fn wm_map(&mut self, window: Window) {
        let d = WmData::get(&window);
        if d.managed.get() {
            return;
        }
        d.managed.set(true);
        let all = crate::protocols::plasma_shell::on_all_desktops(&window)
            || crate::xwayland::x11_on_all_desktops(&window);
        d.desktop.set((!all).then_some(self.wm.desktop));
        self.wm_activities_window_mapped(&window);
        let restored = self.wm_restore_window(&window);
        self.wm_capture_inherited(&window);
        self.wm_rules_mapping(&window);
        self.wm_limits_changed(&window);
        self.wm_decoration_mapped(&window);
        self.wm_tiles_mapped(&window);
        // KWin's `addWaylandWindow` / `addX11Window`.
        self.wm_update_layer(&window);
        let output = self.output_at(self.pointer.current_location());
        let loc = match &output {
            Some(o) => self.wm_map_location(&window, o),
            None => Point::from((0, 0)),
        };
        d.unplaced.set(output.is_none());
        self.wm.stack.push(window.clone());
        self.wm_stamp(&window);
        self.wm.mru.insert(0, window.clone());
        self.space.map_element(window.clone(), loc, false);
        d.saved_loc.set(None);
        self.wm_restack();
        self.ipc_window_added(&window);
        self.wm_dock_window_added(&window);
        // A window back from before a restart on a desktop or activity not
        // shown stays where it is, unfocused, as does a Plasma OSD or
        // tooltip (plasma_shell.rs).
        // Nor does a special X11 window (a splash, a notification) or one
        // that asks not to be (`wm_x11_focus_on_map`); an X11 window that
        // takes no input is never focused, and a globally active one is
        // asked to take the focus (`focus_window`, ICCCM).
        let focus = (!restored || self.wm_is_shown(&window))
            && crate::protocols::plasma_shell::takes_focus(&window)
            && self.wm_x11_focus_on_map(&window);
        let model = crate::xwayland::window_focus(&window);
        let shown = focus && model == crate::xwayland::X11Focus::Give;
        if shown {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_keyboard_focus(Some(window.clone().into()), serial);
        }
        self.wm_switcher_window_added(&window);
        self.fx_window_added(&window);
        if shown {
            self.set_active_window(Some(window));
        } else if focus && model == crate::xwayland::X11Focus::Ask {
            self.wm_x11_ask_focus(&window);
        }
        self.wm_switcher_refresh();
        self.wm_overview_refresh();
    }

    /// Where a new window's client area goes.
    pub(super) fn wm_map_location(&self, w: &Window, output: &Output) -> Point<i32, Logical> {
        let d = WmData::get(w);
        if d.fullscreen.get() {
            return self.space.output_geometry(output).unwrap_or_default().loc;
        }
        let th = decoration::titlebar_height(&self.config, w);
        if d.layout.get() != Layout::Free {
            let f = self.wm_layout_frame(w, d.layout.get(), output);
            return (f.loc.x, f.loc.y + th).into();
        }
        let area = self.work_area(output);
        let size = w.geometry().size;
        let frame = Size::from((size.w, size.h + th));
        use crate::protocols::plasma_shell::{Placement, placement};
        let loc = match placement(w) {
            Some(Placement::At(p)) => p,
            // KWin's `keepInArea` after placing it at the pointer.
            Some(Placement::UnderCursor) => {
                let p = self.pointer.current_location().to_i32_round::<i32>();
                let x = p.x.min(area.loc.x + area.size.w - frame.w).max(area.loc.x);
                let y = p.y.min(area.loc.y + area.size.h - frame.h).max(area.loc.y);
                (x, y).into()
            }
            // An X11 window that asked for a position (xwayland.rs).
            None => self
                .wm_x11_requested_frame(w, frame, th)
                .unwrap_or_else(|| self.wm_initial_frame_loc(w, frame, area)),
        };
        (loc.x, loc.y + th).into()
    }

    /// A window went away: forget it and give focus to the most recent one.
    pub fn wm_unmanage(&mut self, w: &Window) {
        self.fx_window_closed(w);
        self.wm_ping_window_gone(w);
        self.wm_action_prompt_quit(w);
        let was_active = self.active_window.as_ref() == Some(w);
        let outputs = self.space.outputs_for_element(w);
        self.space.unmap_elem(w);
        let known = self.wm.stack.contains(w);
        self.wm.stack.retain(|x| x != w);
        self.wm.mru.retain(|x| x != w);
        self.wm.hidden.retain(|x| x != w);
        if self.wm.hover.as_ref().is_some_and(|(x, _)| x == w) {
            self.wm.hover = None;
        }
        if self.wm.pressed.as_ref().is_some_and(|(x, _)| x == w) {
            self.wm.pressed = None;
        }
        if self.wm.last_click.as_ref().is_some_and(|(x, _)| x == w) {
            self.wm.last_click = None;
        }
        if self.wm.delayed_raise.as_ref() == Some(w) {
            self.wm.delayed_raise = None;
        }
        if known {
            self.ipc_window_removed(window_id(w));
        }
        if was_active {
            self.active_window = None;
            self.ipc_active_window_changed();
            self.wm_focus_fallback();
        }
        for o in outputs {
            self.queue_redraw(&o);
        }
        self.wm_dock_window_closed(w);
        self.wm_switcher_refresh();
        self.wm_overview_refresh();
    }

    /// The window (managed or not yet mapped) of an xdg toplevel.
    pub fn wm_xdg_window(&self, surface: &ToplevelSurface) -> Option<Window> {
        self.wm_window_for_toplevel(surface.wl_surface())
            .or_else(|| {
                self.pending_windows
                    .iter()
                    .find(|w| w.toplevel() == Some(surface))
                    .cloned()
            })
    }

    pub fn wm_xdg_maximize(&mut self, surface: ToplevelSurface, on: bool) {
        match self.wm_xdg_window(&surface) {
            Some(w) => self.wm_set_maximized(&w, on),
            None => {
                if surface.is_initial_configure_sent() {
                    surface.send_configure();
                }
            }
        }
    }

    pub fn wm_xdg_fullscreen(
        &mut self,
        surface: ToplevelSurface,
        on: bool,
        output: Option<WlOutput>,
    ) {
        let output = output.as_ref().and_then(Output::from_resource);
        match self.wm_xdg_window(&surface) {
            Some(w) => self.wm_set_fullscreen(&w, on, output),
            None => {
                if surface.is_initial_configure_sent() {
                    surface.send_configure();
                }
            }
        }
    }

    pub fn wm_xdg_minimize(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.wm_window_for_toplevel(surface.wl_surface()) {
            self.wm_set_minimized(&w, true);
        }
    }

    /// `xdg_toplevel.resize`: allowed while the click that asked for it is
    /// still held on the client.
    pub fn wm_xdg_resize(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        edges: Edges,
    ) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let Some(w) = self.wm_window_for_toplevel(surface.wl_surface()) else {
            return;
        };
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start) = pointer.grab_start_data() else {
            return;
        };
        self.wm_start_resize(w, edges, start, serial);
    }

    /// `xdg_toplevel.show_window_menu`: the shell shows the menu.
    pub fn wm_xdg_window_menu(&mut self, surface: ToplevelSurface, location: Point<i32, Logical>) {
        if let Some(w) = self.wm_window_for_toplevel(surface.wl_surface()) {
            let loc = self.wm_loc(&w) + location;
            self.wm_show_window_menu(&w, loc);
        }
    }

    /// Asks the shell to show the window operations menu for `w` at `at`.
    pub fn wm_show_window_menu(&mut self, w: &Window, at: Point<i32, Logical>) {
        let event = Event::WindowMenu {
            id: window_id(w),
            x: at.x,
            y: at.y,
            fixed_size: !self.wm_resizable(w) || WmData::get(w).fullscreen.get(),
            no_border_fixed: self.wm_rules_decoration_forced(w),
            shortcut_fixed: self.wm_rules_shortcut_forced(w),
        };
        self.ipc_broadcast(&event);
    }

    /// A free frame for a window whose saved one is unusable (it was
    /// maximized or fullscreen before it was ever free): 60 % of the work
    /// area, centred.
    pub fn wm_default_frame(&self, output: &Output) -> Rectangle<i32, Logical> {
        let a = self.work_area(output);
        let (w, h) = (a.size.w * 3 / 5, a.size.h * 3 / 5);
        Rectangle::new(
            (a.loc.x + (a.size.w - w) / 2, a.loc.y + (a.size.h - h) / 2).into(),
            (w, h).into(),
        )
    }
}
