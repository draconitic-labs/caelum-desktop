//! xdg-system-bell-v1, as KWin's `systembell` effect takes a ring
//! (`plugins/systembell/systembell.cpp`): a ring for a surface counts when
//! the surface is a window's; a ring without a surface counts only when the
//! ringing client owns the active window. A counted ring sounds at most once
//! per 100 ms (KWin's single-shot audio timer, started by each ring that
//! sounds); the shell plays it (`Event::Bell`, `kaccessrc [Bell]`). A ring
//! for a surface also marks its window urgent, as before.
//!
//! Smithay's handler hides the ringing client, which the surfaceless rule
//! needs, so the global is dispatched here.
//! The limit on repeats is `throttle_bound` in `proofs/EventSounds.lean`.

use std::time::{Duration, Instant};

use caelum_ipc::Event;
use smithay::desktop::Window;
use smithay::reexports::wayland_protocols::xdg::system_bell::v1::server::xdg_system_bell_v1::{
    self, XdgSystemBellV1,
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::seat::WaylandFocus;

use crate::state::State;

/// KWin's `m_audioThrottleTimer`.
const THROTTLE: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub struct SystemBell {
    /// When the last ring sounded.
    last: Option<Instant>,
}

impl SystemBell {
    pub fn new(dh: &DisplayHandle) -> SystemBell {
        dh.create_global::<State, XdgSystemBellV1, ()>(1, ());
        SystemBell::default()
    }

    /// Whether a ring at `now` sounds: none within 100 ms of the last one
    /// that did (rings dropped meanwhile don't extend the wait).
    pub fn admit(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < THROTTLE)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

impl State {
    fn bell(&mut self, window: Option<Window>, urgent: bool) {
        let Some(w) = window else {
            tracing::debug!("system bell without a window");
            return;
        };
        if urgent {
            self.wm_set_urgent(&w, true);
        }
        // KWin's `systembell` effect rings it: none while Plasma has it
        // off, and none for a window flashing (`wm::visible_bell`).
        if self.config.effects.systembell.enabled
            && self.fx_bell_window(&w)
            && self.protocols.system_bell.admit(Instant::now())
        {
            self.ipc_broadcast(&Event::Bell);
        }
    }
}

impl GlobalDispatch<XdgSystemBellV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<XdgSystemBellV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<XdgSystemBellV1, ()> for State {
    fn request(
        state: &mut State,
        client: &Client,
        _: &XdgSystemBellV1,
        request: xdg_system_bell_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let xdg_system_bell_v1::Request::Ring { surface } = request else {
            return;
        };
        match surface {
            Some(s) => {
                let w = state.window_for_surface(&crate::shell::root_surface(&s));
                state.bell(w, true);
            }
            None => {
                let ours = |w: &Window| {
                    w.wl_surface()
                        .and_then(|s| s.client())
                        .is_some_and(|c| c.id() == client.id())
                };
                let w = state.active_window.clone().filter(ours);
                state.bell(w, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_most_one_ring_sounds_per_100_ms() {
        let mut b = SystemBell::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let sounded: Vec<u64> = [0, 10, 99, 100, 150, 199, 200, 450]
            .into_iter()
            .filter(|&ms| b.admit(at(ms)))
            .collect();
        // Dropped rings (10, 99, 150, 199) don't push the next one back.
        assert_eq!(sounded, [0, 100, 200, 450]);
    }
}
