//! Geometry changes with correct configure sequencing.
//!
//! A change that needs a new size sends a configure and keeps the new
//! location pending against its serial; the location is applied at the
//! commit that acks that serial, so location and size change in the same
//! frame. During an interactive resize from the left or top edge, the
//! location is computed at each commit from the size the client actually
//! committed, which keeps the far edges still (`anchor_keeps_far_edge`).

use smithay::desktop::{Window, WindowSurface};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Serial, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{ToplevelState, ToplevelSurface, XdgToplevelSurfaceData};

use super::{Pending, WmData};
use crate::shell::decoration;
use crate::state::State;

/// The configure serial the client last committed with.
pub fn acked_serial(tl: &ToplevelSurface) -> Option<Serial> {
    with_states(tl.wl_surface(), |s| {
        s.data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|d| d.lock().unwrap().current_serial)
    })
}

/// The client rectangle inside `frame` for a window with (`ssd`) or without
/// a title bar.
pub fn client_rect(frame: Rectangle<i32, Logical>, titlebar: i32) -> Rectangle<i32, Logical> {
    Rectangle::new(
        (frame.loc.x, frame.loc.y + titlebar).into(),
        (frame.size.w, (frame.size.h - titlebar).max(1)).into(),
    )
}

/// Whether a window of `size` covers all of an area of `area`.
pub fn fills(size: Size<i32, Logical>, area: Size<i32, Logical>) -> bool {
    size.w >= area.w && size.h >= area.h
}

impl State {
    /// Asks `w` to take the client rectangle `rect` (global), with `f`
    /// applied to its pending xdg state. Same-size changes move at once;
    /// others move when the client commits the new size (D3).
    pub fn wm_configure(
        &mut self,
        w: &Window,
        rect: Rectangle<i32, Logical>,
        f: impl FnOnce(&mut ToplevelState),
    ) {
        let d = WmData::get(w);
        match w.underlying_surface() {
            WindowSurface::Wayland(tl) => {
                tl.with_pending_state(|s| {
                    s.size = Some(rect.size);
                    f(s);
                });
                let serial = if tl.is_initial_configure_sent() {
                    tl.send_pending_configure()
                } else {
                    None
                };
                let same_size = w.geometry().size == rect.size;
                match serial {
                    Some(serial) if !same_size => d.pending.set(Some(Pending {
                        serial,
                        loc: rect.loc,
                        own_size: false,
                    })),
                    // A configure for this size is already on its way: move
                    // its target, not the window.
                    None if !same_size && d.pending.get().is_some() => {
                        if let Some(mut p) = d.pending.get() {
                            p.loc = rect.loc;
                            p.own_size = false;
                            d.pending.set(Some(p));
                        }
                    }
                    _ => {
                        d.pending.set(None);
                        self.wm_place_at(w, rect.loc);
                    }
                }
            }
            WindowSurface::X11(x) => {
                d.x11_extents.set(x.gtk_frame_extents());
                if let Err(e) = x.configure(crate::xwayland::x11_rect(x.gtk_frame_extents(), rect))
                {
                    tracing::debug!("X11 configure: {e}");
                }
                self.wm_x11_frame_extents(w);
                self.wm_place_at(w, rect.loc);
            }
        }
        self.ipc_window_changed(w);
    }

    /// Asks `w` to take the frame `frame` (title bar included), as a free,
    /// non-fullscreen window with title bar if it has one.
    pub fn wm_set_frame(
        &mut self,
        w: &Window,
        frame: Rectangle<i32, Logical>,
        f: impl FnOnce(&mut ToplevelState),
    ) {
        let th = decoration::titlebar_height_next(&self.config, w);
        self.wm_configure(w, client_rect(frame, th), f);
    }

    /// Frees a window that never was: it opened maximized or fullscreen,
    /// so no frame is saved. The client is asked for its own size, the one
    /// it remembers (KWin's `maximize` and `setFullScreen` ask with an empty
    /// size), and the window is placed by it as a new one is (`wm_commit`).
    pub(super) fn wm_free_own_size(&mut self, w: &Window, f: impl FnOnce(&mut ToplevelState)) {
        let Some(tl) = w.toplevel() else {
            // X11 windows are told a size.
            if let Some(output) = self.wm_output_of(w) {
                self.wm_set_frame(w, self.wm_default_frame(&output), f);
            }
            return;
        };
        tl.with_pending_state(|s| {
            s.size = None;
            f(s);
        });
        let d = WmData::get(w);
        if tl.is_initial_configure_sent()
            && let Some(serial) = tl.send_pending_configure()
            && d.managed.get()
        {
            d.pending.set(Some(Pending {
                serial,
                loc: self.wm_loc(w),
                own_size: true,
            }));
        }
        self.ipc_window_changed(w);
    }

    /// The client drew the size [`State::wm_free_own_size`] asked for.
    fn wm_place_own_size(&mut self, w: &Window) {
        let Some(output) = self.wm_output_of(w) else {
            return;
        };
        let area = self.work_area(&output);
        let size = self.wm_frame(w).size;
        if fills(size, area.size) {
            // It kept the size it had, so nothing would seem to happen.
            self.wm_set_frame(w, self.wm_default_frame(&output), |_| {});
            return;
        }
        let loc = self.wm_initial_frame_loc(w, size, area);
        let th = decoration::titlebar_height(&self.config, w);
        self.wm_place_at(w, (loc.x, loc.y + th).into());
    }

    /// Moves `w`'s client area to `loc` without changing its stacking
    /// position (or records it while the window is out of the `Space`).
    pub fn wm_place_at(&mut self, w: &Window, loc: Point<i32, Logical>) {
        self.wm_x11_moved(w, loc);
        let Some(old) = self.space.element_location(w) else {
            WmData::get(w).saved_loc.set(Some(loc));
            return;
        };
        if old == loc {
            return;
        }
        let before = self.space.outputs_for_element(w);
        let above: Vec<Window> = self
            .space
            .elements()
            .skip_while(|e| *e != w)
            .skip(1)
            .cloned()
            .collect();
        self.space.map_element(w.clone(), loc, false);
        for e in &above {
            self.space.raise_element(e, false);
        }
        for o in before.into_iter().chain(self.space.outputs_for_element(w)) {
            self.queue_redraw(&o);
        }
        self.ipc_window_changed(w);
        self.wm_geometry_changed(w);
    }

    /// The commit hook: applies pending locations and resize anchoring.
    pub fn wm_commit(&mut self, surface: &WlSurface) {
        let Some(w) = self.wm_window_for_toplevel(surface) else {
            return;
        };
        self.wm_switcher_view_commit(&w);
        let d = WmData::get(&w);
        let WindowSurface::Wayland(tl) = w.underlying_surface() else {
            return;
        };
        // Its own size limits (`set_min_size`, `set_max_size`).
        if d.client_limits.get() != super::grabs::client_limits(&w) {
            self.wm_limits_changed(&w);
        }
        let acked = acked_serial(tl);
        let done = |s: Serial| acked.is_some_and(|a| a.is_no_older_than(&s));
        let size = w.geometry().size;
        let resized = d.last_size.replace(size) != size;
        if let Some(p) = d.pending.get()
            && done(p.serial)
        {
            d.pending.set(None);
            if p.own_size {
                self.wm_place_own_size(&w);
            } else {
                self.wm_place_at(&w, p.loc);
            }
        }
        self.fx_frame_settled(&w);
        if let Some(r) = d.resize.get() {
            let mut loc = self.wm_loc(&w);
            if r.edges.left {
                loc.x = r.initial_loc.x + r.initial_size.w - size.w;
            }
            if r.edges.top {
                loc.y = r.initial_loc.y + r.initial_size.h - size.h;
            }
            self.wm_place_at(&w, loc);
            if r.until.is_some_and(done) {
                d.resize.set(None);
            } else {
                self.wm_resize_commit(&w);
            }
        }
        if resized {
            self.wm_keep_on_screen(&w);
            self.ipc_window_changed(&w);
            self.wm_geometry_changed(&w);
        }
    }

    /// Something about `w`'s geometry changed: rules that watch it.
    pub fn wm_geometry_changed(&mut self, w: &Window) {
        self.wm_dock_watch_geometry(w);
    }
}

/// Sets or clears an xdg state flag.
pub fn set_state(s: &mut ToplevelState, state: xdg_toplevel::State, on: bool) {
    if on {
        s.states.set(state);
    } else {
        s.states.unset(state);
    }
}
