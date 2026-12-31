//! Presentation pacing asked for by clients: tearing-control (the hint
//! [`tree_wants_async`] reads for the core's `tearing.rs`) and
//! fifo (a content update waits until the previous one was on screen for a
//! refresh).
//!
//! Fifo barriers clear after the frame that latched them: at
//! [`State::protocols_frame_rendered`] for surfaces shown on that output,
//! for minimized windows on any frame, and at commit for surfaces not shown
//! anywhere (the protocol lets the compositor ignore the constraint there;
//! such clients throttle on frame callbacks, which the core's keepalive
//! answers, or on commit timestamps, `commit_timing.rs`).
//!
//! An update of a surface shown nowhere ([`State::shown_on`]) also has its
//! presentation feedback discarded at commit: it will not be shown, and
//! NVIDIA's EGL (egl-wayland2) waits for that event before its next frame,
//! as Mesa's Vulkan WSI does for `vkWaitForPresentKHR`. Both send an empty
//! commit after each frame to provoke it (KWin discards a pending feedback
//! at any later commit; Smithay only when the later commit asks for
//! feedback too), so without this a minimized NVIDIA GL window froze.

use smithay::delegate_fifo;
use smithay::desktop::utils::surface_primary_scanout_output;
use smithay::desktop::{Window, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::{
    wp_tearing_control_manager_v1::{self, WpTearingControlManagerV1},
    wp_tearing_control_v1::{self, WpTearingControlV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
};
use smithay::wayland::compositor::{Cacheable, CompositorHandler, SurfaceData, with_states};
use smithay::wayland::fifo::FifoBarrierCachedState;
use smithay::wayland::presentation::PresentationFeedbackCachedState;

use crate::shell::{SurfaceKind, root_surface};

use crate::state::State;

/// A surface's presentation hint (double-buffered): may its updates tear.
#[derive(Debug, Default, Clone, Copy)]
struct TearingHint {
    allow: bool,
}

impl Cacheable for TearingHint {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        *self
    }
    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

/// Whether a surface has a tearing-control object (one per surface).
#[derive(Default)]
struct HasTearingControl(std::sync::Mutex<bool>);

/// Sets whether `surface` has a tearing control; returns the old value.
fn set_has_control(surface: &WlSurface, has: bool) -> bool {
    with_states(surface, |s| {
        s.data_map
            .insert_if_missing_threadsafe(HasTearingControl::default);
        s.data_map.get::<HasTearingControl>().is_some_and(|h| {
            std::mem::replace(&mut *h.0.lock().unwrap_or_else(|e| e.into_inner()), has)
        })
    })
}

pub fn tearing_global(dh: &DisplayHandle) {
    dh.create_global::<State, WpTearingControlManagerV1, _>(1, ());
}

impl GlobalDispatch<WpTearingControlManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpTearingControlManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpTearingControlManagerV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        manager: &WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_tearing_control_manager_v1::{Error, Request};
        if let Request::GetTearingControl { id, surface } = request {
            if set_has_control(&surface, true) {
                manager.post_error(
                    Error::TearingControlExists,
                    "the surface already has a tearing control",
                );
                return;
            }
            data_init.init(id, surface.downgrade());
        }
    }
}

impl Dispatch<WpTearingControlV1, Weak<WlSurface>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use wp_tearing_control_v1::{PresentationHint, Request};
        let Ok(surface) = surface.upgrade() else {
            return;
        };
        let allow = match request {
            Request::SetPresentationHint { hint } => {
                matches!(hint, WEnum::Value(PresentationHint::Async))
            }
            // Destroying the object reverts to vsync at the next commit.
            Request::Destroy => {
                set_has_control(&surface, false);
                false
            }
            _ => return,
        };
        with_states(&surface, |s| {
            s.cached_state.get::<TearingHint>().pending().allow = allow;
        });
    }
}

delegate_fifo!(State);

/// Signals the fifo barrier of `surface`, noting its client.
fn signal_fifo(surface: &WlSurface, states: &SurfaceData, clients: &mut Vec<Client>) {
    let barrier = states
        .cached_state
        .get::<FifoBarrierCachedState>()
        .current()
        .barrier
        .take();
    if let Some(b) = barrier {
        b.signal();
        if let Some(c) = surface.client()
            && !clients.contains(&c)
        {
            clients.push(c);
        }
    }
}

/// Whether a surface of `window` (the main surface or a subsurface) asks
/// for async presentation (tearing), as KWin reads it.
pub fn tree_wants_async(window: &Window) -> bool {
    let mut wants = false;
    window.with_surfaces(|_, states| {
        wants |= states.cached_state.get::<TearingHint>().current().allow;
    });
    wants
}

impl State {
    /// After a frame of `output`: clears the fifo barriers it latched.
    pub(super) fn frame_paced(&mut self, output: &Output) {
        let mut clients = Vec::new();
        let mut on_output = |surface: &WlSurface, states: &SurfaceData| {
            if surface_primary_scanout_output(surface, states).as_ref() == Some(output) {
                signal_fifo(surface, states, &mut clients);
            }
        };
        for w in self.space.elements_for_output(output) {
            w.with_surfaces(&mut on_output);
        }
        for l in layer_map_for_output(output).layers() {
            l.with_surfaces(&mut on_output);
        }
        // Minimized windows are not drawn anywhere: never hold them back.
        for w in self.all_windows() {
            if self.space.element_location(w).is_none() {
                w.with_surfaces(|s, states| signal_fifo(s, states, &mut clients));
            }
        }
        self.fifo_release(clients);
    }

    /// The output whose frames show `surface`: its primary scanout output,
    /// if that is powered and the surface's window is in the space (a
    /// minimized window keeps a stale primary output that no frame
    /// refreshes). `None`: shown nowhere.
    pub fn shown_on(&self, surface: &WlSurface) -> Option<Output> {
        let output = with_states(surface, |s| surface_primary_scanout_output(surface, s))?;
        if !self.output_powered(&output) {
            return None;
        }
        if let SurfaceKind::Window(w) = self.surface_kind(&root_surface(surface))
            && self.space.element_location(&w).is_none()
        {
            return None;
        }
        Some(output)
    }

    /// Hook (core `after_commit`, a surface shown nowhere committed): its
    /// fifo barrier clears at once and its presentation feedback is
    /// discarded (module comment).
    pub fn hidden_commit(&mut self, surface: &WlSurface) {
        let mut clients = Vec::new();
        let feedback = with_states(surface, |states| {
            signal_fifo(surface, states, &mut clients);
            std::mem::take(
                &mut states
                    .cached_state
                    .get::<PresentationFeedbackCachedState>()
                    .current()
                    .callbacks,
            )
        });
        for f in feedback {
            f.discarded();
        }
        self.fifo_release(clients);
    }

    /// Applies the updates the cleared barriers held, once the current
    /// dispatch is over: after the backend took this frame's presentation
    /// feedback (else the next update would be reported for this frame),
    /// and never from inside a commit.
    fn fifo_release(&mut self, clients: Vec<Client>) {
        if clients.is_empty() {
            return;
        }
        self.loop_handle.insert_idle(move |state| {
            let dh = state.display_handle.clone();
            for c in clients {
                state
                    .client_compositor_state(&c)
                    .blocker_cleared(state, &dh);
            }
        });
    }
}
