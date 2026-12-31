//! Lock and modifier key states (`org_kde_kwin_keystate` v5), as KWin's
//! `KeyStateInterface` sends them: on `fetchStates`, and to every client on
//! each modifier or LED change. Scroll lock from its LED; caps and num
//! lock, and from v5 Alt, Shift, Control, Meta and AltGr, as locked,
//! latched, pressed (v5) or unlocked. Plasma's lock-keys indicator (the
//! system tray's Caps Lock notice) reads this.

use smithay::input::keyboard::KeyboardHandle;
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use wayland_protocols_plasma::keystate::server::org_kde_kwin_keystate::{
    self, Key, OrgKdeKwinKeystate, State as KeyState,
};

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, OrgKdeKwinKeystate, _>(5, ());
}

/// The bound objects and what they were last told.
#[derive(Debug, Default)]
pub struct Keystates {
    resources: Vec<OrgKdeKwinKeystate>,
    last: Option<(u32, u32, u32, Option<bool>)>,
}

/// The real modifiers' bits (xkbcommon's fixed order), as KWin's
/// `Xkb::Modifier` resolves them in the usual keymaps.
const SHIFT: u32 = 1 << 0;
const LOCK: u32 = 1 << 1;
const CONTROL: u32 = 1 << 2;
const MOD1: u32 = 1 << 3;
const MOD2: u32 = 1 << 4;
const MOD4: u32 = 1 << 6;
const MOD5: u32 = 1 << 7;

fn send(resource: &OrgKdeKwinKeystate, keyboard: &KeyboardHandle<State>) {
    let m = keyboard.modifier_state().serialized;
    let pressed = resource.version() >= 5;
    let state = |bit: u32| {
        if m.locked & bit != 0 {
            KeyState::Locked
        } else if m.latched & bit != 0 {
            KeyState::Latched
        } else if pressed && m.depressed & bit != 0 {
            KeyState::Pressed
        } else {
            KeyState::Unlocked
        }
    };
    let scroll = if keyboard.led_state().scroll == Some(true) {
        KeyState::Locked
    } else {
        KeyState::Unlocked
    };
    let mut keys = vec![(Key::Scrolllock, scroll)];
    if resource.version() >= 5 {
        keys.extend([
            (Key::Alt, state(MOD1)),
            (Key::Shift, state(SHIFT)),
            (Key::Control, state(CONTROL)),
            (Key::Meta, state(MOD4)),
            (Key::Altgr, state(MOD5)),
        ]);
    }
    keys.extend([(Key::Capslock, state(LOCK)), (Key::Numlock, state(MOD2))]);
    for (key, s) in keys {
        resource.stateChanged(key as u32, s as u32);
    }
}

impl State {
    /// After a key: tells every client when a modifier or LED changed.
    pub fn keystate_changed(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let m = keyboard.modifier_state().serialized;
        let now = Some((
            m.depressed,
            m.latched,
            m.locked,
            keyboard.led_state().scroll,
        ));
        let k = &mut self.protocols.keystate;
        if k.last == now {
            return;
        }
        k.last = now;
        for r in &k.resources {
            send(r, &keyboard);
        }
    }
}

impl GlobalDispatch<OrgKdeKwinKeystate, ()> for State {
    fn bind(
        state: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<OrgKdeKwinKeystate>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let r = data_init.init(resource, ());
        state.protocols.keystate.resources.push(r);
    }
}

impl Dispatch<OrgKdeKwinKeystate, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &OrgKdeKwinKeystate,
        request: org_kde_kwin_keystate::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        if let org_kde_kwin_keystate::Request::FetchStates = request
            && let Some(keyboard) = state.seat.get_keyboard()
        {
            send(resource, &keyboard);
        }
    }

    fn destroyed(state: &mut State, _: ClientId, resource: &OrgKdeKwinKeystate, _: &()) {
        state.protocols.keystate.resources.retain(|r| r != resource);
    }
}
