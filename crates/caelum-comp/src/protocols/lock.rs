//! Session locking (ext-session-lock).
//!
//! From the lock request on, every output shows only its lock surface over
//! black (or black alone), the keyboard goes to a lock surface and no
//! compositor shortcut runs. `locked` is sent once every output has
//! rendered a frame since the request, so nothing unlocked is on screen
//! when the locker is told the session is locked.
//!
//! If the locker dies while locked, the session stays locked and blank (the
//! protocol's rule): the lock object's liveness is checked after each
//! dispatch while locked. A new locker may then take over (the session
//! restarts the locker it started; the compositor restarts one it started
//! itself, a bounded number of times). Only `unlock_and_destroy` from the
//! current, confirmed lock unlocks: Smithay 0.7 calls `unlock()` even for a
//! refused lock object (it posts the error but unlocks anyway), so that
//! request is vetted here before Smithay sees it.
//!
//! Who starts the locker: under `caelum-session` (which passes the
//! readiness pipe `CAELUM_READY_FD`), the compositor writes `LOCK` to that
//! pipe for the session to start and supervise `caelum-lock`, exactly as on
//! logind's Lock signal; if no lock arrives within 5 s (today's session
//! does not read `LOCK` yet) it starts the locker itself. Asking logind directly is avoided on purpose: in a
//! nested or headless test the compositor inherits the desktop's
//! `XDG_SESSION_ID` and system bus, and would lock the live session. Without
//! a session, the compositor starts `caelum-lock` itself.

use smithay::backend::renderer::element::RenderElementStates;
use smithay::backend::renderer::element::default_primary_scanout_output_compare;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::utils::{
    send_frames_surface_tree, update_surface_primary_scanout_output, with_surfaces_surface_tree,
};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_manager_v1::ExtSessionLockManagerV1;
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_surface_v1::ExtSessionLockSurfaceV1;
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::{
    self, ExtSessionLockV1,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};
use std::time::Duration;

use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Physical, Point, SERIAL_COUNTER, Scale, Size};
use smithay::wayland::session_lock::{
    ExtLockSurfaceUserData, LockSurface, SessionLockHandler, SessionLockManagerGlobalData,
    SessionLockManagerState, SessionLockState, SessionLocker,
};

use crate::render::CaelumElement;
use crate::seat::KeyboardFocusTarget;
use crate::state::State;

/// How often the compositor restarts a locker it started that keeps dying.
const MAX_RESPAWNS: u32 = 5;

enum Phase {
    Unlocked,
    /// Waiting for these outputs to render a blank frame before `locked`.
    Locking {
        locker: SessionLocker,
        pending: Vec<Output>,
    },
    Locked,
}

pub struct Lock {
    manager: SessionLockManagerState,
    phase: Phase,
    /// The current locker's lock object (dead: the locker is gone).
    resource: Option<ExtSessionLockV1>,
    surfaces: Vec<(Output, LockSurface)>,
    /// One black buffer per output, kept so its element id stays stable.
    black: Vec<(Output, SolidColorBuffer, Size<i32, Logical>)>,
    /// The compositor started the locker (idle policy, shortcut).
    spawned: bool,
    respawns: u32,
    /// Waiting for the session to lock after `LOCK`.
    fallback: Option<RegistrationToken>,
}

/// How long the session gets to lock after `LOCK` before the compositor
/// starts the locker itself (the locker's own give-up time).
const SESSION_LOCK_WAIT: Duration = Duration::from_secs(5);

impl std::fmt::Debug for Lock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lock")
            .field("active", &self.is_active())
            .finish_non_exhaustive()
    }
}

impl Lock {
    pub fn new(dh: &DisplayHandle) -> Lock {
        Lock {
            manager: SessionLockManagerState::new::<State, _>(dh, super::simple::unsandboxed),
            phase: Phase::Unlocked,
            resource: None,
            surfaces: Vec::new(),
            black: Vec::new(),
            spawned: false,
            respawns: 0,
            fallback: None,
        }
    }

    /// Locking or locked: outputs show no unlocked content.
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, Phase::Unlocked)
    }

    fn surface_for(&self, output: &Output) -> Option<&LockSurface> {
        self.surfaces
            .iter()
            .find(|(o, s)| o == output && s.alive())
            .map(|(_, s)| s)
    }
}

/// Hook (render.rs `output_elements`): what a locked output shows, top
/// first: its lock surface, then black over everything.
pub fn push_elements(
    renderer: &mut GlesRenderer,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
    lock: &Lock,
    output: &Output,
    at: Point<i32, Physical>,
    scale: Scale<f64>,
) {
    if let Some(surface) = lock.surface_for(output) {
        out.extend(render_elements_from_surface_tree(
            renderer,
            surface.wl_surface(),
            at,
            scale,
            1.0,
            Kind::Unspecified,
        ));
    }
    if let Some((_, buffer, _)) = lock.black.iter().find(|(o, _, _)| o == output) {
        out.push(CaelumElement::Solid(SolidColorRenderElement::from_buffer(
            buffer,
            at,
            scale,
            1.0,
            Kind::Unspecified,
        )));
    }
}

impl State {
    pub fn is_locked(&self) -> bool {
        self.protocols.lock.is_active()
    }

    /// Locks the session (idle policy, the lock shortcut, D-Bus
    /// `org.freedesktop.ScreenSaver.Lock`): asks `caelum-session` when it
    /// supervises this compositor, else starts `caelum-lock` directly.
    /// `idle`: the idle policy's lock, which the session gives Plasma's
    /// grace period (`LOCK idle`).
    pub fn lock_session(&mut self, idle: bool) {
        if self.is_locked() {
            // A request while locked ends that grace period, as
            // kscreenlocker's `lock()` calls `endGraceTime`.
            if !idle && self.under_session() {
                self.announce("LOCK");
            }
            return;
        }
        if self.under_session() {
            self.announce(if idle { "LOCK idle" } else { "LOCK" });
            // caelum-session starts its supervised locker on `LOCK`; should
            // nothing lock within the time a locker gets, start our own.
            if self.protocols.lock.fallback.is_none() {
                let timer = Timer::from_duration(SESSION_LOCK_WAIT);
                let token = self.loop_handle.insert_source(timer, |_, _, state| {
                    state.protocols.lock.fallback = None;
                    if matches!(state.protocols.lock.phase, Phase::Unlocked) {
                        tracing::info!("the session did not lock; starting the locker");
                        state.start_own_locker();
                    }
                    TimeoutAction::Drop
                });
                self.protocols.lock.fallback = token.ok();
            }
            return;
        }
        self.start_own_locker();
    }

    /// Whether `caelum-session` supervises this compositor (it passed the
    /// readiness pipe), and so owns the locker and lock-before-sleep.
    pub fn under_session(&self) -> bool {
        self.ready.is_some()
    }

    fn start_own_locker(&mut self) {
        self.protocols.lock.spawned = true;
        self.protocols.lock.respawns = 0;
        self.spawn_locker();
    }

    fn spawn_locker(&mut self) {
        if let Err(e) = self.spawn(&["caelum-lock".into()]) {
            tracing::warn!("starting the locker: {e}");
        }
    }

    /// The keyboard target while locked: the lock surface of the output
    /// under the pointer, else any lock surface, else nothing.
    pub fn lock_focus(&self) -> Option<KeyboardFocusTarget> {
        let lock = &self.protocols.lock;
        let here = self.output_at(self.pointer.current_location());
        here.and_then(|o| lock.surface_for(&o))
            .or_else(|| lock.surfaces.iter().map(|(_, s)| s).find(|s| s.alive()))
            .map(|s| KeyboardFocusTarget::Lock(s.wl_surface().clone()))
    }

    /// The lock surface under `pos` and its origin (pointer focus while locked).
    pub fn lock_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        let output = self.space.output_under(pos).next()?;
        let geo = self.space.output_geometry(output)?;
        let s = self.protocols.lock.surface_for(output)?;
        Some((s.wl_surface().clone(), geo.loc.to_f64()))
    }

    /// The output a lock surface belongs to (redraws after its commits).
    pub fn lock_surface_output(&self, surface: &WlSurface) -> Option<Output> {
        self.protocols
            .lock
            .surfaces
            .iter()
            .find(|(_, s)| s.wl_surface() == surface)
            .map(|(o, _)| o.clone())
    }

    fn give_lock_focus(&mut self) {
        let serial = SERIAL_COUNTER.next_serial();
        self.set_keyboard_focus(None, serial);
    }

    /// Black buffers sized to each output.
    fn update_black(&mut self) {
        let mut black = std::mem::take(&mut self.protocols.lock.black);
        black.retain(|(o, _, _)| self.outputs.iter().any(|s| &s.output == o));
        for o in &self.outputs {
            let size = self
                .space
                .output_geometry(&o.output)
                .map(|g| g.size)
                .unwrap_or_default();
            match black.iter_mut().find(|(out, _, _)| out == &o.output) {
                Some((_, buf, s)) if *s != size => {
                    buf.update(size, [0.0, 0.0, 0.0, 1.0]);
                    *s = size;
                }
                Some(_) => {}
                None => black.push((
                    o.output.clone(),
                    SolidColorBuffer::new(size, [0.0, 0.0, 0.0, 1.0]),
                    size,
                )),
            }
        }
        self.protocols.lock.black = black;
    }

    /// Hook: after a frame of `output`. Confirms a pending lock once every
    /// output has shown a blank frame, and keeps lock surfaces fed with frame
    /// callbacks (the core's `post_render` only knows windows and layers).
    pub fn lock_frame_rendered(&mut self, output: &Output, states: &RenderElementStates) {
        let lock = &mut self.protocols.lock;
        if !lock.is_active() {
            return;
        }
        // An output whose size changed while locked: resize the black
        // buffer and ask the locker for a surface of the new size.
        let size = self
            .space
            .output_geometry(output)
            .map(|g| g.size)
            .unwrap_or_default();
        if !lock.black.iter().any(|(o, _, s)| o == output && *s == size) {
            self.update_black();
            if let Some(s) = self.protocols.lock.surface_for(output) {
                s.with_pending_state(|st| {
                    st.size = Some((size.w.max(1) as u32, size.h.max(1) as u32).into())
                });
                s.send_configure();
            }
            self.queue_redraw(output);
        }
        let lock = &mut self.protocols.lock;
        if let Some(s) = lock.surface_for(output) {
            let surface = s.wl_surface().clone();
            let time = self.clock.now();
            with_surfaces_surface_tree(&surface, |s, data| {
                update_surface_primary_scanout_output(
                    s,
                    output,
                    data,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
            send_frames_surface_tree(&surface, output, time, None, |_, _| Some(output.clone()));
        }
        self.lock_output_blank(output);
    }

    /// Hook: `output` shows nothing of the session: it drew a blank frame,
    /// was turned off or is gone. Confirms a pending lock once that holds
    /// for every output.
    pub fn lock_output_blank(&mut self, output: &Output) {
        if let Phase::Locking { pending, .. } = &mut self.protocols.lock.phase {
            pending.retain(|o| o != output);
            if pending.is_empty() {
                self.confirm_lock();
            }
        }
    }

    fn confirm_lock(&mut self) {
        let phase = std::mem::replace(&mut self.protocols.lock.phase, Phase::Locked);
        if let Phase::Locking { locker, .. } = phase {
            locker.lock();
        }
        tracing::info!("session locked");
        self.ipc_broadcast(&caelum_ipc::Event::Locked { locked: true });
        self.power_locked(true);
        if std::mem::take(&mut self.protocols.idle.suspend_when_locked) {
            self.suspend();
        }
    }

    /// Hook: after each dispatch. Notices a locker that died while the
    /// session is locked (it stays locked) and restarts one the compositor
    /// started. Costs one `Option` test while unlocked.
    pub fn lock_after_dispatch(&mut self) {
        let lock = &mut self.protocols.lock;
        let Some(res) = &lock.resource else { return };
        if res.is_alive() {
            return;
        }
        lock.resource = None;
        lock.surfaces.retain(|(_, s)| s.alive());
        if let Phase::Locking { .. } = lock.phase {
            // Blanking already started: stay blank rather than show the desktop.
            lock.phase = Phase::Locked;
        }
        tracing::warn!("the locker died; the session stays locked");
        if lock.spawned && lock.respawns < MAX_RESPAWNS {
            lock.respawns += 1;
            self.spawn_locker();
        }
        self.queue_redraw_all();
    }
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.protocols.lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        self.picker_cancel();
        self.wm_locked();
        if let Some(t) = self.protocols.lock.fallback.take() {
            self.loop_handle.remove(t);
        }
        let lock = &mut self.protocols.lock;
        if lock.resource.as_ref().is_some_and(|r| r.is_alive()) {
            // Another locker holds the lock: dropping the confirmation sends `finished`.
            return;
        }
        lock.resource = Some(confirmation.ext_session_lock().clone());
        lock.surfaces.retain(|(_, s)| s.alive());
        if matches!(lock.phase, Phase::Locked) {
            // A new locker for a session whose locker died: the outputs are
            // already blank.
            confirmation.lock();
            tracing::info!("a new locker took over the lock");
            return;
        }
        // Outputs that are off draw no frame to wait for.
        let on = self.outputs.iter().filter(|o| o.powered);
        let pending: Vec<Output> = on.map(|o| o.output.clone()).collect();
        let blank = pending.is_empty();
        self.protocols.lock.phase = Phase::Locking {
            locker: confirmation,
            pending,
        };
        self.power_locking();
        self.update_black();
        self.give_lock_focus();
        if blank {
            self.confirm_lock();
        } else {
            self.queue_redraw_all();
        }
    }

    fn unlock(&mut self) {
        let lock = &mut self.protocols.lock;
        lock.phase = Phase::Unlocked;
        lock.resource = None;
        lock.surfaces.clear();
        lock.spawned = false;
        tracing::info!("session unlocked");
        self.ipc_broadcast(&caelum_ipc::Event::Locked { locked: false });
        self.power_locked(false);
        let serial = SERIAL_COUNTER.next_serial();
        let focus = self.active_window.clone().map(KeyboardFocusTarget::Window);
        self.set_keyboard_focus(focus, serial);
        let pos = self.pointer.current_location();
        self.pointer_motion_to(pos, 0);
        self.queue_redraw_all();
    }

    fn new_surface(&mut self, surface: LockSurface, wl_output: WlOutput) {
        // Only the current locker's surfaces count (a refused lock object
        // can still create surfaces).
        let current = self.protocols.lock.resource.as_ref();
        if !current.is_some_and(|r| r.id().same_client_as(&surface.wl_surface().id())) {
            return;
        }
        let Some(output) = Output::from_resource(&wl_output) else {
            return;
        };
        let size = self
            .space
            .output_geometry(&output)
            .map(|g| g.size)
            .unwrap_or_default();
        surface.with_pending_state(|s| {
            s.size = Some((size.w.max(1) as u32, size.h.max(1) as u32).into())
        });
        surface.send_configure();
        let lock = &mut self.protocols.lock;
        lock.surfaces.retain(|(o, s)| o != &output && s.alive());
        lock.surfaces.push((output.clone(), surface));
        self.give_lock_focus();
        self.queue_redraw(&output);
    }
}

// Smithay's delegations, except `ext_session_lock_v1`, whose requests are
// vetted first (see the module comment).
smithay::reexports::wayland_server::delegate_global_dispatch!(State: [
    ExtSessionLockManagerV1: SessionLockManagerGlobalData
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(State: [
    ExtSessionLockManagerV1: ()
] => SessionLockManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(State: [
    ExtSessionLockSurfaceV1: ExtLockSurfaceUserData
] => SessionLockManagerState);

impl Dispatch<ExtSessionLockV1, SessionLockState> for State {
    fn request(
        state: &mut State,
        client: &Client,
        resource: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        data: &SessionLockState,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_session_lock_v1::Request::UnlockAndDestroy = request {
            let lock = &state.protocols.lock;
            let current = lock.resource.as_ref() == Some(resource);
            if !current || !matches!(lock.phase, Phase::Locked) {
                tracing::warn!("unlock from a lock that does not hold the session: refused");
                resource.post_error(
                    ext_session_lock_v1::Error::InvalidUnlock,
                    "this lock does not hold the session",
                );
                return;
            }
        }
        <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, State>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut State,
        client: ClientId,
        resource: &ExtSessionLockV1,
        data: &SessionLockState,
    ) {
        <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, State>>::destroyed(
            state, client, resource, data,
        );
    }
}
