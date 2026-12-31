//! KDE's per-surface effect hints that carry no drawing of their own.
//!
//! `org_kde_kwin_slide_manager` v1 (KWin's `SlideManagerInterface`): a
//! client asks for its surface to slide in and out from a screen edge
//! (Plasma's panels' popups, the launcher, notifications through
//! `KWindowEffects::slideWindow`). This module keeps the hint; the effect
//! that animates it (`wm/effects.rs`, KWin's `slidingpopups`) reads it with
//! [`slide_of`] and owns the durations.
//!
//! As in KWin: `create` and `unset` are double-buffered with the surface's
//! commit; the slide object's own `commit` applies its location and offset
//! at once; a released slide object counts as no slide (KWin holds it by
//! `QPointer`).

use std::sync::Mutex;

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::{Cacheable, with_states};
use wayland_protocols_plasma::slide::server::org_kde_kwin_slide::{self, OrgKdeKwinSlide};
use wayland_protocols_plasma::slide::server::org_kde_kwin_slide_manager::{
    self, OrgKdeKwinSlideManager,
};

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, OrgKdeKwinSlideManager, _>(1, ());
}

/// The screen edge a surface slides from (`org_kde_kwin_slide.location`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlideLocation {
    Left,
    Top,
    Right,
    Bottom,
}

/// A surface's committed slide hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slide {
    pub location: SlideLocation,
    /// The distance from the screen edge where the slide begins; -1 when
    /// the client leaves it to the compositor (KWin's slidingpopups then
    /// starts at the surface's own edge).
    pub offset: i32,
}

/// The slide `surface` committed last: `None` when it has none, its slide
/// object was released or never committed, or the surface is gone. Read
/// by the sliding popups (`wm::effects::keep_slide`, `slide_shown`).
pub fn slide_of(surface: &WlSurface) -> Option<Slide> {
    if !surface.is_alive() {
        return None;
    }
    let slide = with_states(surface, |states| {
        states.cached_state.get::<Slot>().current().0.clone()
    })?;
    if !slide.is_alive() {
        return None;
    }
    *slide.data::<SlideObject>()?.0.lock().unwrap()
}

/// The slide object in `surface`'s committed slot, released or not: a new
/// one there is KWin's `slideOnShowHideChanged`.
pub fn slide_object(surface: &WlSurface) -> Option<OrgKdeKwinSlide> {
    if !surface.is_alive() {
        return None;
    }
    with_states(surface, |states| {
        states.cached_state.get::<Slot>().current().0.clone()
    })
}

/// The surface's slide object, double-buffered (KWin's `SurfaceState::slide`).
#[derive(Debug, Default, Clone)]
struct Slot(Option<OrgKdeKwinSlide>);

impl Cacheable for Slot {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

fn set_pending(surface: &WlSurface, slide: Option<OrgKdeKwinSlide>) {
    with_states(surface, |states| {
        states.cached_state.get::<Slot>().pending().0 = slide;
    });
}

/// A slide object: what `set_location` and `set_offset` gave since the last
/// `commit`, and the committed hint.
#[derive(Debug)]
pub struct SlideObject(Mutex<Option<Slide>>, Mutex<Slide>);

impl Default for SlideObject {
    fn default() -> Self {
        // KWin leaves these unset; a client always sets the location.
        SlideObject(
            Mutex::new(None),
            Mutex::new(Slide {
                location: SlideLocation::Bottom,
                offset: -1,
            }),
        )
    }
}

impl GlobalDispatch<OrgKdeKwinSlideManager, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<OrgKdeKwinSlideManager>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<OrgKdeKwinSlideManager, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &OrgKdeKwinSlideManager,
        request: org_kde_kwin_slide_manager::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use org_kde_kwin_slide_manager::Request;
        match request {
            Request::Create { id, surface } => {
                let slide = data_init.init(id, SlideObject::default());
                set_pending(&surface, Some(slide));
            }
            Request::Unset { surface } => set_pending(&surface, None),
            _ => {}
        }
    }
}

impl Dispatch<OrgKdeKwinSlide, SlideObject> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &OrgKdeKwinSlide,
        request: org_kde_kwin_slide::Request,
        data: &SlideObject,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use org_kde_kwin_slide::Request;
        let mut pending = data.1.lock().unwrap();
        match request {
            Request::SetLocation { location } => {
                pending.location = match location {
                    0 => SlideLocation::Left,
                    1 => SlideLocation::Top,
                    2 => SlideLocation::Right,
                    _ => SlideLocation::Bottom,
                }
            }
            Request::SetOffset { offset } => pending.offset = offset,
            Request::Commit => *data.0.lock().unwrap() = Some(*pending),
            Request::Release => {}
            _ => {}
        }
    }
}
