//! Input protocols: tablets (tablet-v2), pointer constraints and relative
//! motion, pointer gestures, keyboard shortcut inhibition, virtual keyboard
//! and pointer (wlr), input methods and text input, and dwell click.
//!
//! Every relative motion (libinput, the virtual pointer) goes through
//! [`State::pointer_motion_relative`], so constraints and relative events
//! apply alike.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use smithay::backend::input::{
    Axis, AxisSource, ButtonState, Event, GestureBeginEvent, GestureEndEvent,
    GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _, InputBackend, InputEvent,
    TabletToolDescriptor,
};
use smithay::input::pointer::{
    AxisFrame, CursorImageStatus, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
    GestureSwipeEndEvent, GestureSwipeUpdateEvent, PointerHandle, RelativeMotionEvent,
};
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols_wlr::virtual_pointer::v1::server::{
    zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_pointer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::input_method::{InputMethodHandler, PopupSurface};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
    KeyboardShortcutsInhibitorSeat,
};
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::tablet_manager::TabletSeatHandler;
use smithay::{
    delegate_input_method_manager, delegate_keyboard_shortcuts_inhibit,
    delegate_pointer_constraints, delegate_pointer_gestures, delegate_relative_pointer,
    delegate_tablet_manager, delegate_text_input_manager, delegate_virtual_keyboard_manager,
};

use crate::state::State;

/// The pointer must rest this long before a dwell click (GNOME's default).
const DWELL_DELAY: Duration = Duration::from_millis(1200);
/// Moving less than this (logical px) from the last dwell click does not
/// arm another one.
const DWELL_THRESHOLD: f64 = 10.0;

/// Dwell click (`Request::SetDwellClick`): a left click where the pointer
/// comes to rest. One lazy timer, as for idle: motion
/// only records the time; the timer re-arms itself to the last motion plus
/// the delay, so a resting pointer costs no wakeups.
#[derive(Debug, Default)]
pub struct Dwell {
    enabled: bool,
    /// Moved far enough since the last dwell click to click again.
    armed: bool,
    last_motion: Option<Instant>,
    clicked_at: Option<Point<f64, Logical>>,
    timer: Option<RegistrationToken>,
}

impl TabletSeatHandler for State {
    /// A tool's cursor is drawn as the pointer's (one cursor on screen).
    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.cursor.status = image;
        self.queue_redraw_pointer_output();
    }
}
delegate_tablet_manager!(State);
delegate_relative_pointer!(State);
delegate_pointer_gestures!(State);
delegate_text_input_manager!(State);
delegate_virtual_keyboard_manager!(State);

impl State {
    /// `zwp_text_input_manager_v3` only while an input method
    /// (`zwp_input_method_v2`: fcitx5, an on-screen keyboard) is
    /// connected: text input goes nowhere without one. KWin has
    /// text-input v2, which Qt prefers; with only v3 on offer, Qt 6.11's
    /// v3 client calls `disableSurface` for every window that takes focus
    /// on a widget without text input, before ever enabling it, and warns
    /// each time ("Trying to disable … but 0x0 is focused": 11 times in 18
    /// seconds from the user's Dolphin). Without the global Qt keeps its
    /// compose-key input context, as GTK keeps its own; clients take the
    /// global when it appears (Qt, GTK and Chromium follow the registry)
    /// and drop their text inputs when it goes.
    pub fn text_input_follow_input_method(&mut self) {
        use smithay::wayland::input_method::InputMethodSeat;
        use smithay::wayland::text_input::TextInputManagerState;
        let ime = self.seat.input_method().has_instance();
        if ime == self.protocols.text_input.is_some() {
            return;
        }
        if ime {
            tracing::info!("an input method connected: offering text input");
            self.protocols.text_input =
                Some(TextInputManagerState::new::<State>(&self.display_handle));
            return;
        }
        tracing::info!("the input method left: withdrawing text input");
        let Some(global) = self.protocols.text_input.take().map(|t| t.global()) else {
            return;
        };
        self.retire_global(global);
    }

    /// Relative pointer motion by `delta` (libinput, the virtual pointer):
    /// relative events for the focused client, then the constraint of the
    /// focused surface (locked: the pointer stays; confined: it slides along
    /// the region's edge), then the move.
    pub fn pointer_motion_relative(
        &mut self,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        utime: u64,
        time: u32,
    ) {
        let pointer = self.pointer.clone();
        let cur = pointer.current_location();
        let (under, hit) = self.under(cur);
        let takes = self.wm_takes_motion(&under);
        let mut locked = false;
        // Some(region) when confined; the region None means the surface.
        let mut confined = None;
        if let Some((surface, origin)) = &hit {
            self.constraint_activate(surface, *origin, cur);
            with_pointer_constraint(surface, &pointer, |c| {
                let Some(c) = c.filter(|c| c.is_active()) else {
                    return;
                };
                match &*c {
                    PointerConstraint::Locked(_) => locked = true,
                    PointerConstraint::Confined(cf) => confined = Some(cf.region().cloned()),
                }
            });
        }
        if takes {
            pointer.relative_motion(
                self,
                hit.clone(),
                &RelativeMotionEvent {
                    delta,
                    delta_unaccel,
                    utime,
                },
            );
        }
        // `shakecursor` watches device motion; a constrained pointer is
        // the client's.
        let constrained = locked || confined.is_some();
        self.wm_shake_motion(
            self.clamp_to_outputs(cur + delta),
            utime / 1000,
            constrained,
        );
        if locked {
            if takes {
                pointer.frame(self);
            }
            return;
        }
        let mut pos = self.clamp_to_outputs(cur + delta);
        if let (Some(region), Some((surface, origin))) = (confined, &hit) {
            let inside = |state: &State, p: Point<f64, Logical>| {
                let on_surface = state.under(p).1.is_some_and(|(s, _)| &s == surface);
                on_surface
                    && region
                        .as_ref()
                        .is_none_or(|r| r.contains((p - *origin).to_i32_floor()))
            };
            let slide = [
                pos,
                Point::from((pos.x, cur.y)),
                Point::from((cur.x, pos.y)),
            ];
            match slide.into_iter().find(|&p| inside(self, p)) {
                Some(p) if p != cur => pos = p,
                _ => {
                    if takes {
                        pointer.frame(self);
                    }
                    return;
                }
            }
        }
        self.pointer_motion_to(pos, time);
    }

    /// Activates the constraint of `surface` (at `origin`) when the pointer
    /// at `pos` is in its region and the surface's client has the keyboard:
    /// a window in the background cannot take the pointer.
    fn constraint_activate(
        &mut self,
        surface: &WlSurface,
        origin: Point<f64, Logical>,
        pos: Point<f64, Logical>,
    ) {
        let focused_client = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .and_then(|f| f.wl_surface().and_then(|s| s.client()));
        if focused_client.is_none() || focused_client != surface.client() {
            return;
        }
        if self
            .protocols
            .input_released
            .as_ref()
            .is_some_and(|r| r.client() == surface.client())
        {
            return;
        }
        let pointer = self.pointer.clone();
        with_pointer_constraint(surface, &pointer, |c| {
            if let Some(c) = c.filter(|c| !c.is_active())
                && c.region()
                    .is_none_or(|r| r.contains((pos - origin).to_i32_floor()))
            {
                c.activate();
            }
        });
    }

    /// Hook (input.rs, the catch-all arm): the events the core does not
    /// handle itself. Gestures go to the client under the pointer.
    pub fn protocols_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        let pointer = self.pointer.clone();
        match event {
            InputEvent::GestureSwipeBegin { event } => pointer.gesture_swipe_begin(
                self,
                &GestureSwipeBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            ),
            InputEvent::GestureSwipeUpdate { event } => pointer.gesture_swipe_update(
                self,
                &GestureSwipeUpdateEvent {
                    time: event.time_msec(),
                    delta: event.delta(),
                },
            ),
            InputEvent::GestureSwipeEnd { event } => pointer.gesture_swipe_end(
                self,
                &GestureSwipeEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            ),
            InputEvent::GesturePinchBegin { event } => pointer.gesture_pinch_begin(
                self,
                &GesturePinchBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            ),
            InputEvent::GesturePinchUpdate { event } => pointer.gesture_pinch_update(
                self,
                &GesturePinchUpdateEvent {
                    time: event.time_msec(),
                    delta: event.delta(),
                    scale: event.scale(),
                    rotation: event.rotation(),
                },
            ),
            InputEvent::GesturePinchEnd { event } => pointer.gesture_pinch_end(
                self,
                &GesturePinchEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            ),
            InputEvent::GestureHoldBegin { event } => pointer.gesture_hold_begin(
                self,
                &GestureHoldBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    fingers: event.fingers(),
                },
            ),
            InputEvent::GestureHoldEnd { event } => pointer.gesture_hold_end(
                self,
                &GestureHoldEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                    cancelled: event.cancelled(),
                },
            ),
            _ => {}
        }
    }

    /// Hook (key filter): the focused surface holds an active shortcut
    /// inhibitor (a VM viewer, a remote desktop) or an Xwayland keyboard
    /// grab (`xwayland_grab.rs`), so compositor shortcuts pass through to
    /// it. VT switching still works.
    pub fn shortcuts_inhibited(&self) -> bool {
        let Some(surface) = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .and_then(|f| f.wl_surface().map(|s| s.into_owned()))
        else {
            return false;
        };
        self.seat
            .keyboard_shortcuts_inhibitor_for_surface(&surface)
            .is_some_and(|i| i.is_active())
            || (self.protocols.input_released.as_ref() != Some(&surface)
                && self.protocols.xwayland_grabs.holds(&surface))
    }

    /// `Action::ReleaseInputCapture` (Meta+Shift+Esc, KWin's "Disable
    /// Active Input Capture"): the focused surface stops capturing input
    /// until it loses the keyboard. Its shortcut inhibitor is made inactive
    /// (the protocol's way for a compositor to take shortcuts back) and its
    /// pointer lock or confinement is lifted and not re-applied meanwhile.
    pub fn release_input_capture(&mut self) {
        let Some(surface) = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .and_then(|f| f.wl_surface().map(|s| s.into_owned()))
        else {
            return;
        };
        if let Some(i) = self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface) {
            i.inactivate();
        }
        let pointer = self.pointer.clone();
        // Constraints sit on the surface under the pointer, which may be a
        // subsurface of the focused one: lift any of the client's.
        let mut lifted = vec![surface.clone()];
        if let (_, Some((under, _))) = self.under(pointer.current_location())
            && under.client() == surface.client()
        {
            lifted.push(under);
        }
        for s in &lifted {
            with_pointer_constraint(s, &pointer, |c| {
                if let Some(c) = c.filter(|c| c.is_active()) {
                    c.deactivate();
                }
            });
        }
        self.protocols.input_released = Some(surface);
        tracing::info!("input capture released");
    }

    /// Hook (`seat.rs`, keyboard focus changed): a released surface that
    /// lost the keyboard may capture again when it gets it back.
    pub fn input_capture_focus_changed(&mut self, focused: Option<&WlSurface>) {
        let Some(released) = &self.protocols.input_released else {
            return;
        };
        if focused.and_then(|f| f.client()) == released.client() {
            return;
        }
        if let Some(i) = self.seat.keyboard_shortcuts_inhibitor_for_surface(released) {
            i.activate();
        }
        self.protocols.input_released = None;
    }

    /// `Request::SetDwellClick`.
    pub fn set_dwell_click(&mut self, enabled: bool) {
        let dwell = &mut self.protocols.dwell;
        dwell.enabled = enabled;
        dwell.armed = false;
        dwell.clicked_at = Some(self.pointer.current_location());
        if !enabled && let Some(token) = dwell.timer.take() {
            self.loop_handle.remove(token);
        }
    }

    /// Hook (`pointer_motion_to`): the pointer moved to `pos`.
    pub fn dwell_motion(&mut self, pos: Point<f64, Logical>) {
        let dwell = &mut self.protocols.dwell;
        if !dwell.enabled {
            return;
        }
        let now = Instant::now();
        dwell.last_motion = Some(now);
        if !dwell.armed {
            let d = dwell.clicked_at.map_or(f64::INFINITY, |c| {
                let v = pos - c;
                v.x.hypot(v.y)
            });
            dwell.armed = d > DWELL_THRESHOLD;
        }
        if dwell.armed && dwell.timer.is_none() {
            self.dwell_arm(now + DWELL_DELAY);
        }
    }

    fn dwell_arm(&mut self, at: Instant) {
        let res = self
            .loop_handle
            .insert_source(Timer::from_deadline(at), |_, _, state| {
                state.protocols.dwell.timer = None;
                state.dwell_fire(Instant::now());
                TimeoutAction::Drop
            });
        self.protocols.dwell.timer = res.map_err(|e| tracing::warn!("dwell timer: {e}")).ok();
    }

    fn dwell_fire(&mut self, now: Instant) {
        let dwell = &self.protocols.dwell;
        if !dwell.enabled || !dwell.armed {
            return;
        }
        let due = dwell.last_motion.map_or(now, |t| t + DWELL_DELAY);
        if now < due {
            // Moved since the timer was set: wait for the rest (P1).
            self.dwell_arm(due);
            return;
        }
        let pos = self.pointer.current_location();
        let dwell = &mut self.protocols.dwell;
        dwell.armed = false;
        dwell.clicked_at = Some(pos);
        let time = self.clock.now().as_millis();
        const BTN_LEFT: u32 = 0x110;
        self.on_button(BTN_LEFT, ButtonState::Pressed, time);
        self.on_button(BTN_LEFT, ButtonState::Released, time);
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        let pos = pointer.current_location();
        if let (_, Some((s, origin))) = self.under(pos)
            && &s == surface
        {
            self.constraint_activate(surface, origin, pos);
        }
    }

    /// Where a client draws its own cursor while locked: the pointer is
    /// put there (without motion events) so it reappears in place on unlock.
    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active =
            with_pointer_constraint(surface, pointer, |c| c.is_some_and(|c| c.is_active()));
        if !active {
            return;
        }
        // KWin honours only a hint inside the surface (`0 <= hint < size`).
        let size = smithay::wayland::compositor::with_states(surface, |s| {
            s.data_map
                .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
                .and_then(|d| d.lock().unwrap().surface_size())
        });
        let inside = size.is_some_and(|z| {
            (0.0..f64::from(z.w)).contains(&location.x) && (0.0..f64::from(z.h)).contains(&location.y)
        });
        if !inside {
            return;
        }
        if let (_, Some((s, origin))) = self.under(pointer.current_location())
            && &s == surface
        {
            let pos = self.clamp_to_outputs(origin + location);
            pointer.set_location(pos);
            self.cursor.output = self.output_at(pos);
        }
    }
}
delegate_pointer_constraints!(State);

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.protocols.shortcuts_inhibit
    }

    /// Granted at once, as KWin does: shortcuts come back when the surface
    /// loses the keyboard or drops the inhibitor.
    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        inhibitor.activate();
    }
}
delegate_keyboard_shortcuts_inhibit!(State);

impl InputMethodHandler for State {
    fn new_popup(&mut self, surface: PopupSurface) {
        if let Err(e) = self
            .popups
            .track_popup(smithay::desktop::PopupKind::from(surface))
        {
            tracing::warn!("input method popup: {e}");
        }
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if let Some(parent) = surface.get_parent().map(|p| p.surface.clone()) {
            let _ = smithay::desktop::PopupManager::dismiss_popup(
                &parent,
                &smithay::desktop::PopupKind::from(surface),
            );
        }
    }

    fn popup_repositioned(&mut self, _surface: PopupSurface) {}

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.space
            .elements()
            .find(|w| w.wl_surface().as_deref() == Some(parent))
            .map(|w| w.geometry())
            .unwrap_or_default()
    }
}
delegate_input_method_manager!(State);

// wlr virtual pointer (not in Smithay): what wtype-like tools, remote
// desktop servers and the tests use. Unsandboxed clients only.

/// Axis events of a virtual pointer, sent at its `frame`.
#[derive(Debug, Default)]
pub struct VirtualPointer {
    axis: Mutex<Option<AxisFrame>>,
    /// The output absolute motion maps to (None: the whole layout).
    output: Option<WlOutput>,
}

pub fn virtual_pointer_global(dh: &DisplayHandle) {
    dh.create_global::<State, ZwlrVirtualPointerManagerV1, _>(2, ());
}

impl GlobalDispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_virtual_pointer_manager_v1::Request;
        match request {
            Request::CreateVirtualPointer { id, .. } => {
                data_init.init(id, VirtualPointer::default());
            }
            Request::CreateVirtualPointerWithOutput { id, output, .. } => {
                data_init.init(
                    id,
                    VirtualPointer {
                        output,
                        ..Default::default()
                    },
                );
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

fn axis_of(axis: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match axis {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        _ => None,
    }
}

impl Dispatch<ZwlrVirtualPointerV1, VirtualPointer> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        data: &VirtualPointer,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use zwlr_virtual_pointer_v1::{Error, Request};
        let axis_frame = |time: u32, f: &dyn Fn(AxisFrame) -> AxisFrame| {
            let mut slot = data.axis.lock().unwrap_or_else(|e| e.into_inner());
            let frame = slot.take().unwrap_or_else(|| AxisFrame::new(time));
            *slot = Some(f(frame));
        };
        let bad_axis = || resource.post_error(Error::InvalidAxis, "invalid axis");
        match request {
            Request::Motion { time, dx, dy } => {
                state.idle_activity();
                let d = Point::from((dx, dy));
                state.pointer_motion_relative(d, d, u64::from(time) * 1000, time);
            }
            Request::MotionAbsolute {
                time,
                x,
                y,
                x_extent,
                y_extent,
            } => {
                if x_extent == 0 || y_extent == 0 {
                    return;
                }
                state.idle_activity();
                let area = state.virtual_pointer_area(data.output.as_ref());
                let Some(area) = area else { return };
                let pos = area.loc.to_f64()
                    + Point::from((
                        f64::from(x) * f64::from(area.size.w) / f64::from(x_extent),
                        f64::from(y) * f64::from(area.size.h) / f64::from(y_extent),
                    ));
                state.pointer_motion_to(pos, time);
            }
            Request::Button {
                time,
                button,
                state: s,
            } => {
                state.idle_activity();
                let s = match s {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => ButtonState::Pressed,
                    _ => ButtonState::Released,
                };
                state.on_button(button, s, time);
            }
            Request::Axis { time, axis, value } => match axis_of(axis) {
                Some(a) => axis_frame(time, &|f| f.value(a, value)),
                None => bad_axis(),
            },
            Request::AxisSource { axis_source } => {
                let source = match axis_source {
                    WEnum::Value(wl_pointer::AxisSource::Wheel) => AxisSource::Wheel,
                    WEnum::Value(wl_pointer::AxisSource::Finger) => AxisSource::Finger,
                    WEnum::Value(wl_pointer::AxisSource::Continuous) => AxisSource::Continuous,
                    WEnum::Value(wl_pointer::AxisSource::WheelTilt) => AxisSource::WheelTilt,
                    _ => {
                        resource.post_error(Error::InvalidAxisSource, "invalid axis source");
                        return;
                    }
                };
                axis_frame(0, &|f| f.source(source));
            }
            Request::AxisStop { time, axis } => match axis_of(axis) {
                Some(a) => axis_frame(time, &|f| f.stop(a)),
                None => bad_axis(),
            },
            Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => match axis_of(axis) {
                Some(a) => axis_frame(time, &|f| f.value(a, value).v120(a, discrete * 120)),
                None => bad_axis(),
            },
            Request::Frame => {
                let frame = data.axis.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(frame) = frame {
                    state.idle_activity();
                    let pointer = state.pointer.clone();
                    pointer.axis(state, frame);
                    pointer.frame(state);
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl State {
    /// Where a virtual pointer's absolute motion maps: its output, or the
    /// bounding box of all outputs.
    fn virtual_pointer_area(&self, output: Option<&WlOutput>) -> Option<Rectangle<i32, Logical>> {
        if let Some(wl) = output {
            let o = smithay::output::Output::from_resource(wl)?;
            return self.space.output_geometry(&o);
        }
        self.layout_box()
    }
}
