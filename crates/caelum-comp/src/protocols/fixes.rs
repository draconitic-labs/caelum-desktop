//! `wl_fixes` v1 (core Wayland 1.24): `destroy_registry` lets a client
//! drop a `wl_registry` it no longer reads, which the core protocol has no
//! request for; Qt 6.11, SDL3, Chrome, Firefox and winewayland use it.
//! The backend then sends `delete_id` and stops broadcasting globals to
//! that registry. KWin offers v2, whose `ack_global_remove` needs globals
//! kept until every client acknowledged their removal; Caelum removes them
//! at once, so it stays at v1.

use smithay::reexports::wayland_server::protocol::wl_fixes::{self, WlFixes};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, WlFixes, _>(1, ());
}

impl GlobalDispatch<WlFixes, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlFixes>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlFixes, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &WlFixes,
        request: wl_fixes::Request,
        _: &(),
        dh: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        if let wl_fixes::Request::DestroyRegistry { registry } = request {
            // A registry the client already destroyed is an invalid id;
            // nothing to do then.
            let _ = dh.backend_handle().destroy_object::<State>(&registry.id());
        }
    }
}
