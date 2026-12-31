//! Input from outside the hardware: Xwayland's XTEST and the portal's
//! remote-desktop sessions (over EIS, `eis.rs`, or as IPC requests). Proofs:
//! `proofs/RemoteInput.lean`.
//!
//! Every source shares the one seat with the physical devices. [`Held`]
//! merges their keys and buttons (R2): the seat gets a press when the first
//! source presses and a release when the last one lets go, so a key two
//! sources hold is never released under one of them, and a source that goes
//! away releases what it held instead of leaving it stuck.
//!
//! Touch points get seat ids of their own:
//! two sources that both use their slot 0 never share an id. The seat has
//! a touch device only while a grant includes touch, so programs on a
//! desktop without a touchscreen never see one otherwise.

use std::collections::HashMap;

use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{Keycode, Keysym, xkb};
use smithay::input::pointer::AxisFrame;
use smithay::input::touch::{DownEvent, MotionEvent as TouchMotionEvent, UpEvent};
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use caelum_ipc::RemoteInput;

use crate::state::State;

/// Where key and button events come from; 0 is the physical devices
/// together (libinput, winit, the virtual pointer, the dwell clicker).
pub type Source = u64;

/// The physical devices.
pub const PHYSICAL: Source = 0;

/// Who holds which keys (or buttons): `RemoteInput.step` as counts.
#[derive(Debug, Default)]
pub struct Held {
    /// (code, source) → presses that source holds.
    by_source: HashMap<(u32, Source), u32>,
    /// code → presses all sources hold.
    total: HashMap<u32, u32>,
}

impl Held {
    /// Records `source` pressing or releasing `code`; true when the seat
    /// gets the event. A remote source is one logical keyboard: pressing a
    /// key it already holds changes nothing (Xwayland repeats a held
    /// Shift). The physical devices count, as two keyboards may hold one
    /// key. A release from a source that holds nothing reaches the seat
    /// only from the physical devices and only while nobody holds the key
    /// (a key held since before the compositor started).
    pub fn step(&mut self, code: u32, source: Source, pressed: bool) -> bool {
        let total = self.total.get(&code).copied().unwrap_or(0);
        if pressed && source != PHYSICAL && self.by_source.contains_key(&(code, source)) {
            return false;
        }
        if pressed {
            *self.by_source.entry((code, source)).or_insert(0) += 1;
            self.total.insert(code, total + 1);
            return total == 0;
        }
        let Some(n) = self.by_source.get_mut(&(code, source)) else {
            return source == PHYSICAL && total == 0;
        };
        *n -= 1;
        if *n == 0 {
            self.by_source.remove(&(code, source));
        }
        if total <= 1 {
            self.total.remove(&code);
        } else {
            self.total.insert(code, total - 1);
        }
        total == 1
    }

    /// Whether anything is held.
    pub fn any(&self) -> bool {
        !self.total.is_empty()
    }

    /// Releases everything `source` holds:
    /// the codes the seat must now release, in ascending order.
    pub fn drop_source(&mut self, source: Source) -> Vec<u32> {
        let held: Vec<(u32, u32)> = self
            .by_source
            .iter()
            .filter(|((_, s), _)| *s == source)
            .map(|((c, _), n)| (*c, *n))
            .collect();
        let mut released = Vec::new();
        for (code, n) in held {
            for _ in 0..n {
                if self.step(code, source, false) {
                    released.push(code);
                }
            }
        }
        released.sort_unstable();
        released
    }

    /// Whether any source holds `code`.
    pub fn is_down(&self, code: u32) -> bool {
        self.total.contains_key(&code)
    }
}

/// The touch device of the portal (`SelectDevices` types).
pub const DEVICE_TOUCH: u32 = 4;

/// A finger a remote source holds down: its slot and the seat's id for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Touch {
    pub source: Source,
    pub slot: u32,
    pub id: u32,
}

/// One more than every id held; 0 when no finger is down.
pub fn next_touch_id(touches: &[Touch]) -> u32 {
    touches
        .iter()
        .map(|t| t.id.saturating_add(1))
        .max()
        .unwrap_or(0)
}

/// The merged state of every source, owned by `Protocols`.
#[derive(Debug, Default)]
pub struct Remote {
    pub keys: Held,
    pub buttons: Held,
    /// Keys pressed for a keysym (`press_keysym`), by source and keysym:
    /// what its release must let go of, last first.
    keysyms: HashMap<(Source, u32), Vec<u32>>,
    /// The last source handed out by [`State::remote_new_source`].
    last_source: Source,
    /// IPC connections with a remote-desktop session: devices granted
    /// (1 keyboard, 2 pointer, 4 touch) and the session's source.
    grants: HashMap<u64, (u32, Source)>,
    /// Fingers down, from every source.
    touches: Vec<Touch>,
    /// The EIS server (`eis.rs`).
    pub eis: super::eis::Eis,
}

/// `XKB_KEYCODE` of an evdev key code.
const EVDEV_OFFSET: u32 = 8;

impl State {
    /// A new source id for a remote connection or session.
    pub fn remote_new_source(&mut self) -> Source {
        self.protocols.remote.last_source += 1;
        self.protocols.remote.last_source
    }

    /// The milliseconds clock the seat's events carry.
    pub fn remote_time(&self) -> u32 {
        self.clock.now().as_millis()
    }

    /// An evdev key code pressed or released by `source`.
    pub fn remote_key(&mut self, source: Source, evdev: u32, pressed: bool) {
        let code = evdev + EVDEV_OFFSET;
        let forward = self.protocols.remote.keys.step(code, source, pressed);
        tracing::debug!(source, evdev, pressed, forward, "remote key");
        if !forward {
            return;
        }
        self.idle_activity();
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        let time = self.remote_time();
        self.key_input(Keycode::new(code), state, time);
    }

    /// A pointer button pressed or released by `source`.
    pub fn remote_button(&mut self, source: Source, button: u32, pressed: bool) {
        let forward = self.protocols.remote.buttons.step(button, source, pressed);
        tracing::debug!(source, button, pressed, forward, "remote button");
        if !forward {
            return;
        }
        self.idle_activity();
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        let time = self.remote_time();
        self.button_input(button, state, time);
    }

    /// Relative pointer motion from a remote source.
    pub fn remote_motion(&mut self, dx: f64, dy: f64) {
        self.idle_activity();
        let d = Point::from((dx, dy));
        let time = self.remote_time();
        self.pointer_motion_relative(d, d, u64::from(time) * 1000, time);
    }

    /// The pointer to `pos` in the global layout (`pointer_motion_to`
    /// clamps it onto an output).
    pub fn remote_motion_to(&mut self, pos: Point<f64, Logical>) {
        self.idle_activity();
        let time = self.remote_time();
        self.pointer_motion_to(pos, time);
    }

    /// Scrolling: smooth amounts (`dx`, `dy` in pointer units), wheel steps
    /// (`steps` in 1/120 of a notch), or the end of a scroll on an axis.
    pub fn remote_scroll(
        &mut self,
        smooth: Option<(f64, f64)>,
        v120: Option<(i32, i32)>,
        stop: (bool, bool),
    ) {
        self.idle_activity();
        self.wm.keys.cancel_tap();
        let time = self.remote_time();
        let mut frame = AxisFrame::new(time);
        frame = frame.source(if v120.is_some() {
            AxisSource::Wheel
        } else {
            AxisSource::Continuous
        });
        let axes = [(Axis::Horizontal, 0), (Axis::Vertical, 1)];
        for (axis, i) in axes {
            let pick = |p: (f64, f64)| if i == 0 { p.0 } else { p.1 };
            if let Some(s) = smooth {
                let a = pick(s);
                if a != 0.0 {
                    frame = frame.value(axis, a);
                }
            }
            if let Some(v) = v120 {
                let steps = if i == 0 { v.0 } else { v.1 };
                if steps != 0 {
                    // One notch scrolls 15 units, as libinput reports a wheel.
                    frame = frame
                        .value(axis, f64::from(steps) * 15.0 / 120.0)
                        .v120(axis, steps);
                }
            }
            if (i == 0 && stop.0) || (i == 1 && stop.1) {
                frame = frame.stop(axis);
            }
        }
        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// A keysym pressed or released by `source`: the key that makes it in
    /// the active layout, with Shift or AltGr held around it when the
    /// keysym is on a higher level. False when no key makes it.
    pub fn remote_keysym(&mut self, source: Source, keysym: u32, pressed: bool) -> bool {
        if !pressed {
            let Some(keys) = self.protocols.remote.keysyms.remove(&(source, keysym)) else {
                return false;
            };
            for code in keys.into_iter().rev() {
                self.remote_key(source, code, false);
            }
            return true;
        }
        let Some(keys) = self.keys_for_keysym(keysym) else {
            return false;
        };
        for &code in &keys {
            self.remote_key(source, code, true);
        }
        self.protocols.remote.keysyms.insert((source, keysym), keys);
        true
    }

    /// Types `text`: each character pressed and released as a keysym.
    pub fn remote_text(&mut self, source: Source, text: &str) {
        for c in text.chars() {
            let sym = xkb::utf32_to_keysym(c as u32).raw();
            if self.remote_keysym(source, sym, true) {
                self.remote_keysym(source, sym, false);
            }
        }
    }

    /// The evdev key codes to press, in order, for `keysym`: modifiers
    /// first, the key last.
    fn keys_for_keysym(&mut self, keysym: u32) -> Option<Vec<u32>> {
        let keyboard = self.seat.get_keyboard()?;
        keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap_or_else(|e| e.into_inner());
            let layout = xkb.active_layout().0;
            // SAFETY: the keymap reference does not outlive the lock.
            let keymap = unsafe { xkb.keymap() };
            let find = |sym: u32, max_level: u32| -> Option<(u32, u32)> {
                for level in 0..=max_level {
                    for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
                        let k = Keycode::new(kc);
                        if level >= keymap.num_levels_for_key(k, layout) {
                            continue;
                        }
                        let syms = keymap.key_get_syms_by_level(k, layout, level);
                        if syms.contains(&Keysym::new(sym)) {
                            return Some((kc, level));
                        }
                    }
                }
                None
            };
            let (kc, level) = find(keysym, 3)?;
            let shift = || find(xkb::keysyms::KEY_Shift_L, 0).map(|m| m.0);
            let level3 = || find(xkb::keysyms::KEY_ISO_Level3_Shift, 0).map(|m| m.0);
            let mut keys = Vec::new();
            if level == 1 || level == 3 {
                keys.push(shift()?);
            }
            if level >= 2 {
                keys.push(level3()?);
            }
            keys.push(kc);
            Some(keys.into_iter().map(|k| k - EVDEV_OFFSET).collect())
        })
    }

    /// IPC `RemoteDesktop`: connection `client` drives a session that may
    /// inject `devices` (the portal's bits). A second grant replaces the
    /// devices and keeps the source.
    pub fn remote_grant(&mut self, client: u64, devices: u32) {
        let source = match self.protocols.remote.grants.get(&client) {
            Some(&(_, s)) => s,
            None => self.remote_new_source(),
        };
        self.protocols
            .remote
            .grants
            .insert(client, (devices & 7, source));
        tracing::info!(client, devices, "remote desktop session");
        self.remote_touch_capability();
    }

    /// Gives the seat a touch device while a grant includes touch, and
    /// takes it away after the last.
    fn remote_touch_capability(&mut self) {
        let want = self
            .protocols
            .remote
            .grants
            .values()
            .any(|(d, _)| d & DEVICE_TOUCH != 0);
        let mut seat = self.seat.clone();
        match (want, seat.get_touch().is_some()) {
            (true, false) => {
                seat.add_touch();
            }
            (false, true) => {
                // Every touching source is gone by now (its grant was).
                seat.remove_touch();
            }
            _ => {}
        }
    }

    /// A finger of `source` (its slot `slot`) down at `pos`, a point of
    /// the layout. A slot already down is ignored, as libei does.
    pub fn remote_touch_down(&mut self, source: Source, slot: u32, pos: Point<f64, Logical>) {
        let touches = &mut self.protocols.remote.touches;
        if touches.iter().any(|t| t.source == source && t.slot == slot) {
            return;
        }
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let id = next_touch_id(touches);
        touches.push(Touch { source, slot, id });
        let pos = self.clamp_to_outputs(pos);
        let serial = SERIAL_COUNTER.next_serial();
        let (under, focus) = self.under(pos);
        // A tap focuses the window it lands on, as a click does.
        if let crate::input::Under::Window(w) = under {
            self.focus_window(&w, serial);
        }
        let time = self.remote_time();
        handle.down(
            self,
            focus,
            &DownEvent {
                slot: Some(id).into(),
                location: pos,
                serial,
                time,
            },
        );
        handle.frame(self);
    }

    /// Finger `slot` of `source` moves to `pos`.
    pub fn remote_touch_motion(&mut self, source: Source, slot: u32, pos: Point<f64, Logical>) {
        let Some(t) = self
            .protocols
            .remote
            .touches
            .iter()
            .find(|t| t.source == source && t.slot == slot)
            .copied()
        else {
            return;
        };
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let pos = self.clamp_to_outputs(pos);
        let (_, focus) = self.under(pos);
        let time = self.remote_time();
        handle.motion(
            self,
            focus,
            &TouchMotionEvent {
                slot: Some(t.id).into(),
                location: pos,
                time,
            },
        );
        handle.frame(self);
    }

    /// Finger `slot` of `source` lifts.
    pub fn remote_touch_up(&mut self, source: Source, slot: u32) {
        let touches = &mut self.protocols.remote.touches;
        let Some(i) = touches
            .iter()
            .position(|t| t.source == source && t.slot == slot)
        else {
            return;
        };
        let t = touches.remove(i);
        self.touch_lift(t.id);
    }

    fn touch_lift(&mut self, id: u32) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let time = self.remote_time();
        handle.up(
            self,
            &UpEvent {
                slot: Some(id).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        handle.frame(self);
    }

    /// IPC `RemoteInput` on connection `client`.
    pub fn remote_input(&mut self, client: u64, input: RemoteInput) -> Result<(), String> {
        let &(devices, source) = self
            .protocols
            .remote
            .grants
            .get(&client)
            .ok_or("no remote desktop session on this connection")?;
        let needed = match input {
            RemoteInput::KeyboardKeycode { .. } | RemoteInput::KeyboardKeysym { .. } => 1,
            RemoteInput::TouchDown { .. }
            | RemoteInput::TouchMotion { .. }
            | RemoteInput::TouchUp { .. } => DEVICE_TOUCH,
            _ => 2,
        };
        if devices & needed == 0 {
            return Err("device type not granted".into());
        }
        match input {
            RemoteInput::PointerMotion { dx, dy } => self.remote_motion(dx, dy),
            RemoteInput::PointerMotionAbsolute { x, y } => {
                self.remote_motion_to(Point::from((x, y)))
            }
            RemoteInput::PointerButton { button, pressed } => {
                self.remote_button(source, button, pressed)
            }
            RemoteInput::PointerAxis { dx, dy, finish } => {
                self.remote_scroll(Some((dx, dy)), None, (finish, finish))
            }
            RemoteInput::PointerAxisDiscrete { axis, steps } => {
                let v120 = steps.saturating_mul(120);
                let v = if axis == 1 { (v120, 0) } else { (0, v120) };
                self.remote_scroll(None, Some(v), (false, false))
            }
            RemoteInput::KeyboardKeycode { keycode, pressed } => {
                self.remote_key(source, keycode, pressed)
            }
            RemoteInput::KeyboardKeysym { keysym, pressed } => {
                if !self.remote_keysym(source, keysym, pressed) {
                    return Err(format!("no key makes keysym {keysym:#x}"));
                }
            }
            RemoteInput::TouchDown { slot, x, y } => {
                self.remote_touch_down(source, slot, Point::from((x, y)))
            }
            RemoteInput::TouchMotion { slot, x, y } => {
                self.remote_touch_motion(source, slot, Point::from((x, y)))
            }
            RemoteInput::TouchUp { slot } => self.remote_touch_up(source, slot),
        }
        Ok(())
    }

    /// IPC `ExpectEis` from connection `client` (process `pid`): the socket
    /// to connect to.
    pub fn remote_expect(&mut self, client: u64, pid: i32) -> Result<String, String> {
        let &(devices, _) = self
            .protocols
            .remote
            .grants
            .get(&client)
            .ok_or("no remote desktop session on this connection")?;
        self.remote_expect_eis(client, pid, devices)
    }

    /// Hook: IPC connection `client` closed; its session ends.
    pub fn remote_ipc_client_gone(&mut self, client: u64) {
        self.eis_grant_gone(client);
        if let Some((_, source)) = self.protocols.remote.grants.remove(&client) {
            self.remote_source_gone(source);
            self.remote_touch_capability();
        }
    }

    /// `source` went away: release what it held, forget its keysyms.
    pub fn remote_source_gone(&mut self, source: Source) {
        self.protocols
            .remote
            .keysyms
            .retain(|(s, _), _| *s != source);
        let time = self.remote_time();
        for code in self.protocols.remote.keys.drop_source(source) {
            self.key_input(Keycode::new(code), KeyState::Released, time);
        }
        for button in self.protocols.remote.buttons.drop_source(source) {
            self.button_input(button, ButtonState::Released, time);
        }
        self.remote_touch_release(source);
    }

    /// Every finger of `source` lifts (`dropSrc_clears`).
    pub fn remote_touch_release(&mut self, source: Source) {
        let (gone, kept): (Vec<Touch>, Vec<Touch>) =
            std::mem::take(&mut self.protocols.remote.touches)
                .into_iter()
                .partition(|t| t.source == source);
        self.protocols.remote.touches = kept;
        for t in gone {
            self.touch_lift(t.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_ids_are_fresh_and_back_to_zero() {
        let t = |source, slot, id| Touch { source, slot, id };
        assert_eq!(next_touch_id(&[]), 0);
        // Two sources on their slot 0: different seat ids.
        let a = t(1, 0, next_touch_id(&[]));
        let b = t(2, 0, next_touch_id(&[a]));
        assert_eq!((a.id, b.id), (0, 1));
        // Ids stay distinct as fingers come and go, and start over at 0.
        let mut held = vec![a, b];
        held.retain(|x| x.id != 0);
        let c = t(1, 3, next_touch_id(&held));
        assert_eq!(c.id, 2);
        held.push(c);
        held.clear();
        assert_eq!(next_touch_id(&held), 0);
    }

    #[test]
    fn physical_alone_is_unchanged() {
        let mut h = Held::default();
        for _ in 0..3 {
            assert!(h.step(30, PHYSICAL, true));
            assert!(h.step(30, PHYSICAL, false));
        }
        assert!(!h.is_down(30));
        // A key held since before start: its release still passes.
        assert!(h.step(31, PHYSICAL, false));
    }

    #[test]
    fn shared_key_is_pressed_once_and_released_by_the_last() {
        let mut h = Held::default();
        assert!(h.step(29, PHYSICAL, true));
        assert!(!h.step(29, 7, true));
        assert!(!h.step(29, PHYSICAL, false));
        assert!(h.is_down(29));
        assert!(h.step(29, 7, false));
        assert!(!h.is_down(29));
    }

    #[test]
    fn remote_repeated_press_is_one_hold() {
        // Xwayland on `xdotool key shift+a`: Shift pressed three times,
        // released twice. Shift must end released.
        let mut h = Held::default();
        assert!(h.step(42, 7, true));
        assert!(!h.step(42, 7, true));
        assert!(!h.step(42, 7, true));
        assert!(h.step(42, 7, false));
        assert!(!h.step(42, 7, false));
        assert!(!h.is_down(42));
        // The physical devices still count: two keyboards, one key.
        assert!(h.step(42, PHYSICAL, true));
        assert!(!h.step(42, PHYSICAL, true));
        assert!(!h.step(42, PHYSICAL, false));
        assert!(h.step(42, PHYSICAL, false));
    }

    #[test]
    fn remote_unmatched_release_is_dropped() {
        let mut h = Held::default();
        assert!(h.step(29, PHYSICAL, true));
        assert!(!h.step(29, 7, false));
        assert!(h.is_down(29));
    }

    #[test]
    fn dropping_a_source_releases_only_its_sole_keys() {
        let mut h = Held::default();
        h.step(29, PHYSICAL, true); // Ctrl held on the keyboard too
        h.step(29, 7, true);
        h.step(42, 7, true); // Shift only remote
        h.step(42, 7, true); // pressed again: still one hold
        h.step(30, 8, true); // another source
        assert_eq!(h.drop_source(7), vec![42]);
        assert!(h.is_down(29));
        assert!(!h.is_down(42));
        assert!(h.is_down(30));
        assert_eq!(h.drop_source(7), Vec::<u32>::new());
    }

    #[test]
    fn seat_view_matches_holders_on_random_sequences() {
        // RemoteInput.seat_view_invariant on concrete runs.
        let mut h = Held::default();
        let mut seat = [false; 4];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..10_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let code = (x % 4) as u32;
            let source = (x >> 8) % 3;
            let pressed = (x >> 16) & 1 == 1;
            if h.step(code, source, pressed) {
                seat[code as usize] = pressed;
            }
            assert_eq!(seat[code as usize], h.is_down(code));
            if (x >> 20).is_multiple_of(97) {
                for c in h.drop_source(source) {
                    seat[c as usize] = false;
                }
                for c in 0..4 {
                    assert_eq!(seat[c as usize], h.is_down(c));
                }
            }
        }
    }
}
