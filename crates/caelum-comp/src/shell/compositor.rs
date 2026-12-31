//! wl_compositor, wl_subcompositor and wl_shm, and the routing of every
//! surface commit to the role that owns it.

use smithay::backend::renderer::sync::Fence;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::input::pointer::CursorImageSurfaceData;
use smithay::reexports::calloop::{EventSource, Interest};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Resource};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
    add_blocker, add_pre_commit_hook, is_sync_subsurface, with_states,
};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::drm_syncobj::DrmSyncobjCachedState;
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{delegate_compositor, delegate_shm};

use crate::shell::{layer, root_surface, xdg};
use crate::state::{ClientState, State};

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            return &state.compositor_state;
        }
        if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &state.compositor_state;
        }
        panic!("client without ClientState")
    }

    /// Every dmabuf commit waits (C3/explicit sync) for its acquire point
    /// (linux-drm-syncobj) or else for the buffer's implicit fence, so the
    /// compositor never samples or scans out a buffer the GPU is still
    /// writing, and never stalls on one either.
    fn new_surface(&mut self, surface: &WlSurface) {
        // A toplevel unmapping keeps its last frame for the close effect.
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            state.fx_pre_commit(surface);
        });
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let mut acquire = None;
            let dmabuf = with_states(surface, |data| {
                acquire.clone_from(
                    &data
                        .cached_state
                        .get::<DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                match data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                {
                    Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).cloned().ok(),
                    _ => None,
                }
            });
            let (Some(dmabuf), Some(client)) = (dmabuf, surface.client()) else {
                return;
            };
            if let Some(point) = acquire {
                // Reached already: nothing to wait for, so no event source
                // (and no wakeup) for this commit.
                if point.is_signaled() {
                    return;
                }
                if let Ok((blocker, source)) = point.generate_blocker()
                    && unblock_on(state, source, client.clone())
                {
                    add_blocker(surface, blocker);
                    return;
                }
            }
            if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
                && unblock_on(state, source, client)
            {
                add_blocker(surface, blocker);
            }
        });
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        // Called before Smithay unlinks the surface tree and the renderer
        // drops its textures: a client that dies keeps its last frame for
        // the close effects too.
        self.fx_surface_destroyed(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        crate::stats::part("a client's commit");
        on_commit_buffer_handler::<Self>(surface);
        crate::wm::effects::keep_slide(surface);
        if !is_sync_subsurface(surface) {
            let root = root_surface(surface);
            if let Some(window) = self.window_for_surface(&root) {
                window.on_commit();
            }
        }
        self.popups.commit(surface);
        xdg::handle_commit(self, surface);
        self.wm_commit(surface);
        layer::handle_commit(self, surface);
        self.cursor_surface_commit(surface);
        self.after_commit(surface);
    }
}

/// Releases `client`'s blocked commits when `source` fires.
fn unblock_on<S>(state: &mut State, source: S, client: Client) -> bool
where
    S: EventSource<Event = (), Ret = Result<(), std::io::Error>> + 'static,
{
    state
        .loop_handle
        .insert_source(source, move |_, _, state| {
            let dh = state.display_handle.clone();
            state
                .client_compositor_state(&client)
                .blocker_cleared(state, &dh);
            Ok(())
        })
        .is_ok()
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

delegate_compositor!(State);
delegate_shm!(State);

impl State {
    /// Moves the cursor hotspot when the cursor surface attaches with an offset.
    fn cursor_surface_commit(&mut self, surface: &WlSurface) {
        if !self.cursor.is_cursor_surface(surface) {
            return;
        }
        with_states(surface, |states| {
            let delta = states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_delta
                .take();
            if let (Some(delta), Some(attrs)) =
                (delta, states.data_map.get::<CursorImageSurfaceData>())
            {
                attrs.lock().unwrap().hotspot -= delta;
            }
        });
    }

    /// After any commit: queue a frame on the outputs the surface is shown on
    /// (K3; at once for the window driving a tearing output), and if the surface is hidden everywhere, make sure the keepalive
    /// will answer its frame callbacks (K2).
    fn after_commit(&mut self, surface: &WlSurface) {
        tracing::trace!(target: "frame", surface = ?surface.id().protocol_id(), root = ?root_surface(surface).id().protocol_id(), "commit");
        for output in self.outputs_for_surface(surface) {
            self.queue_redraw_for_commit(surface, &output);
        }
        if self.shown_on(surface).is_some() {
            self.backend.import_early(surface);
        } else {
            crate::render::arm_keepalive(self);
            self.hidden_commit(surface);
        }
    }
}
