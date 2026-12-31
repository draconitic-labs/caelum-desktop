//! wl_seat, keyboard focus targets, the clipboard (data device) and the
//! primary selection.

use std::borrow::Cow;

use smithay::backend::input::KeyState;
use smithay::desktop::{LayerSurface, PopupKind, Window, WindowSurface};
use smithay::input::dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source};
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::input::pointer::{CursorImageStatus, Focus};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Point, Serial};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::selection::data_device::{
    DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, set_data_device_focus,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
};
use smithay::{delegate_data_device, delegate_primary_selection, delegate_seat};

use crate::state::State;

/// What can hold keyboard focus. An enum (not a bare `WlSurface`) because an
/// X11 window's focus also sets X input focus: the Xwayland work adds an
/// arm through `Window`'s X11 variant.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Window(Window),
    Layer(LayerSurface),
    /// Boxed: a popup is ten times the size of the other variants.
    Popup(Box<PopupKind>),
    /// A session lock surface (`protocols::lock`).
    Lock(WlSurface),
}

impl KeyboardFocusTarget {
    fn surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            KeyboardFocusTarget::Window(w) => w.wl_surface(),
            KeyboardFocusTarget::Layer(l) => Some(Cow::Borrowed(l.wl_surface())),
            KeyboardFocusTarget::Popup(p) => Some(Cow::Borrowed(p.wl_surface())),
            KeyboardFocusTarget::Lock(s) => Some(Cow::Borrowed(s)),
        }
    }
}

impl IsAlive for KeyboardFocusTarget {
    fn alive(&self) -> bool {
        match self {
            KeyboardFocusTarget::Window(w) => w.alive(),
            KeyboardFocusTarget::Layer(l) => l.alive(),
            KeyboardFocusTarget::Popup(p) => p.alive(),
            KeyboardFocusTarget::Lock(s) => s.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.surface()
    }
}

impl From<Window> for KeyboardFocusTarget {
    fn from(w: Window) -> Self {
        KeyboardFocusTarget::Window(w)
    }
}

impl From<LayerSurface> for KeyboardFocusTarget {
    fn from(l: LayerSurface) -> Self {
        KeyboardFocusTarget::Layer(l)
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    fn from(p: PopupKind) -> Self {
        KeyboardFocusTarget::Popup(Box::new(p))
    }
}

/// Popup grabs turn the keyboard target into a pointer target.
impl From<KeyboardFocusTarget> for WlSurface {
    fn from(target: KeyboardFocusTarget) -> Self {
        match target {
            KeyboardFocusTarget::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(tl) => tl.wl_surface().clone(),
                // Only popup grabs convert, and their roots are xdg toplevels
                // or layers: X11 clients have no xdg popups.
                WindowSurface::X11(x) => {
                    x.wl_surface().expect("popup grab rooted at an X11 window")
                }
            },
            KeyboardFocusTarget::Layer(l) => l.wl_surface().clone(),
            KeyboardFocusTarget::Popup(p) => p.wl_surface().clone(),
            KeyboardFocusTarget::Lock(s) => s,
        }
    }
}

/// Runs `f` on the `KeyboardTarget` that stands for this focus target.
macro_rules! with_target {
    ($self:expr, $t:ident => $body:expr) => {
        match $self {
            KeyboardFocusTarget::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(tl) => {
                    let $t = tl.wl_surface();
                    $body
                }
                // X11Surface sets X input focus and forwards to its wl_surface.
                WindowSurface::X11(x) => {
                    let $t = x;
                    $body
                }
            },
            KeyboardFocusTarget::Layer(l) => {
                let $t = l.wl_surface();
                $body
            }
            KeyboardFocusTarget::Popup(p) => {
                let $t = p.wl_surface();
                $body
            }
            KeyboardFocusTarget::Lock(s) => {
                let $t = s;
                $body
            }
        }
    };
}

impl KeyboardTarget<State> for KeyboardFocusTarget {
    fn enter(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        with_target!(self, t => KeyboardTarget::enter(t, seat, data, keys, serial))
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        with_target!(self, t => KeyboardTarget::leave(t, seat, data, serial))
    }

    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        with_target!(self, t => KeyboardTarget::key(t, seat, data, key, state, serial, time))
    }

    fn modifiers(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        with_target!(self, t => KeyboardTarget::modifiers(t, seat, data, modifiers, serial))
    }
}

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, leds: smithay::input::keyboard::LedState) {
        self.backend.update_leds(leds);
        self.keystate_changed();
    }

    fn focus_changed(&mut self, seat: &Seat<State>, focused: Option<&KeyboardFocusTarget>) {
        let dh = &self.display_handle;
        let client = focused
            .and_then(|f| f.wl_surface())
            .and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
        if let Some(KeyboardFocusTarget::Window(w)) = focused {
            self.set_active_window(Some(w.clone()));
        }
        let surface = focused.and_then(|f| f.wl_surface()).map(|s| s.into_owned());
        self.input_capture_focus_changed(surface.as_ref());
    }

    fn cursor_image(&mut self, _seat: &Seat<State>, image: CursorImageStatus) {
        self.cursor.status = image;
        // Smithay calls this from inside pointer motion with the pointer
        // locked; this redraw reads the cursor's output, not the pointer.
        self.queue_redraw_pointer_output();
    }
}
delegate_seat!(State);

impl SelectionHandler for State {
    /// The text of a compositor-owned selection (`Request::SetClipboard`),
    /// or the marker of one an X11 client owns (xwayland.rs).
    type SelectionUserData = crate::protocols::clipboard::Offer;

    fn new_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<State>,
    ) {
        self.wm_xwayland_new_selection(ty, source.as_ref());
        self.clipboard_new_selection(ty, source);
    }

    fn send_selection(
        &mut self,
        ty: smithay::wayland::selection::SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<State>,
        user_data: &Self::SelectionUserData,
    ) {
        if self.wm_x11_owns(ty, user_data) {
            self.wm_xwayland_send_selection(ty, mime_type, fd);
        } else {
            self.clipboard_send(ty, mime_type, fd, user_data);
        }
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

/// A Wayland client's drag. Drags from X11 clients start in Smithay's
/// X11 WM (`xwm/dnd.rs`) and end in the same `DndGrabHandler` calls.
impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<State>,
        serial: Serial,
        type_: GrabType,
    ) {
        let dh = self.display_handle.clone();
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    return source.cancel();
                };
                let Some(start) = pointer.grab_start_data() else {
                    return source.cancel();
                };
                self.dnd_icon = icon;
                self.wm.screen_edges.dragging = true;
                // A drag out of a window clicked from behind leaves it
                // there, for the drop onto what is in front.
                self.wm.delayed_raise = None;
                self.toplevel_drag_started(&source);
                let grab = DnDGrab::new_pointer(&dh, start, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    return source.cancel();
                };
                let Some(start) = touch.grab_start_data() else {
                    return source.cancel();
                };
                self.dnd_icon = icon;
                let grab = DnDGrab::new_touch(&dh, start, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<State>,
        _location: Point<f64, Logical>,
    ) {
        self.dnd_icon = None;
        self.wm.screen_edges.dragging = false;
        self.toplevel_drag_ended();
        self.queue_redraw_pointer_output();
    }

    fn cancelled(&mut self, _seat: Seat<State>, _location: Point<f64, Logical>) {
        self.dnd_icon = None;
        self.wm.screen_edges.dragging = false;
        self.toplevel_drag_ended();
        self.queue_redraw_pointer_output();
    }
}
delegate_data_device!(State);

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}
delegate_primary_selection!(State);

impl State {
    /// Gives keyboard focus to `target`, unless a top or overlay layer surface
    /// holds exclusive keyboard interactivity, which keeps it.
    pub fn set_keyboard_focus(&mut self, target: Option<KeyboardFocusTarget>, serial: Serial) {
        let target = match self.exclusive_layer() {
            Some(layer) => Some(KeyboardFocusTarget::Layer(layer)),
            None => target.or_else(|| self.layer_before()),
        };
        // While locked only a lock surface may have the keyboard.
        let target = if self.is_locked() {
            self.lock_focus()
        } else {
            target
        };
        self.popup_grab_leave(target.as_ref());
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let now = keyboard.current_focus();
        if now != target {
            match (now, &target) {
                (Some(KeyboardFocusTarget::Layer(l)), Some(KeyboardFocusTarget::Layer(_)))
                    if l.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::OnDemand =>
                {
                    self.layer_before = Some(l);
                }
                (_, Some(KeyboardFocusTarget::Layer(_))) => {}
                _ => self.layer_before = None,
            }
            self.wm_x11_eavesdrop_focus(target.as_ref());
            keyboard.set_focus(self, target, serial);
        }
    }

    /// The surface that had the keyboard before a menu or popup took it: the
    /// desktop, whose menu closes on a name to type for a new folder.
    fn layer_before(&self) -> Option<KeyboardFocusTarget> {
        let l = self.layer_before.as_ref()?;
        (self.active_window.is_none() && l.alive() && l.can_receive_keyboard_focus())
            .then(|| KeyboardFocusTarget::Layer(l.clone()))
    }

    /// Makes `window` the active one: raised, activated, and reported.
    /// `None` deactivates every window (a click on the desktop).
    pub fn set_active_window(&mut self, window: Option<Window>) {
        self.set_active_window_raising(window, true);
    }

    /// [`State::set_active_window`]; `raise: false` leaves the stacking
    /// order alone (a click that raises on release, `wm::stacking`).
    pub fn set_active_window_raising(&mut self, window: Option<Window>, raise: bool) {
        if self.active_window == window {
            return;
        }
        let old = self.active_window.take();
        if let Some(o) = &old
            && o.set_activated(false)
            && let Some(tl) = o.toplevel()
        {
            tl.send_pending_configure();
        }
        if let Some(w) = &window {
            if raise {
                self.space.raise_element(w, true);
            }
            if let Some(tl) = w.toplevel() {
                tl.send_pending_configure();
            }
        }
        self.active_window = window;
        self.ipc_active_window_changed();
        let active = self.active_window.clone();
        self.wm_activated(old.as_ref(), active.as_ref(), raise);
        self.queue_redraw_all();
    }
}
