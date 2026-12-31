//! Window states: maximize, quick and custom tiles, fullscreen, minimize,
//! keep above. Each geometry change goes through `wm_configure` (D3).
//!
//! As in KWin, the free geometry is saved when a window first leaves the
//! free layout and restored when it returns; fullscreen remembers its own
//! restore frame and returns to the layout underneath. Maximize, full or
//! along one axis, follows KWin's `XdgToplevelWindow::maximize` axis by
//! axis.

use smithay::desktop::{Window, WindowSurface};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xs;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Rectangle};
use smithay::wayland::shell::xdg::ToplevelState;

use super::geometry::{fills, set_state};
use super::tile::Quick;
use super::{Edges, Layout, WmData};
use crate::shell::decoration;
use crate::state::State;

/// The edges of the work area a tile touches (KWin's `Tile::anchors`): a
/// quick tile's outer edges; a custom tile's are `tile_edges`
/// (`State::wm_tile_edges`).
pub fn tile_anchors(layout: Layout, tile_edges: Edges) -> Edges {
    match layout {
        Layout::Quick(q) => Edges {
            left: !q.right,
            right: !q.left,
            top: !q.bottom,
            bottom: !q.top,
        },
        Layout::Tile(_) => tile_edges,
        _ => Edges::default(),
    }
}

/// Breeze's `isLeftEdge` ... `isBottomEdge`: a maximized axis or a tile
/// anchor. Any of them makes Breeze draw the window as tiled (square
/// corners, no corner radius).
pub fn screen_edges(layout: Layout, tile_edges: Edges) -> Edges {
    let (h, v) = layout.max_axes();
    let a = tile_anchors(layout, tile_edges);
    Edges {
        left: h || a.left,
        right: h || a.right,
        top: v || a.top,
        bottom: v || a.bottom,
    }
}

/// One axis of KWin's `maximize`: the new
/// `(start, length)` from whether the axis was and is maximized, the
/// area's, the restore's and the current interval, and the minimum length.
fn axis_step(
    was: bool,
    is: bool,
    area: (i32, i32),
    restore: (i32, i32),
    cur: (i32, i32),
    min: i32,
) -> (i32, i32) {
    if is {
        area
    } else if was {
        // The restore, grown to the minimum about its centre.
        let (lo, len) = restore;
        if min <= len {
            restore
        } else {
            (lo - (min - len) / 2, min)
        }
    } else {
        cur
    }
}

impl State {
    /// The frame a layout gives `w` on `output`.
    pub fn wm_layout_frame(
        &self,
        w: &Window,
        layout: Layout,
        output: &Output,
    ) -> Rectangle<i32, Logical> {
        let area = self.work_area(output);
        match layout {
            Layout::Free => WmData::get(w)
                .restore
                .get()
                .unwrap_or_else(|| self.wm_frame(w)),
            Layout::Maximized => area,
            Layout::Quick(q) => q.rect(area),
            Layout::Tile(i) => self
                .wm_tile_rect(w, output, area, i as usize)
                .unwrap_or(area),
            Layout::MaxVertical | Layout::MaxHorizontal => {
                partial_frame(self.wm_requested_frame(w), layout, area)
            }
        }
    }

    /// Puts `w` into `layout` (not fullscreen), saving the free frame first.
    pub fn wm_set_layout(&mut self, w: &Window, layout: Layout) {
        let d = WmData::get(w);
        let old = d.layout.get();
        let maximize = |l: Layout| l == Layout::Free || l.max_axes() != (false, false);
        if maximize(layout) && (maximize(old) || layout != Layout::Free) && !d.fullscreen.get() {
            // Between free and the maximize modes, and from a tile into
            // one: KWin's `maximize`.
            let (h, v) = layout.max_axes();
            self.wm_maximize(w, h, v);
            return;
        }
        // Out of full maximize into a tile: the maximize effect's morph
        // too (the maximize modes go through `wm_maximize`).
        let morph = (old == Layout::Maximized) != (layout == Layout::Maximized)
            && !d.fullscreen.get()
            && d.managed.get()
            && self.config.effects.maximize;
        if morph {
            self.fx_maximize_about_to_change(w);
        }
        if old == Layout::Free && layout != Layout::Free && d.managed.get() {
            d.restore.set(Some(self.wm_frame(w)));
        }
        d.layout.set(layout);
        if d.fullscreen.get() {
            // Applied when fullscreen ends.
            self.ipc_window_changed(w);
            return;
        }
        let Some(output) = self.wm_output_of(w) else {
            return;
        };
        let frame = if layout == Layout::Free && old != Layout::Free {
            // Leaving a layout: the saved free frame, if it ever was free.
            d.restore.take()
        } else {
            Some(self.wm_layout_frame(w, layout, &output))
        };
        self.wm_apply_frame_for_layout(w, frame, layout);
        if morph && w.x11_surface().is_some() {
            // X11 frames change at once; xdg ones when the client commits.
            self.fx_maximize_changed(w);
        }
        if (old == Layout::Maximized) != (layout == Layout::Maximized) {
            d.maximize_seen.set(Some(layout == Layout::Maximized));
        }
    }

    /// Leaves the current layout for the free frame `frame`: an
    /// interactive move took the window out of it.
    pub fn wm_leave_layout(&mut self, w: &Window, frame: Rectangle<i32, Logical>) {
        let d = WmData::get(w);
        if d.layout.replace(Layout::Free) == Layout::Maximized {
            d.maximize_seen.set(Some(false));
        }
        d.restore.set(None);
        self.wm_apply_frame_for_layout(w, Some(frame), Layout::Free);
    }

    /// Tells `w` its `layout` and the frame that goes with it; `None` is
    /// its own size (`wm_free_own_size`).
    pub(super) fn wm_apply_frame_for_layout(
        &mut self,
        w: &Window,
        frame: Option<Rectangle<i32, Logical>>,
        layout: Layout,
    ) {
        if let WindowSurface::X11(x) = w.underlying_surface() {
            // Both atoms for a full maximize, one for a partial one (KWin's
            // `MaxHoriz` / `MaxVert`).
            let (h, v) = layout.max_axes();
            let _ = x.set_maximized_axes(h, v);
        }
        // KWin (xdgshellwindow.cpp `doSetQuickTileMode`): the tiled states
        // are the tile's anchors; `maximized` only when both axes are.
        let d = WmData::get(w);
        if let (Layout::Tile(i), Some(frame)) = (layout, frame) {
            d.tile_edges.set(self.wm_tile_edges(w, frame, i as usize));
        }
        let a = tile_anchors(layout, d.tile_edges.get());
        let states = |s: &mut ToplevelState| {
            set_state(s, Xs::Maximized, layout == Layout::Maximized);
            set_state(s, Xs::TiledLeft, a.left);
            set_state(s, Xs::TiledRight, a.right);
            set_state(s, Xs::TiledTop, a.top);
            set_state(s, Xs::TiledBottom, a.bottom);
        };
        match frame {
            Some(frame) => self.wm_set_frame(w, frame, states),
            None => self.wm_free_own_size(w, states),
        }
    }

    /// KWin's `XdgToplevelWindow::maximize(mode)` for the mode `(h, v)`:
    /// the restore keeps the axes that were maximized and takes the current
    /// frame on the others (not from a tile, whose restore stands); each
    /// axis becomes the work area's, the restore's (grown to the minimum
    /// size) when it stops being maximized, or stays.
    pub fn wm_maximize(&mut self, w: &Window, h: bool, v: bool) {
        let d = WmData::get(w);
        let old = d.layout.get();
        let new = Layout::from_axes(h, v);
        if old == new {
            // The client asked anyway: it needs a configure in reply.
            if let Some(t) = w.toplevel()
                && t.is_initial_configure_sent()
            {
                t.send_configure();
            }
            return;
        }
        if !self.wm_resizable(w) {
            // KWin's `maximize` leaves windows of a fixed size alone.
            if let Some(t) = w.toplevel()
                && t.is_initial_configure_sent()
            {
                t.send_configure();
            }
            return;
        }
        if new != Layout::Free {
            // KWin's `exitQuickTileMode`: no tile on any desktop.
            self.wm_tiles_forget(w);
        }
        let output = self.wm_output_of(w);
        let (Some(output), false) = (output, d.fullscreen.get()) else {
            // Not placed yet, or fullscreen: applied when it is placed or
            // fullscreen ends.
            if old == Layout::Free && new != Layout::Free {
                d.restore.set(d.fs_restore.get());
            }
            d.layout.set(new);
            self.ipc_window_changed(w);
            return;
        };
        let area = self.work_area(&output);
        let cur = self.wm_requested_frame(w);
        let (oh, ov) = old.max_axes();
        // The restore: a tile's stands; otherwise the axes that were not
        // maximized come from where the window is now.
        let saved = d.restore.get();
        let restore = if old.is_tile() || !d.managed.get() || (saved.is_none() && (oh || ov)) {
            // Or it opened maximized, and has no other place yet.
            saved
        } else if old == Layout::Free && fills(cur.size, area.size) {
            // It fills the screen as it is: nothing smaller to return to.
            None
        } else {
            let base = saved.unwrap_or(cur);
            let (x, wd) = if oh { (base.loc.x, base.size.w) } else { (cur.loc.x, cur.size.w) };
            let (y, ht) = if ov { (base.loc.y, base.size.h) } else { (cur.loc.y, cur.size.h) };
            Some(Rectangle::new((x, y).into(), (wd, ht).into()))
        };
        // For one axis of a window that opened maximized.
        let leave = restore.unwrap_or_else(|| self.wm_default_frame(&output));
        let (min, _) = self.wm_size_limits(w);
        let th = decoration::titlebar_height_next(&self.config, w);
        let min_h = if min.h > 0 { min.h + th } else { 0 };
        let (x, wd) = axis_step(
            oh,
            h,
            (area.loc.x, area.size.w),
            (leave.loc.x, leave.size.w),
            (cur.loc.x, cur.size.w),
            min.w,
        );
        let (y, ht) = axis_step(
            ov,
            v,
            (area.loc.y, area.size.h),
            (leave.loc.y, leave.size.h),
            (cur.loc.y, cur.size.h),
            min_h,
        );
        // The maximize effect: the old frame is held for the cross-fade.
        let morph = d.managed.get() && self.config.effects.maximize;
        if morph {
            self.fx_maximize_about_to_change(w);
        }
        d.restore.set(restore.filter(|_| new != Layout::Free));
        d.layout.set(new);
        let frame = Rectangle::new((x, y).into(), (wd, ht).into());
        let own_size = new == Layout::Free && restore.is_none();
        self.wm_apply_frame_for_layout(w, Some(frame).filter(|_| !own_size), new);
        if morph && w.x11_surface().is_some() {
            // X11 frames change at once; xdg ones when the client commits.
            self.fx_maximize_changed(w);
        }
        if (old == Layout::Maximized) != (new == Layout::Maximized) {
            d.maximize_seen.set(Some(new == Layout::Maximized));
        }
    }

    /// KWin's maximize window operations (`performWindowOperation`):
    /// `MaximizeOp` toggles full and restore (from a partial mode it goes
    /// to full), `HMaximizeOp` and `VMaximizeOp` toggle one axis; each
    /// raises and focuses the window.
    pub fn wm_maximize_op(&mut self, w: &Window, op: MaximizeOp) {
        let (h, v) = WmData::get(w).layout.get().max_axes();
        let (h, v) = match op {
            MaximizeOp::Full if h && v => (false, false),
            MaximizeOp::Full => (true, true),
            MaximizeOp::Horizontal => (!h, v),
            MaximizeOp::Vertical => (h, !v),
        };
        self.wm_maximize(w, h, v);
        self.wm_raise(w);
        self.wm_activate(w);
    }

    pub fn wm_set_maximized(&mut self, w: &Window, on: bool) {
        let d = WmData::get(w);
        let is = d.layout.get() == Layout::Maximized;
        if on == is {
            // The client asked anyway: it needs a configure in reply.
            if let Some(t) = w.toplevel()
                && t.is_initial_configure_sent()
            {
                t.send_configure();
            }
            return;
        }
        self.wm_set_layout(w, if on { Layout::Maximized } else { Layout::Free });
    }

    pub fn wm_toggle_maximize(&mut self, w: &Window) {
        self.wm_maximize_op(w, MaximizeOp::Full);
    }

    /// Meta+arrow quick tiling (KWin's `handleQuickTileShortcut` on one output).
    pub fn wm_quick_tile_shortcut(&mut self, w: &Window, mode: Quick) {
        let d = WmData::get(w);
        let old = match d.layout.get() {
            Layout::Quick(q) => q,
            _ => Quick::default(),
        };
        let combined = super::tile::combine(mode, old);
        let layout = if combined.is_none() {
            Layout::Free
        } else {
            Layout::Quick(combined)
        };
        self.wm_set_layout(w, layout);
    }

    pub fn wm_set_fullscreen(&mut self, w: &Window, on: bool, output: Option<Output>) {
        let d = WmData::get(w);
        if on == d.fullscreen.get() {
            if let Some(t) = w.toplevel()
                && t.is_initial_configure_sent()
            {
                t.send_configure();
            }
            return;
        }
        let output = output.or_else(|| self.wm_output_of(w));
        let Some(output) = output else {
            return;
        };
        // KWin's `fullscreen` effect: the maximize motion and cross-fade.
        let animate = d.managed.get() && self.config.effects.fullscreen;
        if animate {
            self.fx_maximize_about_to_change(w);
        }
        if on {
            d.fs_restore.set(d.managed.get().then(|| self.wm_frame(w)));
            d.fullscreen.set(true);
            let og = self.space.output_geometry(&output).unwrap_or_default();
            if let WindowSurface::X11(x) = w.underlying_surface() {
                let _ = x.set_fullscreen(true);
            }
            let wl_output = w.toplevel().and_then(|t| {
                let client = self.display_handle.get_client(t.wl_surface().id()).ok()?;
                output.client_outputs(&client).next()
            });
            self.wm_configure(w, og, |s| {
                s.states.set(Xs::Fullscreen);
                s.fullscreen_output = wl_output;
            });
        } else {
            d.fullscreen.set(false);
            if let WindowSurface::X11(x) = w.underlying_surface() {
                let _ = x.set_fullscreen(false);
            }
            let layout = d.layout.get();
            let states = |s: &mut ToplevelState| {
                s.states.unset(Xs::Fullscreen);
                s.fullscreen_output = None;
                set_state(s, Xs::Maximized, layout == Layout::Maximized);
            };
            let saved = d.fs_restore.take();
            let frame = match layout {
                Layout::Free => saved,
                Layout::MaxVertical | Layout::MaxHorizontal => {
                    let base = saved.unwrap_or_else(|| self.wm_default_frame(&output));
                    Some(partial_frame(base, layout, self.work_area(&output)))
                }
                l => Some(self.wm_layout_frame(w, l, &output)),
            };
            match frame {
                Some(frame) => self.wm_set_frame(w, frame, states),
                None => self.wm_free_own_size(w, states),
            }
        }
        if animate && w.x11_surface().is_some() {
            self.fx_maximize_changed(w);
        }
        // The layer changes; X11 windows going fullscreen are also raised
        // (KWin's `X11Window::setFullScreen`).
        self.wm_update_layer(w);
        if on && super::is_x11(w) {
            self.wm_raise(w);
        } else {
            self.wm_restack();
        }
        self.queue_redraw_all();
        self.wm_dock_watch_fullscreen(w);
        self.wm_action_prompt_check(w);
    }

    pub fn wm_toggle_fullscreen(&mut self, w: &Window) {
        let on = !WmData::get(w).fullscreen.get();
        self.wm_set_fullscreen(w, on, None);
    }

    pub fn wm_set_minimized(&mut self, w: &Window, on: bool) {
        if WmData::get(w).minimized.get() == on {
            return;
        }
        let mut changed = Vec::new();
        self.wm_minimized_with_transients(w, on, &mut changed);
        self.wm_restack();
        for x in &changed {
            self.fx_minimized(x, on);
        }
        if on {
            if self
                .active_window
                .as_ref()
                .is_some_and(|a| changed.contains(a))
            {
                self.wm_focus_fallback();
            }
        } else {
            self.wm_activate(w);
        }
        for x in &changed {
            self.ipc_window_changed(x);
        }
        self.wm_switcher_refresh();
    }

    /// `w` minimized or restored with its transients, and a modal dialog
    /// with its main window (KWin's `updateMinimizedOfTransients`; a modal
    /// dialog stays shown when its main window is minimized). Each window
    /// that changed goes into `changed`.
    fn wm_minimized_with_transients(&mut self, w: &Window, on: bool, changed: &mut Vec<Window>) {
        let d = WmData::get(w);
        if d.minimized.get() == on || changed.contains(w) {
            return;
        }
        d.minimized.set(on);
        if let WindowSurface::X11(x) = w.underlying_surface() {
            // An X11 client that asked to iconify keeps its window mapped
            // to X; it is only taken out of the space.
            let _ = x.set_activated(!on && self.active_window.as_ref() == Some(w));
        }
        changed.push(w.clone());
        let transients: Vec<Window> = self
            .wm
            .stack
            .iter()
            .filter(|t| *t != w && self.wm_parent(t).as_ref() == Some(w))
            .cloned()
            .collect();
        for t in transients {
            if !(on && super::effects::is_modal(&t)) {
                self.wm_minimized_with_transients(&t, on, changed);
            }
        }
        if super::effects::is_modal(w)
            && let Some(main) = self.wm_parent(w)
        {
            self.wm_minimized_with_transients(&main, on, changed);
        }
    }

    /// KWin's `setKeepAbove`: a forced rule wins, and keeping above ends
    /// keeping below unless a rule forces that; the window changes layer
    /// without being raised.
    pub fn wm_set_keep_above(&mut self, w: &Window, on: bool) {
        let on = self.wm_rules_keep_above(w, on);
        let d = WmData::get(w);
        if on && !self.wm_rules_keep_below(w, false) {
            d.keep_below.set(false);
        }
        d.keep_above.set(on);
        self.wm_keep_changed(w);
    }

    /// KWin's `setKeepBelow`, the same way round.
    pub fn wm_set_keep_below(&mut self, w: &Window, on: bool) {
        let on = self.wm_rules_keep_below(w, on);
        let d = WmData::get(w);
        if on && !self.wm_rules_keep_above(w, false) {
            d.keep_above.set(false);
        }
        d.keep_below.set(on);
        self.wm_keep_changed(w);
    }

    fn wm_keep_changed(&mut self, w: &Window) {
        self.wm_update_layer(w);
        self.wm_restack();
        self.ipc_window_changed(w);
        self.queue_redraw_all();
    }

    /// KWin's `KeepAboveOp` / `KeepBelowOp` (the shortcut, the window menu,
    /// the title button): toggle; a window let go is raised (above) or
    /// lowered (below) within its new layer.
    pub fn wm_keep_op(&mut self, w: &Window, above: bool) {
        let kept = |w: &Window| {
            let d = WmData::get(w);
            if above {
                d.keep_above.get()
            } else {
                d.keep_below.get()
            }
        };
        let was = kept(w);
        if above {
            self.wm_set_keep_above(w, !was);
        } else {
            self.wm_set_keep_below(w, !was);
        }
        match (was && !kept(w), above) {
            (true, true) => self.wm_raise(w),
            (true, false) => self.wm_lower(w),
            _ => {}
        }
    }

    /// "Window Restore" (Meta+Backspace, KWin's `UntileOrRestoreOp`):
    /// leaves fullscreen, else the tile or maximize; then raises and focuses.
    pub fn wm_restore(&mut self, w: &Window) {
        let d = WmData::get(w);
        if d.fullscreen.get() {
            self.wm_set_fullscreen(w, false, None);
        } else if d.layout.get() != Layout::Free {
            self.wm_set_layout(w, Layout::Free);
        }
        self.wm_activate(w);
    }

    /// Outputs or work areas changed: windows move off outputs that left
    /// (`rearrange`); maximized, tiled and fullscreen windows follow their
    /// areas (KWin re-lays them out), then the rules.
    pub fn wm_outputs_changed(&mut self) {
        self.wm_rearrange();
        for w in self.wm.stack.clone() {
            let d = WmData::get(&w);
            let Some(o) = self.wm_requested_output(&w) else {
                continue;
            };
            let unplaced = d.unplaced.take();
            if d.fullscreen.get() {
                let og = self.space.output_geometry(&o).unwrap_or_default();
                if self.wm_requested_frame(&w) != og {
                    self.wm_configure(&w, og, |_| {});
                }
            } else if d.layout.get() != Layout::Free {
                let f = self.wm_layout_frame(&w, d.layout.get(), &o);
                if self.wm_requested_frame(&w) != f {
                    self.wm_apply_frame_for_layout(&w, Some(f), d.layout.get());
                }
            } else if unplaced {
                self.wm_place_at(&w, self.wm_map_location(&w, &o));
            }
        }
        self.wm_dock_update();
    }
}

/// A maximize window operation (KWin's `MaximizeOp`, `HMaximizeOp`,
/// `VMaximizeOp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaximizeOp {
    Full,
    Horizontal,
    Vertical,
}

/// `base` with the maximized axis of a partial layout set to the area's.
pub(super) fn partial_frame(
    base: Rectangle<i32, Logical>,
    layout: Layout,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let (h, v) = layout.max_axes();
    let (x, wd) = if h { (area.loc.x, area.size.w) } else { (base.loc.x, base.size.w) };
    let (y, ht) = if v { (area.loc.y, area.size.h) } else { (base.loc.y, base.size.h) };
    Rectangle::new((x, y).into(), (wd, ht).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_step_matches_kwin() {
        let area = (0, 1000);
        // Maximize, then leave: back where it was.
        assert_eq!(axis_step(false, true, area, (5, 5), (100, 300), 50), area);
        assert_eq!(axis_step(true, false, area, (100, 300), area, 50), (100, 300));
        // Below the minimum: grown about the restore's centre.
        assert_eq!(axis_step(true, false, area, (100, 20), area, 40), (90, 40));
        // Neither before nor after: untouched.
        assert_eq!(axis_step(false, false, area, (1, 2), (100, 300), 50), (100, 300));
    }

    #[test]
    fn anchors_and_edges() {
        let none = Edges::default();
        let left = Layout::Quick(Quick::LEFT);
        let a = tile_anchors(left, none);
        assert!(a.left && a.top && a.bottom && !a.right);
        let e = screen_edges(Layout::MaxVertical, none);
        assert!(e.top && e.bottom && !e.left && !e.right);
        let e = screen_edges(Layout::Maximized, none);
        assert!(e.top && e.bottom && e.left && e.right);
        assert_eq!(tile_anchors(Layout::MaxHorizontal, none), none);
        // A custom tile: the edges of its own layout, not the quick ones.
        let first = Edges {
            left: true,
            top: true,
            bottom: true,
            right: false,
        };
        assert_eq!(screen_edges(Layout::Tile(0), first), first);
        assert_eq!(tile_anchors(Layout::Free, first), none);
    }
}
