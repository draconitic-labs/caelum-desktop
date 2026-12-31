//! xdg-shell: toplevels and popups.
//!
//! A toplevel is created unmapped (`State::pending_windows`), configured on
//! its first commit and mapped when it commits its first buffer, so it can
//! be placed knowing its size. Placement, states and focus are `wm/`'s.

use smithay::delegate_xdg_shell;
use smithay::desktop::{
    PopupGrab, PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, Window,
    WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output,
};
use smithay::input::Seat;
use smithay::input::pointer::Focus;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgPopupSurfaceData, XdgShellHandler,
    XdgShellState, XdgToplevelSurfaceData,
};

use crate::seat::KeyboardFocusTarget;
use crate::shell::{SurfaceKind, WindowData};
use crate::state::State;
use crate::wm::WmData;

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn client_pong(&mut self, client: smithay::wayland::shell::xdg::ShellClient) {
        self.wm_pong(&client);
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = Window::new_wayland_window(surface.clone());
        WindowData::attach(&window);
        // Bound the client's initial size to the work area it will be placed in.
        if let Some(output) = self.output_at(self.pointer.current_location()) {
            let wa = self.work_area(&output);
            surface.with_pending_state(|s| s.bounds = Some(wa.size));
        }
        self.pending_windows.push(window);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.pending_windows
            .retain(|w| w.toplevel().is_some_and(|t| t != &surface));
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.wm_unmanage(&window);
        }
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.fx_popup_closed(&PopupKind::Xdg(surface));
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("tracking popup: {e}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: WlSeat, serial: Serial) {
        if Seat::<State>::from_resource(&seat).is_none() {
            return;
        }
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.wm_xdg_move(window, serial);
        }
    }

    fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let target: KeyboardFocusTarget = match self.surface_kind(&root) {
            SurfaceKind::Window(w) => w.into(),
            SurfaceKind::Layer(o) => {
                let map = layer_map_for_output(&o);
                match map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL) {
                    Some(l) => l.clone().into(),
                    None => return,
                }
            }
            SurfaceKind::Other => return,
        };
        let Ok(mut grab) = self.popups.grab_popup(target, kind, &seat, serial) else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                // The keyboard goes back in `popup_grab_ended`.
                grab.ungrab(PopupUngrabStrategy::All);
                self.popup_grab = Some(grab);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        self.popup_grab = Some(grab);
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.window_for_surface(surface.wl_surface()) {
            self.ipc_window_changed(&w);
            self.wm_title_changed(&w);
        }
    }

    // Window states and requests: wm/ (manage.rs).
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.wm_xdg_maximize(surface, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.wm_xdg_maximize(surface, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<WlOutput>) {
        self.wm_xdg_fullscreen(surface, true, output);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.wm_xdg_fullscreen(surface, false, None);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        self.wm_xdg_minimize(surface);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        edges: ResizeEdge,
    ) {
        self.wm_xdg_resize(surface, seat, serial, crate::wm::Edges::from(edges));
    }

    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
        location: Point<i32, Logical>,
    ) {
        self.wm_xdg_window_menu(surface, location);
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.window_for_surface(surface.wl_surface()) {
            self.wm_rules_class_changed(&w);
            self.ipc_window_changed(&w);
            self.wm_icons_ahead(&w);
        }
        // Most apps tell it before they show anything.
        let new = |w: &&Window| w.toplevel() == Some(&surface);
        if let Some(w) = self.pending_windows.iter().find(new) {
            self.wm_icons_ahead(w);
        }
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(w) = self.window_for_surface(surface.wl_surface()) {
            self.ipc_window_changed(&w);
        }
    }
}
delegate_xdg_shell!(State);

/// Sends initial configures and maps toplevels on their first buffer.
pub fn handle_commit(state: &mut State, surface: &WlSurface) {
    if let Some(idx) = state
        .pending_windows
        .iter()
        .position(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
    {
        let window = state.pending_windows[idx].clone();
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        let configured = with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .is_some_and(|d| d.lock().unwrap().initial_configure_sent)
        });
        if !configured {
            toplevel.send_configure();
            return;
        }
        window.on_commit();
        if has_buffer(surface) {
            state.pending_windows.remove(idx);
            state.map_window(window);
        }
        return;
    }
    // A mapped toplevel without a buffer is unmapped: its client hid it, or
    // takes it down before destroying it, and must not get the keyboard
    // back meanwhile. It starts over, as xdg-shell has it, as a new one.
    if !has_buffer(surface)
        && let Some(window) = state.wm_window_for_toplevel(surface)
        && let Some(toplevel) = window.toplevel()
    {
        state.wm_unmanage(&window);
        toplevel.with_pending_state(|s| {
            s.states = Default::default();
            s.size = None;
            s.fullscreen_output = None;
        });
        state.new_toplevel(toplevel.clone());
        return;
    }
    if let Some(PopupKind::Xdg(popup)) = state.popups.find_popup(surface) {
        let configured = with_states(surface, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .is_some_and(|d| d.lock().unwrap().initial_configure_sent)
        });
        if !configured && let Err(e) = popup.send_configure() {
            tracing::warn!("initial popup configure: {e}");
        }
        // Its first buffer: it shows (KWin's `windowAdded`).
        if has_buffer(surface) && with_states(surface, |s| s.data_map.insert_if_missing(|| FxShown))
        {
            state.fx_popup_added(crate::wm::fx::Key::Surface(surface.clone()));
        }
    }
}

/// Marks a popup surface that has shown once.
struct FxShown;

fn has_buffer(surface: &WlSurface) -> bool {
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
        s.buffer().is_some()
    })
    .unwrap_or(false)
}

impl State {
    /// The keyboard goes to `target`: an open menu of anything else closes,
    /// as KWin's `PopupInputFilter` closes popups when a window is
    /// activated. Smithay's popup grab ignores focus changes, so the menu
    /// would keep the keys, and its window would become active again when
    /// it closed. The pointer's grab ends with this pass of the event loop
    /// (`popup_grab_ended`): the keyboard may change hands from inside a
    /// pointer grab, which holds the pointer.
    pub fn popup_grab_leave(&mut self, target: Option<&KeyboardFocusTarget>) {
        let Some(grab) = self.popup_grab.as_mut() else {
            return;
        };
        if grab.keyboard_grab_start_data().focus.as_ref() == target {
            return;
        }
        grab.ungrab(PopupUngrabStrategy::All);
        let serial = grab.serial();
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.has_grab(serial)
        {
            keyboard.unset_grab(self);
        }
    }

    /// After each pass of the event loop: once no menu holds the grab, it
    /// comes off the seat, and the keyboard goes back to the window the
    /// menu belonged to, unless it went elsewhere (`popup_grab_leave`).
    /// Smithay ends the grab at the next input event instead, which leaves
    /// the window without the keyboard until then, and loses that event if
    /// it is a pointer motion.
    pub fn popup_grab_ended(&mut self) {
        let root = |g: &PopupGrab<State>| g.keyboard_grab_start_data().focus.clone();
        let Some(grab) = self
            .popup_grab
            .take_if(|g| g.has_ended() || g.current_grab() == root(g))
        else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.has_grab(grab.serial())
        {
            // Before the pointer's grab, which would put the keyboard on
            // the window whatever else wants it.
            keyboard.unset_grab(self);
            // A panel that takes no keyboard leaves it to the active window.
            let takes = |r: &KeyboardFocusTarget| match r {
                KeyboardFocusTarget::Layer(l) => l.alive() && l.can_receive_keyboard_focus(),
                r => r.alive(),
            };
            let active = || self.active_window.clone().map(KeyboardFocusTarget::from);
            let target = root(&grab).filter(takes).or_else(active);
            self.set_keyboard_focus(target, serial);
        }
        let pointer = self.pointer.clone();
        if pointer.has_grab(grab.serial()) {
            let time = self.clock.now().as_millis();
            pointer.unset_grab(self, serial, time);
        }
    }

    /// Places a toplevel that just committed its first buffer, maps it and
    /// focuses it (KWin's placement and rules: `wm::manage`).
    pub fn map_window(&mut self, window: Window) {
        self.wm_map(window);
    }

    /// Keeps a popup on the screen, clear of the panels.
    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        // The constraint rectangle in the root surface's coordinates.
        let target: Rectangle<i32, Logical> = match self.surface_kind(&root) {
            SurfaceKind::Window(w) => {
                let Some(geo) = self.space.element_geometry(&w) else {
                    return;
                };
                // KWin's `XdgPopupWindow`: clear of the panels, which are
                // drawn over a window's menus, unless the window is
                // fullscreen, over the panels itself.
                let Some(output) = self.wm_output_of(&w) else {
                    return;
                };
                let mut area = match WmData::get(&w).fullscreen.get() {
                    true => self.space.output_geometry(&output).unwrap_or_default(),
                    false => self.work_area(&output),
                };
                area.loc -= geo.loc;
                area
            }
            SurfaceKind::Layer(o) => {
                let map = layer_map_for_output(&o);
                let Some(layer) = map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL) else {
                    return;
                };
                let Some(lgeo) = map.layer_geometry(layer) else {
                    return;
                };
                let size = self
                    .space
                    .output_geometry(&o)
                    .map(|g| g.size)
                    .unwrap_or_default();
                Rectangle::new(Point::from((0, 0)) - lgeo.loc, size)
            }
            SurfaceKind::Other => return,
        };
        let mut target = target;
        target.loc -= get_popup_toplevel_coords(&kind);
        popup.with_pending_state(|s| s.geometry = s.positioner.get_unconstrained_geometry(target));
    }
}
