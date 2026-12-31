//! Input routing: keyboard to the focused surface, pointer to the surface
//! under it and click-to-focus; title bars, borders, moves and resizes
//! are window management's (`wm::pointer`, `wm::grabs`).
//!
//! Backend-generic over Smithay's `InputBackend`, so winit and libinput share it.

use caelum_config::Action;
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
    KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::desktop::{LayerSurface, PopupGrab, Window, WindowSurfaceType, layer_map_for_output};
use smithay::input::keyboard::{FilterResult, Keycode};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial};
use smithay::wayland::shell::wlr_layer::Layer;

use crate::protocols::remote::PHYSICAL;
use crate::seat::KeyboardFocusTarget;
use crate::shell::decoration::{self, Part};
use crate::state::State;
use crate::wm::keys::Filter;

/// `BTN_LEFT` from linux/input-event-codes.h.
pub const BTN_LEFT: u32 = 0x110;

/// The surface to focus and its origin in global coordinates.
pub type SurfaceHit = Option<(WlSurface, Point<f64, Logical>)>;

/// What is under a point of the global layout.
#[derive(Debug, Clone)]
pub enum Under {
    Layer(LayerSurface),
    Window(Window),
    Titlebar(Window, Part),
    Nothing,
}

/// A key the compositor keeps.
enum Intercepted {
    Action(Action),
    /// A VT switch key, and whether it was pressed (acted on) or released.
    Vt(i32, bool),
    /// `Terminate_Server`: end the session (pressed or released).
    Quit(bool),
    /// Handled by the WM (`wm::keys`), nothing more to do.
    Kept,
    /// Taken by the on-screen picker (protocols/picker.rs).
    Picker,
    /// A window's own shortcut: activate it (`wm/window_keys.rs`).
    Activate(Window),
}

/// XKB's `Terminate_Server` keysym.
const TERMINATE_SERVER: u32 = 0xfed5;

/// `XF86Switch_VT_1..12` → 1..12.
fn switch_vt(keysym: u32) -> Option<i32> {
    const VT_1: u32 = 0x1008_fe01;
    (VT_1..VT_1 + 12)
        .contains(&keysym)
        .then(|| (keysym - VT_1 + 1) as i32)
}

impl State {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        crate::stats::part("input");
        self.idle_activity();
        match event {
            InputEvent::Keyboard { event } => self.on_key::<I>(event),
            InputEvent::PointerMotion { event } => self.pointer_motion_relative(
                event.delta(),
                event.delta_unaccel(),
                event.time(),
                event.time_msec(),
            ),
            // Absolute devices (RustDesk's uinput mouse, a VM tablet) span
            // the whole layout, as in KWin: the device's range is the
            // bounding box of all outputs.
            InputEvent::PointerMotionAbsolute { event } => {
                let Some(geo) = self.layout_box() else {
                    return;
                };
                let pos = event.position_transformed(geo.size) + geo.loc.to_f64();
                let pos = self.clamp_to_outputs(pos);
                self.wm_shake_motion(pos, event.time() / 1000, false);
                self.pointer_motion_to(pos, event.time_msec());
            }
            InputEvent::PointerButton { event } => {
                self.on_button(event.button_code(), event.state(), event.time_msec())
            }
            InputEvent::PointerAxis { event } => self.on_axis::<I>(event),
            other => self.protocols_input_event(other),
        }
    }

    fn on_key<I: InputBackend>(&mut self, event: I::KeyboardKeyEvent) {
        let key_state = event.state();
        let code = event.key_code();
        // Merged with remote sources (protocols/remote.rs).
        let pressed = key_state == KeyState::Pressed;
        if !self
            .protocols
            .remote
            .keys
            .step(code.raw(), PHYSICAL, pressed)
        {
            return;
        }
        self.key_input(code, key_state, Event::time_msec(&event));
    }

    /// A key reaches the seat: shortcuts first, then the focused client.
    pub(crate) fn key_input(&mut self, code: Keycode, key_state: KeyState, time: u32) {
        if key_state == KeyState::Pressed {
            self.wm_x11_user_press();
        }
        let serial = SERIAL_COUNTER.next_serial();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // Whether X11 clients see the key too (`wm_x11_eavesdrop`).
        let mut eavesdrop = false;
        let action = keyboard.input::<Intercepted, _>(
            self,
            code,
            key_state,
            serial,
            time,
            |state, mods, keysym| {
                // Ctrl+Alt+F1..F12: the keymap turns them into XF86Switch_VT_n.
                let sym = keysym.modified_sym().raw();
                let pressed = key_state == KeyState::Pressed;
                if let Some(vt) = switch_vt(sym) {
                    return FilterResult::Intercept(Intercepted::Vt(vt, pressed));
                }
                // Only produced with the XKB option terminate:ctrl_alt_bksp.
                if sym == TERMINATE_SERVER {
                    return FilterResult::Intercept(Intercepted::Quit(pressed));
                }
                if state.picker_key(sym, pressed) {
                    return FilterResult::Intercept(Intercepted::Picker);
                }
                // Shortcuts: while locked only those the lock screen
                // allows, none for a surface that inhibits them.
                match state.wm_filter_key(mods, &keysym, key_state) {
                    Filter::Run(a) => FilterResult::Intercept(Intercepted::Action(a)),
                    Filter::Activate(w) => FilterResult::Intercept(Intercepted::Activate(w)),
                    Filter::Keep => FilterResult::Intercept(Intercepted::Kept),
                    Filter::Forward => {
                        eavesdrop = crate::xwayland::eavesdrops(
                            state.config.input.xwayland.eavesdrops,
                            sym,
                            mods.ctrl || mods.alt || mods.logo,
                        );
                        FilterResult::Forward
                    }
                }
            },
        );
        self.keystate_changed();
        if action.is_none() {
            self.wm_x11_eavesdrop(code, key_state, serial, time, eavesdrop);
        }
        match action {
            Some(Intercepted::Action(action)) => {
                if let Err(e) = self.run_shortcut(action) {
                    tracing::info!("shortcut: {e}");
                }
            }
            Some(Intercepted::Activate(w)) => self.wm_activate(&w),
            Some(Intercepted::Vt(vt, true)) => self.backend.change_vt(vt),
            Some(Intercepted::Quit(true)) => {
                tracing::info!("Terminate_Server: quitting");
                self.loop_signal.stop();
            }
            Some(
                Intercepted::Vt(_, false)
                | Intercepted::Quit(false)
                | Intercepted::Kept
                | Intercepted::Picker,
            )
            | None => {}
        }
    }

    /// The bounding box of all outputs in the global layout.
    pub(crate) fn layout_box(&self) -> Option<Rectangle<i32, Logical>> {
        self.outputs
            .iter()
            .filter_map(|o| self.space.output_geometry(&o.output))
            .reduce(|a, b| a.merge(b))
    }

    pub(crate) fn clamp_to_outputs(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return self.pointer.current_location();
        }
        if self.space.output_under(pos).next().is_some() {
            return pos;
        }
        nearest_on_outputs(
            pos,
            self.space.outputs().filter_map(|o| self.space.output_geometry(o)),
        )
        .unwrap_or(pos)
    }

    /// KWin's `updateAfterScreenChange`: when outputs change and the pointer
    /// is on none of them, it goes to the centre of the nearest one.
    pub fn pointer_after_outputs_changed(&mut self) {
        let pos = self.pointer.current_location();
        let near = self.clamp_to_outputs(pos);
        if near == pos {
            return;
        }
        let Some(g) = self.output_at(near).and_then(|o| self.space.output_geometry(&o)) else {
            return;
        };
        let g = g.to_f64();
        let time = self.clock.now().as_millis();
        self.pointer_motion_to(g.loc + g.size.downscale(2.0), time);
    }

    /// Moves the pointer to `pos`, updating focus and the cursor's outputs.
    /// Every pointer motion comes here, so a position off the outputs
    /// (from any client or device) is confined first.
    pub fn pointer_motion_to(&mut self, pos: Point<f64, Logical>, time: u32) {
        let pos = self.clamp_to_outputs(pos);
        self.toplevel_drag_motion(pos);
        let old = self.output_at(self.pointer.current_location());
        let serial = SERIAL_COUNTER.next_serial();
        self.cursor.output = self.output_at(pos);
        let (under, focus) = self.under(pos);
        let focus = self.wm_x11_after_click(focus);
        self.wm_hover(&under, pos);
        let pointer = self.pointer.clone();
        if focus == self.pointer_hit && !pointer.is_grabbed() && !self.wm_takes_motion(&under) {
            pointer.set_location(pos);
        } else {
            self.pointer_hit = focus.clone();
            pointer.motion(
                self,
                focus,
                &MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
        self.dwell_motion(pos);
        self.wm_screen_edges_motion(pos);
        self.osd_pointer(pos);
        let new = self.output_at(pos);
        if self.wm.zoom() > 1.0 {
            // Zoom follows the pointer on every output.
            self.queue_redraw_all();
        } else {
            for o in [old, new].into_iter().flatten() {
                self.queue_redraw(&o);
            }
        }
        self.pointer_stale = false;
    }

    /// Gives the pointer to what is under it now, after the screen changed
    /// around a pointer that stands still: a window opened, closed, moved
    /// or was raised, a menu opened or closed, the desktop switched. Without
    /// it the wheel and the next click would go to the window that was there
    /// (KWin's `InputDeviceHandler::update`, blocked as it is while a button
    /// is down). Anything that changes what is under the pointer is drawn,
    /// so a redraw marks it stale, and the event loop's next pass looks.
    pub fn pointer_refresh(&mut self) {
        if !self.pointer_stale {
            return;
        }
        let pointer = self.pointer.clone();
        // An open menu's grab lets the pointer move among its client's
        // surfaces; a move, resize or drag follows the pointer by itself.
        let menu = |g: &PopupGrab<State>| pointer.has_grab(g.serial());
        if self.protocols.remote.buttons.any()
            || (pointer.is_grabbed() && !self.popup_grab.as_ref().is_some_and(menu))
        {
            return;
        }
        self.pointer_stale = false;
        let pos = pointer.current_location();
        let (under, hit) = self.under(pos);
        self.wm_hover_part(&under);
        // Between two X11 windows the X server moves a still pointer by
        // itself (and see `wm_x11_after_click`).
        let x11 = self.wm_x11_both(&hit, &self.pointer_hit);
        if hit == self.pointer_hit || x11 {
            return;
        }
        self.pointer_hit = hit.clone();
        let event = MotionEvent {
            location: pos,
            serial: SERIAL_COUNTER.next_serial(),
            time: self.clock.now().as_millis(),
        };
        pointer.motion(self, hit, &event);
        pointer.frame(self);
    }

    pub(crate) fn on_button(&mut self, button: u32, state: ButtonState, time: u32) {
        // Merged with remote sources (protocols/remote.rs).
        let pressed = state == ButtonState::Pressed;
        if self
            .protocols
            .remote
            .buttons
            .step(button, PHYSICAL, pressed)
        {
            self.button_input(button, state, time);
        }
    }

    /// A button reaches the seat: the picker, window management, then
    /// click-to-focus and the client under the pointer.
    pub(crate) fn button_input(&mut self, button: u32, state: ButtonState, time: u32) {
        if state == ButtonState::Pressed {
            self.wm_x11_user_press();
        }
        self.wm.screen_edges.held(state == ButtonState::Pressed);
        if self.picker_button(button, state == ButtonState::Pressed) {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        if self.wm_on_button(button, state, serial, time) {
            return;
        }
        let pointer = self.pointer.clone();
        if state == ButtonState::Pressed && !pointer.is_grabbed() && !self.is_locked() {
            let pos = pointer.current_location();
            let (under, _) = self.under(pos);
            match under {
                Under::Layer(layer) => {
                    if matches!(layer.layer(), Layer::Background | Layer::Bottom) {
                        // The desktop: like KWin, no window stays active.
                        self.set_active_window(None);
                    }
                    if layer.can_receive_keyboard_focus() {
                        self.set_keyboard_focus(Some(layer.into()), serial);
                    } else if matches!(layer.layer(), Layer::Background | Layer::Bottom) {
                        self.set_keyboard_focus(None, serial);
                    }
                }
                Under::Window(w) => self.wm_click_activate(&w, button, serial),
                // Title bars and borders: `wm_on_button`.
                Under::Titlebar(..) => {}
                Under::Nothing => {
                    self.set_active_window(None);
                    self.set_keyboard_focus(None, serial);
                }
            }
        }
        if state == ButtonState::Released
            && button == BTN_LEFT
            && let (Under::Window(w), _) = self.under(pointer.current_location())
        {
            self.wm_delayed_raise(&w);
        }
        let was_grabbed = pointer.is_grabbed();
        let clicked = pointer.grab_start_data().and_then(|d| d.focus);
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.wm_x11_eavesdrop_button(button, state == ButtonState::Pressed, serial, time);
        if was_grabbed && !pointer.is_grabbed() {
            // A grab ended: focus what is under the pointer now (a move
            // grab leaves focus stale, computed before the window moved).
            self.wm_x11_clicked(clicked);
            self.pointer_motion_to(pointer.current_location(), time);
        }
    }

    fn on_axis<I: InputBackend>(&mut self, event: I::PointerAxisEvent) {
        self.wm.keys.cancel_tap();
        let source = event.source();
        let amount = |axis| {
            event
                .amount(axis)
                .unwrap_or_else(|| event.amount_v120(axis).unwrap_or(0.0) * 15.0 / 120.0)
        };
        // KWin's per-device scroll factor; finger scrolling is a touchpad's.
        let input = &self.config.input;
        let factor = match source {
            AxisSource::Finger => input.touchpad.scroll_factor,
            _ => input.pointer.scroll_factor,
        }
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(1.0);
        let mut frame = AxisFrame::new(event.time_msec()).source(source);
        for axis in [Axis::Horizontal, Axis::Vertical] {
            let a = amount(axis) * factor;
            if a != 0.0 {
                frame = frame.value(axis, a);
                if let Some(v120) = event.amount_v120(axis) {
                    frame = frame.v120(axis, (v120 * factor) as i32);
                }
            }
            if source == AxisSource::Finger && event.amount(axis) == Some(0.0) {
                frame = frame.stop(axis);
            }
        }
        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Click-to-focus: raise, activate and give the keyboard to `window`,
    /// or to its modal dialog (KWin's `requestFocus`: a window waiting on a
    /// modal dialog passes the focus to it).
    pub fn focus_window(&mut self, window: &Window, serial: Serial) {
        self.focus_window_raising(window, serial, true);
    }

    /// [`State::focus_window`]; `raise: false` leaves the stacking order
    /// alone.
    pub fn focus_window_raising(&mut self, window: &Window, serial: Serial, raise: bool) {
        let modal = self.wm_find_modal(window);
        let window = modal.as_ref().unwrap_or(window);
        // X11 override-redirect windows (menus) are never activated, nor
        // Plasma's OSDs and tooltips (`plasma_shell.rs`).
        if window
            .x11_surface()
            .is_some_and(|x| x.is_override_redirect())
            || !crate::protocols::plasma_shell::takes_focus(window)
        {
            return;
        }
        // An X11 window that takes no input is only raised; a globally
        // active one is asked to take the focus (`xwayland.rs`, ICCCM).
        use crate::xwayland::X11Focus;
        match crate::xwayland::window_focus(window) {
            X11Focus::Never => {
                if raise {
                    self.wm_raise(window);
                }
                return;
            }
            X11Focus::Ask => {
                if raise {
                    self.wm_raise(window);
                }
                return self.wm_x11_ask_focus(window);
            }
            X11Focus::Give => self.wm.xwayland.take_focus = None,
        }
        // Active first: the keyboard focus would make it active raised
        // (`focus_changed`).
        self.set_active_window_raising(Some(window.clone()), raise);
        self.set_keyboard_focus(Some(KeyboardFocusTarget::Window(window.clone())), serial);
    }

    /// What is under `pos`, and the surface (with its origin in global
    /// coordinates) that should get pointer focus there.
    pub fn under(&self, pos: Point<f64, Logical>) -> (Under, SurfaceHit) {
        if self.is_locked() {
            return (Under::Nothing, self.lock_under(pos));
        }
        if self.picker_active() {
            return (Under::Nothing, None);
        }
        let Some(output) = self.space.output_under(pos).next() else {
            return (Under::Nothing, None);
        };
        // The overview and the switcher keep the pointer from clients
        // (`wm::overview`, `wm::switcher`).
        if self.wm.overview.is_some() || self.wm_switcher_contains(pos) {
            return (Under::Nothing, None);
        }
        let out_loc = self
            .space
            .output_geometry(output)
            .map(|g| g.loc)
            .unwrap_or_default();
        let map = layer_map_for_output(output);
        let local = pos - out_loc.to_f64();
        let in_layer = |l: &LayerSurface, kind: WindowSurfaceType| {
            let geo = map.layer_geometry(l)?;
            l.surface_under(local - geo.loc.to_f64(), kind)
                .map(|(s, p)| (s, (p + geo.loc + out_loc).to_f64()))
        };
        for l in map.layers_on(Layer::Overlay).rev() {
            if let Some(hit) = in_layer(l, WindowSurfaceType::ALL) {
                return (Under::Layer(l.clone()), Some(hit));
            }
        }
        for layer in [Layer::Top, Layer::Bottom, Layer::Background] {
            for l in map.layers_on(layer).rev() {
                if let Some(hit) = in_layer(l, WindowSurfaceType::POPUP) {
                    return (Under::Layer(l.clone()), Some(hit));
                }
            }
        }
        // Panels: each at its place among the windows (`wm::stacking`).
        let mut panels: Vec<&LayerSurface> = map.layers_on(Layer::Top).collect();
        panels.sort_by_key(|l| std::cmp::Reverse(crate::wm::stacking::layer_stamp(l)));
        let mut panels = panels.into_iter().peekable();
        let panel = |l: &LayerSurface| {
            in_layer(l, WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE)
                .map(|hit| (Under::Layer(l.clone()), Some(hit)))
        };
        for w in self.space.elements().rev() {
            let key = crate::wm::stacking::panel_key(w);
            while let Some(l) = panels.next_if(|l| crate::wm::stacking::layer_stamp(l) > key) {
                if let Some(hit) = panel(l) {
                    return hit;
                }
            }
            // A window dragged along with a drag and drop is no drop target.
            if self.toplevel_drag_moving(w) {
                continue;
            }
            let Some(loc) = self.space.element_location(w) else {
                continue;
            };
            let render_loc = loc - w.geometry().loc;
            // The window's popups lie above its decoration.
            if let Some((s, p)) =
                w.surface_under(pos - render_loc.to_f64(), WindowSurfaceType::POPUP)
            {
                return (
                    Under::Window(w.clone()),
                    Some((s, (p + render_loc).to_f64())),
                );
            }
            let th = decoration::titlebar_height(&self.config, w);
            if th > 0 || decoration::shadow_only(w) {
                // The title bar and the resize band around the frame.
                let frame_pt = pos - Point::from((loc.x, loc.y - th)).to_f64();
                if let Some(part) = decoration::hit(&self.config, w, frame_pt) {
                    return (Under::Titlebar(w.clone(), part), None);
                }
            }
            // A shaped X11 window takes no pointer outside its bounding
            // shape (`wm::shape`).
            if let Some((s, p)) = w
                .surface_under(pos - render_loc.to_f64(), WindowSurfaceType::ALL)
                .filter(|_| crate::wm::shape::contains(w, pos - render_loc.to_f64()))
            {
                return (
                    Under::Window(w.clone()),
                    Some((s, (p + render_loc).to_f64())),
                );
            }
        }
        for l in panels {
            if let Some(hit) = panel(l) {
                return hit;
            }
        }
        for layer in [Layer::Bottom, Layer::Background] {
            for l in map.layers_on(layer).rev() {
                if let Some(hit) = in_layer(
                    l,
                    WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE,
                ) {
                    return (Under::Layer(l.clone()), Some(hit));
                }
            }
        }
        (Under::Nothing, None)
    }
}

/// KWin's confinement of a pointer position off every output
/// (`Workspace::outputAt`, `confineToBoundingBox`): the nearest output by
/// distance, the first on a tie, and the position clamped into its pixels
/// (`x .. x + w - 1`). None without outputs.
pub(crate) fn nearest_on_outputs(
    pos: Point<f64, Logical>,
    outputs: impl IntoIterator<Item = Rectangle<i32, Logical>>,
) -> Option<Point<f64, Logical>> {
    let mut best: Option<(f64, Point<f64, Logical>)> = None;
    for g in outputs {
        let g = g.to_f64();
        let (x0, y0) = (g.loc.x, g.loc.y);
        let (x1, y1) = ((x0 + g.size.w - 1.0).max(x0), (y0 + g.size.h - 1.0).max(y0));
        let c = Point::from((pos.x.clamp(x0, x1), pos.y.clamp(y0, y1)));
        let d = (c.x - pos.x).powi(2) + (c.y - pos.y).powi(2);
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c)
}

#[cfg(test)]
mod tests {
    use super::{nearest_on_outputs, switch_vt};
    use smithay::utils::{Logical, Point, Rectangle};

    /// Two 1280x800 outputs side by side and a third below the second.
    fn layout() -> Vec<Rectangle<i32, Logical>> {
        vec![
            Rectangle::new((0, 0).into(), (1280, 800).into()),
            Rectangle::new((1280, 0).into(), (1280, 800).into()),
            Rectangle::new((1280, 800).into(), (1280, 800).into()),
        ]
    }

    fn near(x: f64, y: f64) -> (f64, f64) {
        let p = nearest_on_outputs(Point::<f64, Logical>::from((x, y)), layout()).unwrap();
        (p.x, p.y)
    }

    #[test]
    fn pointer_confined_to_nearest_output() {
        // On an output: unchanged.
        assert_eq!(near(100.5, 20.25), (100.5, 20.25));
        // Far off every edge (a wrapped u32 from a virtual pointer).
        assert_eq!(near(4_294_967_196.0, 10.0), (2559.0, 10.0));
        assert_eq!(near(-1e12, -1e12), (0.0, 0.0));
        // Far below: the output below the second is nearer than the first.
        assert_eq!(near(100.0, 4_294_967_000.0), (1280.0, 1599.0));
        // The dead corner below the first output goes to the nearer one.
        assert_eq!(near(200.0, 1500.0), (200.0, 799.0));
        assert_eq!(near(1270.0, 1500.0), (1280.0, 1500.0));
        // Right and bottom edges are the last pixel, as in KWin.
        assert_eq!(near(2560.0, 1600.0), (2559.0, 1599.0));
        assert!(nearest_on_outputs(Point::<f64, Logical>::from((1.0, 1.0)), []).is_none());
    }

    #[test]
    fn vt_keysyms() {
        assert_eq!(switch_vt(0x1008_fe01), Some(1));
        assert_eq!(switch_vt(0x1008_fe0c), Some(12));
        assert_eq!(switch_vt(0x1008_fe0d), None);
        assert_eq!(switch_vt(0xffbe), None); // plain F1
    }
}
