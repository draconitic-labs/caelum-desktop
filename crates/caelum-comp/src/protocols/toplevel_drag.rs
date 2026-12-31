//! `xdg_toplevel_drag_manager_v1` (version 1): a window moved along with a
//! drag and drop, as Chrome and Chromium tear tabs off and Qt floats dock
//! widgets. KWin's semantics (`xdgtopleveldrag_v1.cpp` and
//! `DragAndDropInputFilter` in `input.cpp`, 6.8.4):
//!
//! - when a drag starts whose data source has a toplevel drag, and again
//!   whenever another toplevel is attached, the attached window (once
//!   mapped) is put at the pointer less the attach offset, kept above and
//!   moved with the pointer as by its title bar (`wm::grabs::DrivenMove`:
//!   snapping, electric borders, quick tiling);
//! - it is not a drop target (`State::under` skips it);
//! - when the drag ends (dropped or cancelled) its keep-above is restored,
//!   the move ends where it is, and it is raised and focused.
//!
//! Unmapping an attached window detaches it. `attach` while a valid toplevel
//! is attached is the `toplevel_attached` error, `destroy` during the drag
//! `ongoing_drag`. KWin refuses `destroy` for any source not yet dropped or
//! cancelled, a source never dragged included; this refuses it only while
//! the drag is under way. Pointer drags only (KWin also follows tablet
//! drags).
//!
//! Hooks: `seat.rs` (`dnd_requested`, `dropped`, `cancelled`), `input.rs`
//! (`pointer_motion_to`, `under`), `protocols_after_dispatch`.

use std::any::Any;
use std::sync::Mutex;

use smithay::desktop::Window;
use smithay::input::dnd::Source;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel;
use smithay::reexports::wayland_protocols::xdg::toplevel_drag::v1::server::xdg_toplevel_drag_manager_v1::{
    self, XdgToplevelDragManagerV1,
};
use smithay::reexports::wayland_protocols::xdg::toplevel_drag::v1::server::xdg_toplevel_drag_v1::{
    self, XdgToplevelDragV1,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_data_source::WlDataSource;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use crate::state::State;
use crate::wm::WmData;
use crate::wm::grabs::DrivenMove;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, XdgToplevelDragManagerV1, _>(1, ());
}

/// The protocol's state (`Protocols::toplevel_drag`).
#[derive(Default)]
pub struct ToplevelDrags {
    /// Live toplevel drag objects, newest last (a source's newest one wins,
    /// as in KWin).
    drags: Vec<XdgToplevelDragV1>,
    /// The drag under way, when its source has a toplevel drag.
    active: Option<Active>,
}

struct Active {
    drag: XdgToplevelDragV1,
    /// The drag ended (`seat.rs`, inside the pointer grab); the window is
    /// let go after the dispatch.
    ended: bool,
    moving: Option<Moving>,
}

/// The window moving with the drag.
struct Moving {
    window: Window,
    /// Its keep-above before the drag (KWin's `m_wasKeepAbove`).
    keep_above: bool,
    /// `None` when no move could start (another move or resize under way).
    mv: Option<DrivenMove>,
}

/// A toplevel drag object's data.
pub struct Data {
    source: WlDataSource,
    attached: Mutex<Option<Attached>>,
}

#[derive(Clone)]
struct Attached {
    toplevel: XdgToplevel,
    /// The pointer's spot in the window geometry.
    offset: Point<i32, Logical>,
    /// Seen mapped: unmapped again, it is detached (KWin's
    /// `resetOccurred`).
    mapped: bool,
}

impl State {
    /// The mapped window of `toplevel`.
    fn toplevel_drag_window(&self, toplevel: &XdgToplevel) -> Option<Window> {
        let t = self.xdg_shell_state.get_toplevel(toplevel)?;
        let w = self.window_for_surface(t.wl_surface())?;
        WmData::get(&w).managed.get().then_some(w)
    }

    /// Hook (`seat.rs`): a pointer drag of `source` starts.
    pub fn toplevel_drag_started<S: Source>(&mut self, source: &S) {
        if let Some(old) = self.protocols.toplevel_drag.active.take()
            && let Some(m) = old.moving
        {
            self.toplevel_drag_release(m, false);
        }
        let Some(source) = (source as &dyn Any).downcast_ref::<WlDataSource>() else {
            return;
        };
        let drag = self
            .protocols
            .toplevel_drag
            .drags
            .iter()
            .rev()
            .find(|d| d.is_alive() && d.data::<Data>().is_some_and(|x| &x.source == source));
        self.protocols.toplevel_drag.active = drag.map(|d| Active {
            drag: d.clone(),
            ended: false,
            moving: None,
        });
    }

    /// Hook (`seat.rs`): the drag was dropped or cancelled.
    pub fn toplevel_drag_ended(&mut self) {
        if let Some(a) = &mut self.protocols.toplevel_drag.active {
            a.ended = true;
        }
    }

    /// Hook (`input.rs`, before the pointer moves to `pos`): the dragged
    /// window follows (KWin's `updateInteractiveMoveResize`).
    pub fn toplevel_drag_motion(&mut self, pos: Point<f64, Logical>) {
        let Some(mut mv) = moving(self).and_then(|m| m.mv.take()) else {
            return;
        };
        mv.motion(self, pos);
        match moving(self) {
            Some(m) => m.mv = Some(mv),
            None => mv.end(self),
        }
    }

    /// `w` moves with the drag, so it is no drop target.
    pub fn toplevel_drag_moving(&self, w: &Window) -> bool {
        self.protocols
            .toplevel_drag
            .active
            .as_ref()
            .and_then(|a| a.moving.as_ref())
            .is_some_and(|m| &m.window == w)
    }

    /// Hook (`protocols_after_dispatch`): takes up an attached window once
    /// it is mapped, and lets it go once the drag ended.
    pub fn toplevel_drag_after_dispatch(&mut self) {
        let Some(active) = &self.protocols.toplevel_drag.active else {
            return;
        };
        if active.ended {
            if let Some(m) = self
                .protocols
                .toplevel_drag
                .active
                .take()
                .and_then(|a| a.moving)
            {
                self.toplevel_drag_release(m, true);
            }
            return;
        }
        let drag = active.drag.clone();
        let current = active.moving.as_ref().map(|m| m.window.clone());
        let Some(data) = drag.data::<Data>().filter(|_| drag.is_alive()) else {
            return;
        };
        let Some(att) = data.attached.lock().unwrap().clone() else {
            return;
        };
        let Some(window) = self.toplevel_drag_window(&att.toplevel) else {
            if att.mapped {
                *data.attached.lock().unwrap() = None;
            }
            return;
        };
        if !att.mapped
            && let Some(a) = data.attached.lock().unwrap().as_mut()
        {
            a.mapped = true;
        }
        if current.as_ref() == Some(&window) {
            return;
        }
        let old = self
            .protocols
            .toplevel_drag
            .active
            .as_mut()
            .and_then(|a| a.moving.take());
        if let Some(m) = old {
            self.toplevel_drag_release(m, false);
        }
        // KWin's `setupDraggedToplevel`.
        let pos = self.pointer.current_location();
        let keep_above = WmData::get(&window).keep_above.get();
        self.wm_place_at(&window, (pos - att.offset.to_f64()).to_i32_round());
        self.wm_set_keep_above(&window, true);
        let mv = self
            .pointer
            .grab_start_data()
            .and_then(|start| self.wm_driven_move(&window, start));
        let m = Moving {
            window,
            keep_above,
            mv,
        };
        match &mut self.protocols.toplevel_drag.active {
            Some(a) => a.moving = Some(m),
            None => self.toplevel_drag_release(m, false),
        }
    }

    /// Lets the dragged window go; at the drag's end it is also raised and
    /// focused (KWin's `dragEnded`).
    fn toplevel_drag_release(&mut self, m: Moving, ended: bool) {
        let managed = WmData::get(&m.window).managed.get();
        if managed {
            self.wm_set_keep_above(&m.window, m.keep_above);
        }
        if let Some(mv) = m.mv {
            mv.end(self);
        }
        if ended && managed {
            self.wm_raise(&m.window);
            self.focus_window(&m.window, SERIAL_COUNTER.next_serial());
        }
    }
}

/// The window moving with the drag under way.
fn moving(state: &mut State) -> Option<&mut Moving> {
    state
        .protocols
        .toplevel_drag
        .active
        .as_mut()
        .and_then(|a| a.moving.as_mut())
}

impl GlobalDispatch<XdgToplevelDragManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<XdgToplevelDragManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<XdgToplevelDragManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &XdgToplevelDragManagerV1,
        request: xdg_toplevel_drag_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let xdg_toplevel_drag_manager_v1::Request::GetXdgToplevelDrag { id, data_source } =
            request
        {
            let drag = data_init.init(
                id,
                Data {
                    source: data_source,
                    attached: Mutex::new(None),
                },
            );
            let drags = &mut state.protocols.toplevel_drag.drags;
            drags.retain(|d| d.is_alive());
            drags.push(drag);
        }
    }
}

impl Dispatch<XdgToplevelDragV1, Data> for State {
    fn request(
        state: &mut State,
        _: &Client,
        drag: &XdgToplevelDragV1,
        request: xdg_toplevel_drag_v1::Request,
        data: &Data,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        match request {
            xdg_toplevel_drag_v1::Request::Attach {
                toplevel,
                x_offset,
                y_offset,
            } => {
                let old = data.attached.lock().unwrap().clone();
                let valid = old.is_some_and(|a| {
                    a.toplevel.is_alive()
                        && (!a.mapped || state.toplevel_drag_window(&a.toplevel).is_some())
                });
                if valid {
                    drag.post_error(
                        xdg_toplevel_drag_v1::Error::ToplevelAttached,
                        "valid toplevel already attached",
                    );
                    return;
                }
                *data.attached.lock().unwrap() = Some(Attached {
                    toplevel,
                    offset: Point::from((x_offset, y_offset)),
                    mapped: false,
                });
            }
            xdg_toplevel_drag_v1::Request::Destroy => {
                let ongoing = state
                    .protocols
                    .toplevel_drag
                    .active
                    .as_ref()
                    .is_some_and(|a| &a.drag == drag && !a.ended);
                if ongoing {
                    drag.post_error(
                        xdg_toplevel_drag_v1::Error::OngoingDrag,
                        "drag has not ended",
                    );
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut State, _: ClientId, drag: &XdgToplevelDragV1, _: &Data) {
        state.protocols.toplevel_drag.drags.retain(|d| d != drag);
    }
}
