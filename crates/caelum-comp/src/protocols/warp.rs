//! Pointer warping (`wp_pointer_warp_v1` v1), with KWin's checks
//! (`pointer_input.cpp`): honoured only when `serial` is the pointer focus's
//! enter serial and the point lies within the surface's bounding rectangle
//! (subsurfaces included); the pointer goes to that point of the surface.
//! While the pointer is locked it is only placed there (KWin keeps the
//! point as the lock's cursor hint), as a lock's own hint is
//! (`protocols/input.rs`).

use smithay::desktop::utils::bbox_from_surface_tree;
use smithay::reexports::wayland_protocols::wp::pointer_warp::v1::server::wp_pointer_warp_v1::{
    self, WpPointerWarpV1,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New,
};
use smithay::utils::{Logical, Point, Serial};
use smithay::wayland::compositor::{SubsurfaceCachedState, get_parent, with_states};
use smithay::wayland::pointer_constraints::with_pointer_constraint;

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, WpPointerWarpV1, _>(1, ());
}

/// `surface`'s main surface and where `surface` lies in it.
fn in_main(surface: &WlSurface) -> (WlSurface, Point<i32, Logical>) {
    let mut s = surface.clone();
    let mut offset = Point::default();
    while let Some(parent) = get_parent(&s) {
        offset += with_states(&s, |states| {
            states
                .cached_state
                .get::<SubsurfaceCachedState>()
                .current()
                .location
        });
        s = parent;
    }
    (s, offset)
}

impl State {
    fn pointer_warp(&mut self, surface: &WlSurface, point: Point<f64, Logical>, serial: u32) {
        let pointer = self.pointer.clone();
        if pointer.last_enter() != Some(Serial::from(serial)) {
            return;
        }
        if !bbox_from_surface_tree(surface, (0, 0))
            .to_f64()
            .contains(point)
        {
            return;
        }
        // The focus (its origin on screen) must be part of the same window.
        let (_, Some((focus, origin))) = self.under(pointer.current_location()) else {
            return;
        };
        let (main, offset) = in_main(surface);
        let (focus_main, focus_offset) = in_main(&focus);
        if main != focus_main {
            return;
        }
        let to = origin - focus_offset.to_f64() + offset.to_f64() + point;
        let locked =
            with_pointer_constraint(&focus, &pointer, |c| c.is_some_and(|c| c.is_active()));
        if locked {
            pointer.set_location(to);
            self.cursor.output = self.output_at(to);
        } else {
            self.pointer_motion_to(to, 0);
        }
    }
}

impl GlobalDispatch<WpPointerWarpV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpPointerWarpV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpPointerWarpV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &WpPointerWarpV1,
        request: wp_pointer_warp_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        if let wp_pointer_warp_v1::Request::WarpPointer {
            surface,
            x,
            y,
            serial,
            ..
        } = request
        {
            state.pointer_warp(&surface, Point::from((x, y)), serial);
        }
    }
}
