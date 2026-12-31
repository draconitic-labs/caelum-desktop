//! Interactive move and resize, ported from KWin's interactive
//! move-resize (window.cpp): the pointer keeps its relative spot in the
//! frame (`interactiveMoveOffset`), moves snap (snap.rs) and keep the
//! title bar reachable, a maximized or tiled window leaves its layout on
//! the first move, dropping on a screen edge tiles or maximizes
//! (quick-tile zones), and Shift drops into a custom tile. Title-bar and
//! border presses start after KDE's drag distance or after the press has
//! been held for KDE's drag time (KWin's delayed move-resize); Meta+drag
//! and client requests start at once. Also the kill-window mode.

use std::time::Duration;

use smithay::backend::input::ButtonState;
use smithay::desktop::{Window, WindowSurface};
use smithay::output::Output;
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
    GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
    GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
    MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
};
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xs;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::SurfaceCachedState;

use super::geometry::{client_rect, set_state};
use super::tile::{self, Zone};
use super::{Edges, Layout, Resize, WmData, snap};
use crate::input::BTN_LEFT;
use crate::shell::decoration;
use crate::state::State;

/// KDE's default drag distance (`StartDragDist`, Manhattan length).
const DRAG_DISTANCE: f64 = 10.0;
/// KDE's default drag time (`StartDragTime`, Qt's `startDragTime`): a
/// decoration press held this long starts the move or resize without
/// motion (KWin's `startDelayedInteractiveMoveResize`).
const DRAG_TIME: Duration = Duration::from_millis(500);
/// KWin's wait before a zone at an inner border (one shared with another
/// output) takes effect, so crossing to the next output does not tile.
const INNER_BORDER_DELAY: Duration = Duration::from_millis(250);
/// KWin's `minVisibleArea` width.
pub(super) const MIN_VISIBLE_W: i32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Move,
    Resize(Edges),
}

/// The part of a move or resize that timers reach (the grab itself is
/// owned by the pointer).
#[derive(Default)]
pub struct Interactive {
    /// The grab has started: past the drag distance, after the drag time,
    /// or at once.
    started: bool,
    /// KWin's delayed move-resize timer, while a decoration press waits.
    hold: Option<RegistrationToken>,
    /// KWin's electric border mode: the quick tile or maximize of the zone
    /// the pointer is in.
    mode: Option<Layout>,
    /// KWin's `m_electricMaximizing`: releasing now applies `mode` (and
    /// the outline shows it).
    maximizing: bool,
    /// KWin's `m_electricMaximizingDelay`, at a border shared with another
    /// output.
    delay: Option<RegistrationToken>,
    /// KWin's `interactiveMoveResizeAnchor`: the pointer at the last move
    /// (the pointer cannot be asked from inside a grab).
    anchor: Point<f64, Logical>,
    /// The started grab moves (KWin's `isInteractiveMove`).
    moving: bool,
}

/// The cursor for a resize edge (KWin's `updateInteractiveMoveResizeCursor`).
pub fn edge_cursor(e: Edges) -> CursorIcon {
    match (e.left, e.right, e.top, e.bottom) {
        (true, _, true, _) => CursorIcon::NwResize,
        (_, true, true, _) => CursorIcon::NeResize,
        (true, _, _, true) => CursorIcon::SwResize,
        (_, true, _, true) => CursorIcon::SeResize,
        (true, ..) => CursorIcon::WResize,
        (_, true, ..) => CursorIcon::EResize,
        (_, _, true, _) => CursorIcon::NResize,
        (_, _, _, true) => CursorIcon::SResize,
        _ => CursorIcon::Default,
    }
}

/// A move or resize following the pointer.
pub struct WmGrab {
    start_data: GrabStartData<State>,
    window: Window,
    kind: Kind,
    /// The pointer's spot in the frame, as fractions of its size.
    offset: (f64, f64),
    /// The frame when the grab began.
    initial: Rectangle<i32, Logical>,
    initial_layout: Layout,
    press: Point<f64, Logical>,
    /// The free frame before the drag: restored after a drop into a tile.
    free: Rectangle<i32, Logical>,
    /// With Shift, the custom tile under the pointer.
    drop: Option<Layout>,
    /// The window's output when the grab began.
    output: Option<Output>,
    finished: bool,
}

impl State {
    /// The window being moved or resized, if any.
    pub fn wm_grabbed_window(&self) -> Option<Window> {
        self.wm.grab.clone()
    }

    /// Sets a named cursor (redrawing only on a change). Runs inside
    /// pointer grabs, where Smithay holds the pointer's lock: it must not
    /// ask the pointer anything.
    pub fn wm_set_cursor(&mut self, icon: CursorIcon) {
        if matches!(&self.cursor.status, CursorImageStatus::Named(i) if *i == icon) {
            return;
        }
        self.cursor.status = CursorImageStatus::Named(icon);
        self.queue_redraw_pointer_output();
    }

    /// Whether the client lets itself be resized (its minimum and maximum
    /// sizes differ).
    pub(crate) fn wm_resizable(&self, w: &Window) -> bool {
        let (min, max) = self.wm_size_limits(w);
        !(min.w > 0 && min.w == max.w && min.h > 0 && min.h == max.h)
    }

    /// The client's minimum and maximum size (0: unconstrained), after the
    /// window rules.
    pub(super) fn wm_size_limits(&self, w: &Window) -> (Size<i32, Logical>, Size<i32, Logical>) {
        let (min, max) = client_limits(w);
        self.wm_rules_size_limits(w, min, max)
    }

    /// Hook: `w`'s size limits may have changed, its own or the rules':
    /// its title bar shows or hides the Maximize button.
    pub fn wm_limits_changed(&mut self, w: &Window) {
        let d = WmData::get(w);
        d.client_limits.set(client_limits(w));
        let fixed = !self.wm_resizable(w);
        if d.fixed_size.replace(fixed) != fixed {
            self.wm_redraw_window(w);
        }
    }

    /// A window is being moved or resized with the pointer (KWin's
    /// `moveResizeWindow()`; not before the drag starts).
    pub fn wm_move_resizing(&self) -> bool {
        self.wm.grab.is_some() && self.wm.interactive.started
    }

    /// A window is being moved (and not resized) with the pointer.
    pub fn wm_moving(&self) -> bool {
        self.wm_move_resizing() && self.wm.interactive.moving
    }

    /// Starts moving or resizing `w` with the pointer. `started`: at once
    /// (Meta+drag, client requests, the window menu) rather than after the
    /// drag distance (title-bar and border presses).
    pub fn wm_begin_grab(
        &mut self,
        w: &Window,
        kind: Kind,
        start: GrabStartData<State>,
        serial: Serial,
        started: bool,
    ) {
        let Some(grab) = self.wm_new_grab(w, kind, start) else {
            return;
        };
        if started {
            self.wm_grab_start(w, kind);
        } else {
            // KWin's delayed move-resize: held without motion, it starts.
            let (w, kind) = (w.clone(), kind);
            let timer = Timer::from_duration(DRAG_TIME);
            self.wm.interactive.hold = self
                .loop_handle
                .insert_source(timer, move |_, _, state| {
                    state.wm.interactive.hold = None;
                    if state.wm.grab.as_ref() == Some(&w) && !state.wm.interactive.started {
                        state.wm_grab_start(&w, kind);
                    }
                    TimeoutAction::Drop
                })
                .ok();
        }
        if let Kind::Resize(e) = kind {
            self.wm_set_cursor(edge_cursor(e));
        }
        let pointer = self.pointer.clone();
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    /// The move or resize of `w` from the pointer's spot, if one may begin
    /// (recorded as `wm.grab`, not yet started).
    fn wm_new_grab(
        &mut self,
        w: &Window,
        kind: Kind,
        start: GrabStartData<State>,
    ) -> Option<WmGrab> {
        if self.wm.grab.is_some() || !WmData::get(w).managed.get() {
            return None;
        }
        let d = WmData::get(w);
        let resize = matches!(kind, Kind::Resize(_));
        if d.fullscreen.get() && (resize || self.space.outputs().count() < 2) {
            return None;
        }
        if resize && !self.wm_resizable(w) {
            return None;
        }
        let frame = self.wm_frame(w);
        let pos = self.pointer.current_location();
        let offset = (
            (pos.x - frame.loc.x as f64) / frame.size.w.max(1) as f64,
            (pos.y - frame.loc.y as f64) / frame.size.h.max(1) as f64,
        );
        let free = match d.layout.get() {
            Layout::Free => frame,
            // Nothing is saved for a window that opened maximized.
            _ => match (d.restore.get(), self.wm_output_of(w)) {
                (Some(saved), _) => saved,
                (None, Some(output)) => self.wm_default_frame(&output),
                (None, None) => frame,
            },
        };
        let grab = WmGrab {
            start_data: start,
            window: w.clone(),
            kind,
            offset,
            initial: frame,
            initial_layout: d.layout.get(),
            press: pos,
            free,
            drop: None,
            output: self.wm_output_of(w),
            finished: false,
        };
        self.wm.grab = Some(w.clone());
        self.wm.interactive.started = false;
        Some(grab)
    }

    /// Starts moving `w` with the pointer while another pointer grab (a
    /// drag and drop) holds it: [`DrivenMove`].
    pub fn wm_driven_move(
        &mut self,
        w: &Window,
        start: GrabStartData<State>,
    ) -> Option<DrivenMove> {
        let grab = self.wm_new_grab(w, Kind::Move, start)?;
        self.wm_grab_start(w, Kind::Move);
        Some(DrivenMove(grab))
    }

    /// `xdg_toplevel.move`: allowed while the click that asked for it is
    /// still held on one of the client's surfaces.
    pub fn wm_xdg_move(&mut self, w: Window, serial: Serial) {
        let pointer = self.pointer.clone();
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start) = pointer.grab_start_data() else {
            return;
        };
        let same_client = match (&start.focus, w.wl_surface()) {
            (Some((focus, _)), Some(s)) => focus.id().same_client_as(&s.id()),
            _ => false,
        };
        if same_client {
            self.wm_begin_grab(&w, Kind::Move, start, serial, true);
        }
    }

    /// `xdg_toplevel.resize` (validated by `wm_xdg_resize`).
    pub fn wm_start_resize(
        &mut self,
        w: Window,
        edges: Edges,
        start: GrabStartData<State>,
        serial: Serial,
    ) {
        if edges.any() {
            self.wm_begin_grab(&w, Kind::Resize(edges), start, serial, true);
        }
    }

    /// Meta+right-drag and the window menu's Resize: the edges by which
    /// ninth of the frame the pointer is in (KWin's `MouseResize`).
    pub fn wm_resize_edges_at(&self, w: &Window, p: Point<f64, Logical>) -> Edges {
        let f = self.wm_frame(w);
        let (x, y) = ((p.x - f.loc.x as f64) as i32, (p.y - f.loc.y as f64) as i32);
        let (fw, fh) = (f.size.w, f.size.h);
        let left = x < fw / 3;
        let right = x >= 2 * fw / 3;
        let top = y < fh / 3;
        let bottom = y >= 2 * fh / 3;
        if top || bottom {
            Edges {
                left,
                right,
                top,
                bottom,
            }
        } else {
            Edges {
                left: x < fw / 2,
                right: x >= fw / 2,
                ..Edges::default()
            }
        }
    }

    /// The window menu's Move (pointer to the frame's centre) and Resize
    /// (to its bottom-right corner): the window follows the pointer until
    /// a click (KWin's `performWindowOperation`).
    pub fn wm_start_keyboard_move(&mut self, w: &Window, resize: bool) {
        let f = self.wm_frame(w);
        let to = if resize {
            Point::from((f.loc.x + f.size.w, f.loc.y + f.size.h))
        } else {
            Point::from((f.loc.x + f.size.w / 2, f.loc.y + f.size.h / 2))
        };
        self.wm_warp_pointer(to);
        let kind = if resize {
            Kind::Resize(self.wm_resize_edges_at(w, to.to_f64()))
        } else {
            Kind::Move
        };
        let start = GrabStartData {
            focus: None,
            button: BTN_LEFT,
            location: self.pointer.current_location(),
        };
        self.wm_begin_grab(w, kind, start, SERIAL_COUNTER.next_serial(), true);
    }

    /// Escape during a move or resize: back to where it began.
    pub fn wm_cancel_grab(&mut self) {
        if self.wm.grab.is_none() {
            return;
        }
        self.wm.grab_cancel = true;
        let pointer = self.pointer.clone();
        pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), 0);
    }

    /// Meta+Ctrl+Esc: the next click kills a window (a right click or
    /// Escape cancels).
    pub fn wm_start_kill(&mut self) {
        self.wm.kill_mode = true;
        self.wm_set_cursor(CursorIcon::Crosshair);
        self.osd_message(crate::wm::osd::Prompt::Kill);
    }

    /// Ends the kill mode (KWin's `OSD::hide` in its callback).
    pub fn wm_end_kill(&mut self) {
        self.wm.kill_mode = false;
        self.wm_set_cursor(CursorIcon::Default);
        self.osd_message_hide(false);
    }

    /// Kills `w`'s client as KWin does: SIGTERM to its process, then
    /// after 5 s the Wayland connection is cut if it is still there.
    pub fn wm_kill(&mut self, w: &Window) -> Result<(), String> {
        let pid = self.wm_pid(w).ok_or("the window's process is unknown")?;
        if pid <= 0 || pid as u32 == std::process::id() {
            return Err("refusing to kill the compositor".into());
        }
        // SAFETY: kill(2) takes plain integers; no memory is shared.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            return Err(format!("kill {pid}: {}", std::io::Error::last_os_error()));
        }
        if let Some(surface) = w.wl_surface().map(|s| s.into_owned())
            && !super::is_x11(w)
        {
            let timer = smithay::reexports::calloop::timer::Timer::from_duration(
                std::time::Duration::from_secs(5),
            );
            let _ = self.loop_handle.insert_source(timer, move |_, _, state| {
                if surface.is_alive()
                    && let Ok(client) = state.display_handle.get_client(surface.id())
                {
                    client.kill(
                        &state.display_handle,
                        smithay::reexports::wayland_server::backend::protocol::ProtocolError {
                            code: 0,
                            object_id: 0,
                            object_interface: "wl_display".into(),
                            message: "killed by the window manager".into(),
                        },
                    );
                }
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            });
        }
        Ok(())
    }

    /// Frames of the windows a moved or resized window snaps to.
    fn wm_snap_targets(&self, w: &Window) -> Vec<Rectangle<i32, Logical>> {
        self.wm
            .stack
            .iter()
            .filter(|o| *o != w && self.wm_is_shown(o))
            .map(|o| self.wm_frame(o))
            .collect()
    }

    /// The work area and output geometry around `p`.
    fn wm_areas_at(
        &self,
        p: Point<f64, Logical>,
    ) -> Option<(Rectangle<i32, Logical>, Rectangle<i32, Logical>)> {
        let o = self.output_at(p)?;
        Some((self.work_area(&o), self.space.output_geometry(&o)?))
    }

    /// Moves `w`'s frame to `loc`, or retargets a configure still on its
    /// way so its commit does not jump back.
    fn wm_move_frame(&mut self, w: &Window, loc: Point<i32, Logical>) {
        let d = WmData::get(w);
        if let Some(mut p) = d.pending.get() {
            p.loc = (
                loc.x,
                loc.y + decoration::titlebar_height_next(&self.config, w),
            )
                .into();
            p.own_size = false;
            d.pending.set(Some(p));
        } else {
            let th = decoration::titlebar_height(&self.config, w);
            self.wm_place_at(w, (loc.x, loc.y + th).into());
        }
    }

    /// Asks `w` for the frame `rect` during an interactive resize.
    fn wm_resize_to(&mut self, w: &Window, rect: Rectangle<i32, Logical>) {
        if let WindowSurface::X11(x) = w.underlying_surface() {
            let _ = x.set_maximized(false);
        }
        let th = decoration::titlebar_height_next(&self.config, w);
        self.wm_configure(w, client_rect(rect, th), |s| {
            set_state(s, Xs::Resizing, true);
            set_state(s, Xs::Maximized, false);
            for t in [Xs::TiledLeft, Xs::TiledRight, Xs::TiledTop, Xs::TiledBottom] {
                set_state(s, t, false);
            }
        });
    }

    /// Commit hook: sends the newest size asked for while the client was
    /// still busy with the previous one (KWin waits for the resize sync).
    pub(super) fn wm_resize_commit(&mut self, w: &Window) {
        let d = WmData::get(w);
        if d.pending.get().is_some() {
            return;
        }
        if let Some(mut r) = d.resize.get()
            && let Some(rect) = r.want.take()
        {
            d.resize.set(Some(r));
            self.wm_resize_to(w, rect);
        }
    }

    fn wm_set_preview(&mut self, rect: Option<Rectangle<i32, Logical>>) {
        if self.wm.preview != rect {
            self.wm.preview = rect;
            self.queue_redraw_all();
        }
    }

    /// KWin's `checkQuickTilingMaximizationZones`: the zone under the
    /// pointer becomes the mode; at a border shared with another output
    /// it takes effect after 250 ms, elsewhere at once.
    fn wm_electric_zones(&mut self, pos: Point<f64, Logical>, area: Rectangle<i32, Logical>) {
        self.wm.interactive.anchor = pos;
        let zone = tile::zone_at(pos, area);
        let mode = zone.map(|z| match z {
            Zone::Quick(q) => Layout::Quick(q),
            Zone::Maximize => Layout::Maximized,
        });
        let here = self.output_at(pos);
        let inner = zone.is_some_and(|z| {
            let probe = tile::inner_probe(z, pos.to_i32_floor(), area);
            self.space.outputs().any(|o| {
                Some(o) != here.as_ref()
                    && self.space.output_geometry(o).is_some_and(|g| g.contains(probe))
            })
        });
        if mode == self.wm.interactive.mode {
            return;
        }
        self.wm.interactive.mode = mode;
        if inner {
            // Restarted on every change of mode; when it fires it applies
            // whatever the mode is then.
            if let Some(t) = self.wm.interactive.delay.take() {
                self.loop_handle.remove(t);
            }
            let timer = Timer::from_duration(INNER_BORDER_DELAY);
            let token = self.loop_handle.insert_source(timer, |_, _, state| {
                state.wm.interactive.delay = None;
                let on = state.wm.interactive.mode.is_some();
                state.wm_set_electric_maximizing(on);
                TimeoutAction::Drop
            });
            self.wm.interactive.delay = token.ok();
        } else {
            self.wm_set_electric_maximizing(mode.is_some());
        }
    }

    /// KWin's `setElectricBorderMaximizing`: the outline shows the mode
    /// when set (and keeps that geometry until set again), none otherwise.
    fn wm_set_electric_maximizing(&mut self, on: bool) {
        self.wm.interactive.maximizing = on;
        let frame = (|| {
            let l = self.wm.interactive.mode.filter(|_| on)?;
            let w = self.wm.grab.clone()?;
            let o = self.output_at(self.wm.interactive.anchor)?;
            Some(self.wm_layout_frame(&w, l, &o))
        })();
        self.wm_set_preview(frame);
    }

    /// KWin's `resetQuickTilingMaximizationZones`.
    fn wm_reset_electric(&mut self) {
        if self.wm.interactive.mode.is_some() {
            if let Some(t) = self.wm.interactive.delay.take() {
                self.loop_handle.remove(t);
            }
            self.wm_set_electric_maximizing(false);
            self.wm.interactive.mode = None;
        }
    }
}

impl State {
    /// The drag begins (past the drag distance, after the drag time, or at
    /// once): KWin's `startInteractiveMoveResize`, which also ends the
    /// decoration's double-click wait.
    fn wm_grab_start(&mut self, w: &Window, kind: Kind) {
        self.wm_delayed_raise(w);
        self.wm.interactive.started = true;
        self.wm.interactive.moving = matches!(kind, Kind::Move);
        if let Some(t) = self.wm.interactive.hold.take() {
            self.loop_handle.remove(t);
        }
        self.wm.last_click = None;
        let d = WmData::get(w);
        match kind {
            Kind::Move => self.wm_set_cursor(CursorIcon::Grabbing),
            Kind::Resize(edges) => {
                let loc = self.wm_loc(w);
                d.resize.set(Some(Resize {
                    edges,
                    initial_loc: loc,
                    initial_size: w.geometry().size,
                    until: None,
                    want: None,
                }));
            }
        }
    }
}

impl WmGrab {
    fn update(&mut self, data: &mut State, pos: Point<f64, Logical>) {
        if !data.wm.interactive.started {
            let d = pos - self.press;
            if d.x.abs() + d.y.abs() < DRAG_DISTANCE {
                return;
            }
            data.wm_grab_start(&self.window, self.kind);
        }
        match self.kind {
            Kind::Move => self.update_move(data, pos),
            Kind::Resize(edges) => self.update_resize(data, pos, edges),
        }
    }

    fn update_move(&mut self, data: &mut State, pos: Point<f64, Logical>) {
        let w = self.window.clone();
        let d = WmData::get(&w);
        if d.fullscreen.get() {
            // Fullscreen windows only move between outputs.
            if let Some(o) = data.output_at(pos)
                && data.wm_output_of(&w).as_ref() != Some(&o)
            {
                data.wm_set_fullscreen(&w, true, Some(o));
            }
            return;
        }
        let at = |size: Size<i32, Logical>| {
            Point::from((
                (pos.x - self.offset.0 * size.w as f64).round() as i32,
                (pos.y - self.offset.1 * size.h as f64).round() as i32,
            ))
        };
        let layout = d.layout.get();
        if layout.is_tile() {
            // Leaving a tile: the free size, with the pointer at the same
            // relative spot (KWin's interactive move geometry).
            let frame = Rectangle::new(at(self.free.size), self.free.size);
            data.wm_leave_layout(&w, frame);
            return;
        }
        let cur = data.wm_requested_frame(&w);
        let mut frame = Rectangle::new(at(cur.size), cur.size);
        let Some((area, screen)) = data.wm_areas_at(pos) else {
            return;
        };
        let zone = data.config.windows.snap_distance as i32;
        let others = data.wm_snap_targets(&w);
        // KWin's `adjustWindowPosition`: along a maximized axis the border
        // zone widens to a sixteenth of the area and windows do not snap,
        // so a maximized window stays until dragged that far.
        let (gh, gv) = layout.max_axes();
        let border = (
            if gh { snap::maximized_zone(zone, area.size.w) } else { zone },
            if gv { snap::maximized_zone(zone, area.size.h) } else { zone },
        );
        frame.loc = snap::adjust_position_guided(frame, area, &others, border, zone, (gh, gv));
        if (gh && frame.loc.x != cur.loc.x) || (gv && frame.loc.y != cur.loc.y) {
            // A maximized axis would move: maximize ends (KWin's
            // `maximize(MaximizeRestore)`): maximized axes take the free
            // size, the others keep theirs; the pointer keeps its spot.
            let size = Size::from((
                if gh { self.free.size.w } else { cur.size.w },
                if gv { self.free.size.h } else { cur.size.h },
            ));
            data.wm_leave_layout(&w, Rectangle::new(at(size), size));
            return;
        }
        let th = decoration::titlebar_height(&data.config, &w);
        let min = Size::from((MIN_VISIBLE_W, if th > 0 { th } else { 50 }));
        frame.loc = snap::confine_move(frame, screen, area, min);
        data.wm_move_frame(&w, frame.loc);

        // Drop zones (KWin's `handleInteractiveMoveResize`): Shift offers
        // the custom tile under the pointer; otherwise the electric zones.
        data.wm.interactive.anchor = pos;
        let shift = data
            .seat
            .get_keyboard()
            .is_some_and(|k| k.modifier_state().shift);
        if shift {
            data.wm_reset_electric();
            self.drop = data
                .output_at(pos)
                .and_then(|o| data.wm_tile_at(&w, &o, area, pos))
                .map(|i| Layout::Tile(i as u8));
            let preview = self.drop.and_then(|l| {
                let o = data.output_at(pos)?;
                Some(data.wm_layout_frame(&w, l, &o))
            });
            data.wm_set_preview(preview);
        } else {
            self.drop = None;
            if data.config.windows.quick_tile && data.wm_resizable(&w) {
                data.wm_electric_zones(pos, area);
            }
            if !data.wm.interactive.maximizing {
                data.wm_set_preview(None);
            }
        }
    }

    fn update_resize(&mut self, data: &mut State, pos: Point<f64, Logical>, edges: Edges) {
        let w = self.window.clone();
        let d = WmData::get(&w);
        let orig = self.initial;
        let (ow, oh) = (orig.size.w as f64, orig.size.h as f64);
        let tl = (pos.x - self.offset.0 * ow, pos.y - self.offset.1 * oh);
        let br = (
            pos.x + (1.0 - self.offset.0) * ow,
            pos.y + (1.0 - self.offset.1) * oh,
        );
        let (mut l, mut t) = (orig.loc.x, orig.loc.y);
        let (mut r, mut b) = (l + orig.size.w, t + orig.size.h);
        if edges.left {
            l = tl.0.round() as i32;
        }
        if edges.right {
            r = br.0.round() as i32;
        }
        if edges.top {
            t = tl.1.round() as i32;
        }
        if edges.bottom {
            b = br.1.round() as i32;
        }
        // An edge dragged past the opposite one stops there.
        if edges.left {
            l = l.min(r);
        }
        if edges.top {
            t = t.min(b);
        }
        (r, b) = (r.max(l), b.max(t));
        let Some((area, _)) = data.wm_areas_at(pos) else {
            return;
        };
        let zone = data.config.windows.snap_distance as i32;
        let others = data.wm_snap_targets(&w);
        let rect = Rectangle::new((l, t).into(), (r - l, b - t).into());
        let rect = snap::adjust_size(rect, edges, area, &others, zone, zone);
        let (mut l, mut t) = (rect.loc.x, rect.loc.y);
        let (r, b) = (l + rect.size.w, t + rect.size.h);
        // Keep the title bar below the top of the work area.
        if edges.top && t < area.loc.y {
            t = area.loc.y;
        }
        // The client's size limits, then the far edges stay put.
        let th = decoration::titlebar_height_next(&data.config, &w);
        let (min, max) = data.wm_size_limits(&w);
        let clamp = |v: i32, lo: i32, hi: i32| {
            let v = v.max(lo.max(1));
            if hi > 0 { v.min(hi) } else { v }
        };
        let cw = clamp(r - l, min.w, max.w);
        let ch = clamp(b - t - th, min.h, max.h) + th;
        if edges.left {
            l = r - cw;
        }
        if edges.top {
            t = b - ch;
        }
        let rect = Rectangle::new((l, t).into(), (cw, ch).into());
        if rect == data.wm_requested_frame(&w) {
            return;
        }
        let layout = d.layout.get();
        if layout.is_tile() {
            // Resizing leaves a tile.
            d.layout.set(Layout::Free);
            d.restore.set(None);
        } else if layout != Layout::Free {
            // KWin: a side drag ends horizontal maximize, a top or bottom
            // drag vertical maximize, a corner drag both; the restore's
            // dragged axis becomes the dragged frame's.
            let (h, v) = layout.max_axes();
            let side = (edges.left || edges.right) && !(edges.top || edges.bottom);
            let ends = (edges.top || edges.bottom) && !(edges.left || edges.right);
            let (nh, nv) = match (side, ends) {
                (true, _) => (false, v),
                (_, true) => (h, false),
                _ => (false, false),
            };
            if (nh, nv) != (h, v) {
                let mut r = d.restore.get().unwrap_or(rect);
                if !nh {
                    (r.loc.x, r.size.w) = (rect.loc.x, rect.size.w);
                }
                if !nv {
                    (r.loc.y, r.size.h) = (rect.loc.y, rect.size.h);
                }
                d.restore.set(Some(r));
                data.wm_maximize(&w, nh, nv);
                return;
            }
        }
        if d.pending.get().is_some() {
            // Still waiting for the client: keep only the newest size.
            if let Some(mut res) = d.resize.get() {
                res.want = Some(rect);
                d.resize.set(Some(res));
            }
            return;
        }
        data.wm_resize_to(&w, rect);
    }

    fn finish(&mut self, data: &mut State) {
        if self.finished {
            return;
        }
        self.finished = true;
        let cancel = std::mem::take(&mut data.wm.grab_cancel);
        let started = std::mem::take(&mut data.wm.interactive.started);
        data.wm.interactive.moving = false;
        for t in [data.wm.interactive.hold.take(), data.wm.interactive.delay.take()]
            .into_iter()
            .flatten()
        {
            data.loop_handle.remove(t);
        }
        let maximizing = std::mem::take(&mut data.wm.interactive.maximizing);
        let electric = data.wm.interactive.mode.take().filter(|_| maximizing);
        data.wm.grab = None;
        data.wm_set_preview(None);
        data.wm_set_cursor(CursorIcon::Default);
        let w = self.window.clone();
        let d = WmData::get(&w);
        if !started || !d.managed.get() {
            return;
        }
        d.moves.set(d.moves.get() + 1);
        if let Kind::Resize(_) = self.kind {
            // Stop resizing; keep the far edges anchored until the client
            // has committed the last configure.
            let mut res = d.resize.get();
            let want = res.as_mut().and_then(|r| r.want.take());
            d.resize.set(res);
            if let Some(rect) = want {
                data.wm_resize_to(&w, rect);
            }
            let serial = match w.underlying_surface() {
                WindowSurface::Wayland(t) => {
                    t.with_pending_state(|s| set_state(s, Xs::Resizing, false));
                    t.send_pending_configure()
                }
                WindowSurface::X11(_) => None,
            };
            match (serial, d.resize.get()) {
                (Some(s), Some(mut r)) => {
                    r.until = Some(s);
                    d.resize.set(Some(r));
                }
                _ => d.resize.set(None),
            }
        }
        if cancel {
            match self.initial_layout {
                Layout::Free => data.wm_set_frame(&w, self.initial, |_| {}),
                l => {
                    data.wm_set_layout(&w, l);
                    d.restore.set(Some(self.free));
                }
            }
        } else if let (Kind::Move, Some(layout)) = (self.kind, electric.or(self.drop)) {
            // KWin tiles on the output under the pointer, which at a border
            // shared with another output need not hold the window's centre.
            if let Some(o) = data.output_at(data.wm.interactive.anchor)
                && data.wm_output_of(&w).as_ref() != Some(&o)
                && let Some(g) = data.space.output_geometry(&o)
            {
                let f = data.wm_frame(&w);
                let loc = g.loc + Point::from(((g.size.w - f.size.w) / 2, (g.size.h - f.size.h) / 2));
                data.wm_set_frame(&w, Rectangle::new(loc, f.size), |_| {});
            }
            data.wm_set_layout(&w, layout);
            d.restore.set(Some(self.free));
        }
        if !cancel
            && let Some(o) = data.wm_output_of(&w)
            && Some(&o) != self.output.as_ref()
        {
            // KWin's `sendToOutput` at the end of a move to another output.
            data.wm_layers_on_send_to_output(&w, &o);
            data.wm_restack();
        }
        data.ipc_window_changed(&w);
    }
}

impl PointerGrab<State> for WmGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        self.update(data, event.location);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, None, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if event.state == ButtonState::Released && handle.current_pressed().is_empty() {
            // Focus is recomputed by `on_button` once the grab is gone.
            handle.unset_grab(self, data, event.serial, event.time, false);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut State) {
        self.finish(data);
    }
}

/// A move that another pointer grab drives: a window dragged along with a
/// drag and drop (`protocols/toplevel_drag.rs`; KWin's
/// `performMousePressCommand(MouseMove)` from its drag filter). Moves as a
/// title-bar drag does (snapping, quick-tile zones).
pub struct DrivenMove(WmGrab);

impl DrivenMove {
    /// The pointer moved to `pos`.
    pub fn motion(&mut self, data: &mut State, pos: Point<f64, Logical>) {
        self.0.update(data, pos);
    }

    /// The drag ended, dropped or cancelled: the move ends where it is
    /// (KWin's `endInteractiveMoveResize`).
    pub fn end(mut self, data: &mut State) {
        data.wm.grab_cancel = false;
        self.0.finish(data);
    }
}

/// The client's own minimum and maximum size (0: unconstrained).
pub(super) fn client_limits(w: &Window) -> (Size<i32, Logical>, Size<i32, Logical>) {
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => with_states(t.wl_surface(), |s| {
            let mut c = s.cached_state.get::<SurfaceCachedState>();
            let c = c.current();
            (c.min_size, c.max_size)
        }),
        // The size hints count the client's shadows.
        WindowSurface::X11(x) => (
            crate::xwayland::x11_client_size(
                x.gtk_frame_extents(),
                x.min_size().unwrap_or_default(),
            ),
            crate::xwayland::x11_client_size(
                x.gtk_frame_extents(),
                x.max_size().unwrap_or_default(),
            ),
        ),
    }
}
