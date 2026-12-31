//! Window lists for other programs: ext-foreign-toplevel-list (Smithay)
//! and wlr-foreign-toplevel-management v3 (written here from the XML).
//!
//! Event-driven: the core's window notifications
//! (`ipc_window_added/changed/removed`, `ipc_active_window_changed`) mark
//! windows dirty, and after the dispatch each dirty window's changes go out
//! once with one `done`. Nothing runs at idle.
//!
//! Requests (activate, close, minimize, maximize, fullscreen) go through
//! the IPC request handler, so they act exactly as the taskbar's requests.

use caelum_ipc::Request;
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::{
    self, ZwlrForeignToplevelHandleV1,
};
use smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::{
    self, ZwlrForeignToplevelManagerV1,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::delegate_foreign_toplevel_list;

use crate::shell::window_id;
use crate::state::State;

/// The IPC client id the foreign-toplevel requests are handled as.
const PROTOCOL_CLIENT: u64 = u64::MAX;

/// What a toplevel last reported, to send only changes.
#[derive(Debug, Clone, Default, PartialEq)]
struct Shown {
    title: String,
    app_id: String,
    /// wlr states, sorted: maximized 0, minimized 1, activated 2, fullscreen 3.
    states: Vec<u32>,
    outputs: Vec<Output>,
    parent: Option<u64>,
}

#[derive(Debug)]
struct Entry {
    id: u64,
    ext: ForeignToplevelHandle,
    wlr: Vec<ZwlrForeignToplevelHandleV1>,
    shown: Shown,
}

#[derive(Debug)]
pub struct Toplevels {
    pub list: ForeignToplevelListState,
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    entries: Vec<Entry>,
    dirty: Vec<u64>,
    active: Option<u64>,
}

impl Toplevels {
    pub fn new(dh: &DisplayHandle) -> Toplevels {
        dh.create_global::<State, ZwlrForeignToplevelManagerV1, _>(3, ());
        Toplevels {
            list: ForeignToplevelListState::new::<State>(dh),
            managers: Vec::new(),
            entries: Vec::new(),
            dirty: Vec::new(),
            active: None,
        }
    }

    fn mark(&mut self, id: u64) {
        if !self.dirty.contains(&id) {
            self.dirty.push(id);
        }
    }
}

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.protocols.toplevels.list
    }
}
delegate_foreign_toplevel_list!(State);

/// Sends `shown` to a new wlr handle, or what differs from `old`.
fn send_wlr(
    h: &ZwlrForeignToplevelHandleV1,
    old: Option<&Shown>,
    new: &Shown,
    parent: Option<&ZwlrForeignToplevelHandleV1>,
) {
    let Ok(client) = h.client().ok_or(()) else {
        return;
    };
    if old.is_none_or(|o| o.title != new.title) {
        h.title(new.title.clone());
    }
    if old.is_none_or(|o| o.app_id != new.app_id) {
        h.app_id(new.app_id.clone());
    }
    let none = Vec::new();
    let old_outputs = old.map_or(&none, |o| &o.outputs);
    for o in old_outputs.iter().filter(|o| !new.outputs.contains(o)) {
        for wo in o.client_outputs(&client) {
            h.output_leave(&wo);
        }
    }
    for o in new.outputs.iter().filter(|o| !old_outputs.contains(o)) {
        for wo in o.client_outputs(&client) {
            h.output_enter(&wo);
        }
    }
    if old.is_none_or(|o| o.states != new.states) {
        let bytes: Vec<u8> = new.states.iter().flat_map(|s| s.to_ne_bytes()).collect();
        h.state(bytes);
    }
    if h.version() >= 3 && old.is_none_or(|o| o.parent != new.parent) {
        h.parent(parent);
    }
    h.done();
}

impl State {
    /// What a window shows to window-list clients now.
    fn shown(&self, w: &Window) -> Shown {
        let info = self.window_info(w);
        let mut states = Vec::new();
        if info.maximized {
            states.push(0);
        }
        if info.minimized {
            states.push(1);
        }
        if self.active_window.as_ref() == Some(w) {
            states.push(2);
        }
        if info.fullscreen {
            states.push(3);
        }
        Shown {
            title: info.title,
            app_id: info.app_id,
            states,
            outputs: self.space.outputs_for_element(w),
            parent: info.parent,
        }
    }

    /// The wlr handle a client has for window `id`.
    fn wlr_handle_for(&self, id: u64, client: &ClientId) -> Option<ZwlrForeignToplevelHandleV1> {
        let e = self
            .protocols
            .toplevels
            .entries
            .iter()
            .find(|e| e.id == id)?;
        e.wlr
            .iter()
            .find(|h| h.client().is_some_and(|c| &c.id() == client))
            .cloned()
    }

    /// Announces window `id` to one wlr manager.
    fn wlr_announce(&mut self, manager: &ZwlrForeignToplevelManagerV1, id: u64) {
        let Some(client) = manager.client() else {
            return;
        };
        let Some(e) = self
            .protocols
            .toplevels
            .entries
            .iter()
            .position(|e| e.id == id)
        else {
            return;
        };
        let Ok(h) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, State>(
            &self.display_handle,
            manager.version(),
            id,
        ) else {
            return;
        };
        manager.toplevel(&h);
        let shown = self.protocols.toplevels.entries[e].shown.clone();
        let parent = shown
            .parent
            .and_then(|p| self.wlr_handle_for(p, &client.id()));
        send_wlr(&h, None, &shown, parent.as_ref());
        self.protocols.toplevels.entries[e].wlr.push(h);
    }

    /// Hook (`ipc_window_added`): a toplevel was mapped.
    pub fn toplevel_added(&mut self, w: &Window) {
        let id = window_id(w);
        if self.protocols.toplevels.entries.iter().any(|e| e.id == id) {
            return;
        }
        let shown = self.shown(w);
        let ext = self
            .protocols
            .toplevels
            .list
            .new_toplevel::<State>(shown.title.clone(), shown.app_id.clone());
        ext.send_done();
        self.protocols.toplevels.entries.push(Entry {
            id,
            ext,
            wlr: Vec::new(),
            shown,
        });
        let managers = self.protocols.toplevels.managers.clone();
        for m in &managers {
            self.wlr_announce(m, id);
        }
    }

    /// Hook (`ipc_window_changed`).
    pub fn toplevel_changed(&mut self, id: u64) {
        self.protocols.toplevels.mark(id);
    }

    /// Hook (`ipc_active_window_changed`): the old and new active windows
    /// change their `activated` state.
    pub fn toplevel_active_changed(&mut self) {
        let new = self.active_window.as_ref().map(window_id);
        let t = &mut self.protocols.toplevels;
        if let Some(old) = std::mem::replace(&mut t.active, new) {
            t.mark(old);
        }
        if let Some(new) = new {
            t.mark(new);
        }
    }

    /// Hook (`ipc_outputs_changed`): windows may now be on other outputs,
    /// and captured outputs may be gone.
    pub fn toplevels_outputs_changed(&mut self) {
        let gone: Vec<_> = self
            .protocols
            .capture
            .mirrors
            .iter()
            .filter_map(|m| match &m.key {
                super::capture::SourceKey::Output(o) if self.space.output_geometry(o).is_none() => {
                    Some(m.key.clone())
                }
                _ => None,
            })
            .collect();
        for key in gone {
            self.capture_source_gone(&key);
        }
        let t = &mut self.protocols.toplevels;
        for i in 0..t.entries.len() {
            let id = t.entries[i].id;
            t.mark(id);
        }
    }

    /// Hook (`OutputHandler::output_bound`): a client bound an output after
    /// its window list; its handles on that output enter it now (as wlroots
    /// does).
    pub fn toplevel_output_bound(
        &mut self,
        output: &Output,
        wl_output: &smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        let Some(client) = wl_output.client() else {
            return;
        };
        for e in &self.protocols.toplevels.entries {
            if !e.shown.outputs.contains(output) {
                continue;
            }
            for h in e
                .wlr
                .iter()
                .filter(|h| h.client().is_some_and(|c| c == client))
            {
                h.output_enter(wl_output);
                h.done();
            }
        }
    }

    /// The window an ext-foreign-toplevel handle stands for.
    pub fn toplevel_id_for_ext(
        &self,
        handle: &smithay::reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    ) -> Option<u64> {
        let h = ForeignToplevelHandle::from_resource(handle)?;
        let ident = h.identifier();
        self.protocols
            .toplevels
            .entries
            .iter()
            .find(|e| e.ext.identifier() == ident)
            .map(|e| e.id)
    }

    /// Hook (`ipc_window_removed`).
    pub fn toplevel_removed(&mut self, id: u64) {
        self.capture_source_gone(&super::capture::SourceKey::Window(id));
        let t = &mut self.protocols.toplevels;
        t.dirty.retain(|&d| d != id);
        if let Some(pos) = t.entries.iter().position(|e| e.id == id) {
            let e = t.entries.remove(pos);
            t.list.remove_toplevel(&e.ext);
            for h in &e.wlr {
                h.closed();
            }
        }
    }

    /// Hook (after dispatch): sends what changed, once per window.
    pub fn toplevels_after_dispatch(&mut self) {
        if self.protocols.toplevels.dirty.is_empty() {
            return;
        }
        for id in std::mem::take(&mut self.protocols.toplevels.dirty) {
            let Some(w) = self.all_windows().find(|w| window_id(w) == id).cloned() else {
                continue;
            };
            let new = self.shown(&w);
            let Some(pos) = self
                .protocols
                .toplevels
                .entries
                .iter()
                .position(|e| e.id == id)
            else {
                continue;
            };
            let old = self.protocols.toplevels.entries[pos].shown.clone();
            if old == new {
                continue;
            }
            let e = &self.protocols.toplevels.entries[pos];
            if old.title != new.title || old.app_id != new.app_id {
                e.ext.send_title(&new.title);
                e.ext.send_app_id(&new.app_id);
                e.ext.send_done();
            }
            for h in &e.wlr {
                let parent = h
                    .client()
                    .and_then(|c| new.parent.and_then(|p| self.wlr_handle_for(p, &c.id())));
                send_wlr(h, Some(&old), &new, parent.as_ref());
            }
            self.protocols.toplevels.entries[pos].shown = new;
        }
    }

    /// Runs a window request as the IPC would.
    pub(super) fn toplevel_request(&mut self, req: Request) {
        if let Err(e) = self.handle_request(PROTOCOL_CLIENT, req) {
            tracing::info!("foreign toplevel request: {e}");
        }
    }
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn bind(
        state: &mut State,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ());
        let ids: Vec<u64> = state
            .protocols
            .toplevels
            .entries
            .iter()
            .map(|e| e.id)
            .collect();
        for id in ids {
            state.wlr_announce(&manager, id);
        }
        state.protocols.toplevels.managers.push(manager);
    }

    fn can_view(client: Client, _data: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _client: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request {
            state.protocols.toplevels.managers.retain(|m| m != resource);
            resource.finished();
        }
    }

    fn destroyed(
        state: &mut State,
        _client: ClientId,
        resource: &ZwlrForeignToplevelManagerV1,
        _data: &(),
    ) {
        state.protocols.toplevels.managers.retain(|m| m != resource);
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, u64> for State {
    fn request(
        state: &mut State,
        _client: &Client,
        _resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        id: &u64,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request as R;
        let id = *id;
        let Some(shown) = state
            .protocols
            .toplevels
            .entries
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.shown.clone())
        else {
            return;
        };
        let has = |s: u32| shown.states.contains(&s);
        match request {
            R::Activate { .. } => state.toplevel_request(Request::ActivateWindow { id }),
            R::Close => state.toplevel_request(Request::CloseWindow { id }),
            R::SetMaximized if !has(0) => state.toplevel_request(Request::ToggleMaximize { id }),
            R::UnsetMaximized if has(0) => state.toplevel_request(Request::ToggleMaximize { id }),
            R::SetMinimized => state.toplevel_request(Request::SetMinimized {
                id,
                minimized: true,
            }),
            R::UnsetMinimized => state.toplevel_request(Request::SetMinimized {
                id,
                minimized: false,
            }),
            R::SetFullscreen { .. } if !has(3) => state.toplevel_request(Request::WindowAction {
                id,
                action: caelum_config::Action::ToggleFullscreen,
                menu: false,
            }),
            R::UnsetFullscreen if has(3) => state.toplevel_request(Request::WindowAction {
                id,
                action: caelum_config::Action::ToggleFullscreen,
                menu: false,
            }),
            // A task manager's icon for the minimize animation. Caelum's
            // shell has no task manager (the user's panel has none), so
            // `wm::effects` squashes into the window's centre, as KWin does
            // without an icon geometry.
            R::SetRectangle { .. } => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _client: ClientId,
        resource: &ZwlrForeignToplevelHandleV1,
        id: &u64,
    ) {
        if let Some(e) = state
            .protocols
            .toplevels
            .entries
            .iter_mut()
            .find(|e| e.id == *id)
        {
            e.wlr.retain(|h| h != resource);
        }
    }
}
