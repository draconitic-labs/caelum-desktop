//! Xwayland's keyboard grabs (`zwp_xwayland_keyboard_grab_manager_v1`,
//! visible to Xwayland only), with KWin's semantics. Xwayland asks for one
//! whenever an X client grabs the keyboard (`XGrabKeyboard`: games, VMs,
//! remote desktops), on the client's window. KWin only records it and,
//! while the focused surface has one, holds back its own shortcuts
//! (`WaylandServer::isKeyboardShortcutsInhibited`), as a Wayland client's
//! shortcut inhibitor does. Focus is not forced onto the grabbing window
//! (Smithay's default grab would do that). Meta+Shift+Esc takes the
//! shortcuts back from a grab as from an inhibitor.

use smithay::delegate_xwayland_keyboard_grab;
use smithay::input::Seat;
use smithay::reexports::wayland_protocols::xwayland::keyboard_grab::zv1::server::zwp_xwayland_keyboard_grab_v1::ZwpXwaylandKeyboardGrabV1;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{DisplayHandle, Resource};
use smithay::wayland::xwayland_keyboard_grab::{
    XWaylandKeyboardGrab, XWaylandKeyboardGrabHandler, XWaylandKeyboardGrabState,
};

use crate::seat::KeyboardFocusTarget;
use crate::state::State;

/// The global and the live grabs.
#[derive(Debug)]
pub struct XwaylandGrabs {
    _global: XWaylandKeyboardGrabState,
    grabs: Vec<(WlSurface, ZwpXwaylandKeyboardGrabV1)>,
}

impl XwaylandGrabs {
    pub fn new(dh: &DisplayHandle) -> XwaylandGrabs {
        XwaylandGrabs {
            _global: XWaylandKeyboardGrabState::new::<State>(dh),
            grabs: Vec::new(),
        }
    }

    /// Whether `surface` has a live grab (KWin's `hasGrab`).
    pub fn holds(&self, surface: &WlSurface) -> bool {
        self.grabs.iter().any(|(s, g)| s == surface && g.is_alive())
    }
}

impl XWaylandKeyboardGrabHandler for State {
    /// Records the grab; the keyboard keeps its focus.
    fn grab(&mut self, surface: WlSurface, _seat: Seat<State>, grab: XWaylandKeyboardGrab<State>) {
        tracing::debug!(surface = ?surface.id(), "xwayland keyboard grab");
        let grabs = &mut self.protocols.xwayland_grabs.grabs;
        grabs.retain(|(s, g)| s.is_alive() && g.is_alive());
        grabs.push((surface, grab.grab().clone()));
    }

    /// Smithay records a grab only when this is `Some`; the value itself is
    /// unused (`grab` above starts no keyboard grab).
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<KeyboardFocusTarget> {
        Some(self.window_for_surface(surface).map_or_else(
            || KeyboardFocusTarget::Lock(surface.clone()),
            KeyboardFocusTarget::Window,
        ))
    }
}

delegate_xwayland_keyboard_grab!(State);
