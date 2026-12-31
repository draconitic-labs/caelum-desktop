//! Windows follow the outputs (KWin's `Workspace::updateOutputs`, then
//! `rearrange` with `Window::checkWorkspacePosition`, and the
//! `PlacementTracker`).
//!
//! When an output leaves the layout (unplugged, turned off, made a
//! replica), its windows move to the outputs that remain: each to the
//! output nearest its centre, at the same place relative to the output's
//! centre (`move_to_area`). Maximized and fullscreen windows stay so
//! there; a quick tile moves to the same tile on the output nearest the
//! old output's centre; a window in a custom tile goes back to its free
//! frame (the tile went with the output). Windows on an output that moved
//! or changed size follow it the same way.
//!
//! Each window's placement is remembered for each output layout (the
//! outputs' names and geometries; KWin takes the EDID where there is one,
//! but an output is in the layout here before its EDID is read, so its
//! connector name stands for the monitor). When a layout comes
//! back, its windows return to where they were in it, unless the user
//! changed them since: moved or resized them by hand, or changed their
//! maximize, tile or fullscreen state. A window whose output in the
//! layout being left is gone returns anyway (`should_restore`).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as Xs;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Point, Rectangle};

use super::states::partial_frame;
use super::grabs::MIN_VISIBLE_W;
use super::snap::confine_move;
use super::{Layout, WmData};
use crate::shell::decoration;
use crate::state::State;

type Rect = Rectangle<i32, Logical>;

/// An output of the layout as the WM last saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub name: String,
    pub geo: Rect,
}

/// One window's placement in one output layout (KWin's
/// `PlacementTracker::WindowData`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub output: String,
    /// The frame last asked for (KWin's move-resize geometry).
    pub frame: Rect,
    pub layout: Layout,
    pub fullscreen: bool,
    pub restore: Option<Rect>,
    pub fs_restore: Option<Rect>,
    /// Interactive moves and resizes so far.
    pub moves: u32,
}

/// A window's placements, in its `WmData`.
#[derive(Default)]
pub struct Placements {
    by_layout: HashMap<u64, Placement>,
    /// Its placement right after the last return (KWin's
    /// `m_lastRestoreData`).
    last_restore: Option<Placement>,
}

fn center(r: Rect) -> (f64, f64) {
    (
        r.loc.x as f64 + r.size.w as f64 / 2.0,
        r.loc.y as f64 + r.size.h as f64 / 2.0,
    )
}

/// KWin's `Workspace::outputAt`: the output containing `p`, else the
/// nearest one (the first of equals).
pub fn nearest(outputs: &[Seen], p: (f64, f64)) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (i, o) in outputs.iter().enumerate() {
        let g = o.geo;
        let x = p.0.clamp(g.loc.x as f64, (g.loc.x + g.size.w - 1) as f64);
        let y = p.1.clamp(g.loc.y as f64, (g.loc.y + g.size.h - 1) as f64);
        let d = (x - p.0).powi(2) + (y - p.1).powi(2);
        if best.is_none_or(|(_, b)| d < b) {
            best = Some((i, d));
        }
    }
    best.map(|(i, _)| i)
}

/// KWin's `Window::keepInArea` (not partial): shrunk to fit, then moved
/// inside.
pub fn keep_in_area(mut g: Rect, area: Rect) -> Rect {
    g.size.w = g.size.w.min(area.size.w);
    g.size.h = g.size.h.min(area.size.h);
    let right = area.loc.x + area.size.w;
    let bottom = area.loc.y + area.size.h;
    if g.loc.x + g.size.w > right {
        g.loc.x = right - g.size.w;
    }
    if g.loc.y + g.size.h > bottom {
        g.loc.y = bottom - g.size.h;
    }
    g.loc.x = g.loc.x.max(area.loc.x);
    g.loc.y = g.loc.y.max(area.loc.y);
    g
}

/// KWin's `Window::moveToArea`: the same place relative to the area's
/// centre, scaled to the new area; kept inside it if it was inside the
/// old one.
pub fn move_to_area(g: Rect, old: Rect, new: Rect) -> Rect {
    if old.size.w <= 0 || old.size.h <= 0 {
        return g;
    }
    let (gx, gy) = center(g);
    let (ox, oy) = center(old);
    let (nx, ny) = center(new);
    let cx = (gx - ox) * new.size.w as f64 / old.size.w as f64 + nx;
    let cy = (gy - oy) * new.size.h as f64 / old.size.h as f64 + ny;
    let loc = (
        (cx - g.size.w as f64 / 2.0).round() as i32,
        (cy - g.size.h as f64 / 2.0).round() as i32,
    );
    let r = Rectangle::new(loc.into(), g.size);
    if old.contains_rect(g) {
        keep_in_area(r, new)
    } else {
        r
    }
}

/// KWin's `Window::checkOffscreenPosition`: a frame wholly off the area
/// is brought back to show a quarter of the area's size of it.
pub fn check_offscreen(mut g: Rect, area: Rect) -> Rect {
    let (right, bottom) = (area.loc.x + area.size.w, area.loc.y + area.size.h);
    if g.loc.x > right {
        g.loc.x = right - g.size.w.min(area.size.w / 4);
    } else if g.loc.x + g.size.w < area.loc.x {
        g.loc.x = area.loc.x + g.size.w.min(area.size.w / 4) - g.size.w;
    }
    if g.loc.y > bottom {
        g.loc.y = bottom - g.size.h.min(area.size.h / 4);
    } else if g.loc.y + g.size.h < area.loc.y {
        g.loc.y = area.loc.y + g.size.h.min(area.size.h / 4) - g.size.h;
    }
    g
}

/// KWin's `Workspace::outputLayoutId`: the outputs (names and
/// geometries), in any order.
pub fn layout_key(outputs: &[Seen]) -> u64 {
    let mut each: Vec<u64> = outputs
        .iter()
        .map(|o| {
            let mut h = DefaultHasher::new();
            (
                &o.name,
                o.geo.loc.x,
                o.geo.loc.y,
                o.geo.size.w,
                o.geo.size.h,
            )
                .hash(&mut h);
            h.finish()
        })
        .collect();
    each.sort_unstable();
    let mut h = DefaultHasher::new();
    each.hash(&mut h);
    h.finish()
}

/// KWin's `checkQuickTileMode` with the maximize mode (both are the
/// layout here): a custom tile matches any custom tile, and a free
/// window too (custom tiles leave their windows when their output goes).
fn layout_matches(now: Layout, then: Layout) -> bool {
    now == then
        || (matches!(then, Layout::Tile(_)) && matches!(now, Layout::Free | Layout::Tile(_)))
}

/// KWin's `PlacementTracker::restore` test: whether a window placed `now`
/// returns to `saved`, its placement in the layout coming back. Not if
/// the user moved or resized it by hand or changed its state since,
/// unless that state is still the one the last return gave it, or the
/// output it was on in the layout being left (`left`) is gone.
pub fn should_restore(
    now: &Placement,
    saved: &Placement,
    last: Option<&Placement>,
    left: Option<&Placement>,
    outputs: &[Seen],
) -> bool {
    let same = |p: &Placement| {
        now.moves == p.moves
            && layout_matches(now.layout, p.layout)
            && now.fullscreen == p.fullscreen
    };
    same(saved)
        || last.is_some_and(|l| same(l) && now.output == l.output)
        || left.is_some_and(|l| !outputs.iter().any(|o| o.name == l.output))
}

impl State {
    /// The outputs of the layout now.
    fn wm_outputs_seen(&self) -> Vec<Seen> {
        self.space
            .outputs()
            .filter_map(|o| {
                Some(Seen {
                    name: o.name(),
                    geo: self.space.output_geometry(o)?,
                })
            })
            .collect()
    }

    /// A window that hangs off a screen's edge can end up out of the
    /// pointer's reach when its client makes it smaller: as much of it as a
    /// move leaves on the screen comes back.
    pub(super) fn wm_keep_on_screen(&mut self, w: &Window) {
        if self.space.element_location(w).is_none() {
            return;
        }
        let frame = self.wm_frame(w);
        let outputs = self.wm_outputs_seen();
        let least = MIN_VISIBLE_W.min(frame.size.w);
        let shows = |o: &Seen| {
            o.geo
                .intersection(frame)
                .is_some_and(|i| i.size.w >= least && i.size.h > 0)
        };
        if outputs.iter().any(shows) {
            return;
        }
        if let Some(i) = nearest(&outputs, center(frame)) {
            let th = decoration::titlebar_height(&self.config, w);
            let screen = outputs[i].geo;
            let min = (MIN_VISIBLE_W, th.max(1)).into();
            let to = confine_move(frame, screen, screen, min);
            self.wm_place_at(w, (to.x, to.y + th).into());
        }
    }

    fn wm_placement(&self, w: &Window, outputs: &[Seen]) -> Placement {
        let d = WmData::get(w);
        let frame = self.wm_requested_frame(w);
        Placement {
            output: nearest(outputs, center(frame))
                .map(|i| outputs[i].name.clone())
                .unwrap_or_default(),
            frame,
            layout: d.layout.get(),
            fullscreen: d.fullscreen.get(),
            restore: d.restore.get(),
            fs_restore: d.fs_restore.get(),
            moves: d.moves.get(),
        }
    }

    /// Hook (first in `wm_outputs_changed`): the outputs of the layout
    /// changed. Windows move off outputs that left and follow outputs
    /// that moved or changed size, then return to their places in a
    /// layout seen before.
    pub fn wm_rearrange(&mut self) {
        let now = self.wm_outputs_seen();
        // With no output left, the next layout is compared with the last.
        if now.is_empty() || now == self.wm.outputs_seen {
            return;
        }
        let old = std::mem::replace(&mut self.wm.outputs_seen, now.clone());
        if old.is_empty() {
            return;
        }
        let (old_key, new_key) = (layout_key(&old), layout_key(&now));
        let windows: Vec<Window> = self
            .wm
            .stack
            .iter()
            .filter(|w| WmData::get(w).managed.get())
            .cloned()
            .collect();
        // KWin saves each change as it happens; saving the placements
        // now, before anything moves, keeps the same.
        for w in &windows {
            let p = self.wm_placement(w, &old);
            WmData::get(w)
                .placements
                .borrow_mut()
                .by_layout
                .insert(old_key, p);
        }
        // The tiles held on other desktops (`tile_tree`) go as KWin's
        // `updateOutputs` takes them off every desktop of an output gone.
        for gone in old.iter().filter(|o| !now.iter().any(|n| n.name == o.name)) {
            let to = nearest(&now, center(gone.geo)).map(|i| now[i].name.as_str());
            for w in &windows {
                self.wm_tiles_output_gone(w, &gone.name, to);
            }
        }
        let mut moved = false;
        for w in &windows {
            moved |= self.wm_follow_outputs(w, &old, &now);
        }
        if old_key != new_key {
            for w in &windows {
                moved |= self.wm_return_to_layout(w, old_key, new_key, &now);
            }
        }
        if moved {
            for w in &windows {
                if WmData::get(w).fullscreen.get() {
                    self.wm_update_layer(w);
                }
            }
            self.wm_restack();
            self.queue_redraw_all();
        }
    }

    /// KWin's `checkWorkspacePosition` in a rearrange: `w` moves from its
    /// output in `old` to that output now, or to the nearest one if it is
    /// gone. Returns whether it moved.
    fn wm_follow_outputs(&mut self, w: &Window, old: &[Seen], now: &[Seen]) -> bool {
        let d = WmData::get(w);
        let frame = self.wm_requested_frame(w);
        let Some(from) = nearest(old, center(frame)).map(|i| &old[i]) else {
            return false;
        };
        let kept = now.iter().find(|s| s.name == from.name);
        if kept.is_some_and(|s| s.geo == from.geo) {
            return false;
        }
        let layout = d.layout.get();
        let fullscreen = d.fullscreen.get();
        let to = match kept {
            Some(s) => s,
            None => {
                // KWin's `outputAt`: of the window's centre; of the old
                // output's centre for a quick tile (`updateOutputs` moves
                // it to the same tile there); of the free frame for a
                // custom tile's window, which goes back to it.
                let p = match layout {
                    Layout::Quick(_) if !fullscreen => center(from.geo),
                    Layout::Tile(_) => center(d.restore.get().unwrap_or(frame)),
                    _ => center(frame),
                };
                let Some(i) = nearest(now, p) else {
                    return false;
                };
                &now[i]
            }
        };
        let Some(output) = self.space.outputs().find(|o| o.name() == to.name).cloned() else {
            return false;
        };
        let (old_area, new_area) = (from.geo, to.geo);
        let mv = |r: Rect| move_to_area(r, old_area, new_area);
        d.restore.set(d.restore.get().map(mv));
        d.fs_restore.set(d.fs_restore.get().map(mv));
        if kept.is_none() && matches!(layout, Layout::Tile(_)) {
            // KWin's `Tile::unmanage` on the defunct tile tree: the window
            // returns to its free frame (moved over above).
            d.layout.set(Layout::Free);
            let free = d.restore.take().unwrap_or_else(|| mv(frame));
            if fullscreen {
                if d.fs_restore.get().is_none() {
                    d.fs_restore.set(Some(free));
                }
            } else {
                self.wm_apply_frame_for_layout(
                    w,
                    Some(check_offscreen(free, new_area)),
                    Layout::Free,
                );
                return true;
            }
        }
        if fullscreen {
            self.wm_fullscreen_on(w, &output);
            return true;
        }
        let area = self.work_area(&output);
        let f = match layout {
            Layout::Free => check_offscreen(mv(frame), new_area),
            Layout::MaxVertical | Layout::MaxHorizontal => {
                keep_in_area(partial_frame(mv(frame), layout, area), area)
            }
            l => self.wm_layout_frame(w, l, &output),
        };
        self.wm_apply_frame_for_layout(w, Some(f), layout);
        true
    }

    /// KWin's `PlacementTracker::restore` for one window, from the layout
    /// `old_key` to `new_key`. Returns whether it moved.
    fn wm_return_to_layout(
        &mut self,
        w: &Window,
        old_key: u64,
        new_key: u64,
        now: &[Seen],
    ) -> bool {
        let d = WmData::get(w);
        let (saved, last, left) = {
            let p = d.placements.borrow();
            (
                p.by_layout.get(&new_key).cloned(),
                p.last_restore.clone(),
                p.by_layout.get(&old_key).cloned(),
            )
        };
        let mut moved = false;
        let cur = self.wm_placement(w, now);
        if let Some(saved) = saved
            && should_restore(&cur, &saved, last.as_ref(), left.as_ref(), now)
        {
            if cur != saved {
                self.wm_apply_placement(w, &saved);
                moved = true;
            }
            let after = self.wm_placement(w, now);
            d.placements.borrow_mut().last_restore = Some(after);
        }
        let p = self.wm_placement(w, now);
        d.placements.borrow_mut().by_layout.insert(new_key, p);
        moved
    }

    /// The output under the centre of the frame last asked for (where a
    /// window that moved is going while its client catches up), else
    /// `wm_output_of`.
    pub fn wm_requested_output(&self, w: &Window) -> Option<Output> {
        let c = center(self.wm_requested_frame(w));
        self.space
            .output_under(Point::from(c))
            .next()
            .cloned()
            .or_else(|| self.wm_output_of(w))
    }

    /// Puts `w` back as `p` placed it.
    fn wm_apply_placement(&mut self, w: &Window, p: &Placement) {
        let d = WmData::get(w);
        let output = self
            .space
            .outputs()
            .find(|o| o.name() == p.output)
            .cloned()
            .or_else(|| self.output_at(Point::from(center(p.frame))));
        let Some(output) = output else {
            return;
        };
        let was_maximized = d.layout.get() == Layout::Maximized;
        d.layout.set(p.layout);
        if p.fullscreen != d.fullscreen.get() {
            if !p.fullscreen {
                // Leaving fullscreen goes to `fs_restore` (a free window).
                d.fs_restore.set(Some(p.frame));
            }
            self.wm_set_fullscreen(w, p.fullscreen, Some(output));
        } else if p.fullscreen {
            self.wm_fullscreen_on(w, &output);
        } else {
            self.wm_apply_frame_for_layout(w, Some(p.frame), p.layout);
        }
        d.restore.set(p.restore);
        d.fs_restore.set(p.fs_restore);
        if was_maximized != (p.layout == Layout::Maximized) {
            d.maximize_seen.set(Some(p.layout == Layout::Maximized));
        }
    }

    /// A fullscreen window takes `output`.
    fn wm_fullscreen_on(&mut self, w: &Window, output: &Output) {
        let og = self.space.output_geometry(output).unwrap_or_default();
        let wl_output = w.toplevel().and_then(|t| {
            let client = self.display_handle.get_client(t.wl_surface().id()).ok()?;
            output.client_outputs(&client).next()
        });
        self.wm_configure(w, og, |s| {
            s.states.set(Xs::Fullscreen);
            s.fullscreen_output = wl_output;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn seen(name: &str, geo: Rect) -> Seen {
        Seen {
            name: name.into(),
            geo,
        }
    }

    #[test]
    fn move_to_area_as_kwin() {
        // From a 640x480 output at 800,0 to an 800x600 one at 0,0: the
        // centre offset scales by 1.25; inside stays inside.
        let g = r(900, 100, 200, 100);
        assert_eq!(
            move_to_area(g, r(800, 0, 640, 480), r(0, 0, 800, 600)),
            r(150, 138, 200, 100)
        );
        // Too big for the new area: shrunk to fit and kept inside.
        let big = r(800, 0, 640, 480);
        assert_eq!(move_to_area(big, big, r(0, 0, 320, 240)), r(0, 0, 320, 240));
        // Partly outside the old area: only moved.
        let out = r(1300, 400, 300, 200);
        assert_eq!(
            move_to_area(out, r(800, 0, 640, 480), r(0, 0, 640, 480)),
            r(500, 400, 300, 200)
        );
    }

    #[test]
    fn nearest_and_offscreen() {
        let outs = [seen("A", r(0, 0, 800, 600)), seen("B", r(800, 0, 640, 480))];
        assert_eq!(nearest(&outs, (900.0, 100.0)), Some(1));
        // Below B, nearer to B than to A.
        assert_eq!(nearest(&outs, (1000.0, 590.0)), Some(1));
        assert_eq!(nearest(&outs, (-50.0, 700.0)), Some(0));
        assert_eq!(nearest(&[], (0.0, 0.0)), None);
        // Wholly right of the area: a quarter of its width shows.
        assert_eq!(
            check_offscreen(r(900, 10, 300, 100), r(0, 0, 800, 600)),
            r(600, 10, 300, 100)
        );
        assert_eq!(
            check_offscreen(r(-400, 10, 300, 100), r(0, 0, 800, 600)),
            r(-100, 10, 300, 100)
        );
        assert_eq!(
            check_offscreen(r(10, 10, 300, 100), r(0, 0, 800, 600)),
            r(10, 10, 300, 100)
        );
    }

    #[test]
    fn layout_keys_ignore_order_and_see_geometry() {
        let a = seen("A", r(0, 0, 800, 600));
        let b = seen("B", r(800, 0, 640, 480));
        assert_eq!(
            layout_key(&[a.clone(), b.clone()]),
            layout_key(&[b.clone(), a.clone()])
        );
        assert_ne!(
            layout_key(&[a.clone(), b.clone()]),
            layout_key(std::slice::from_ref(&a))
        );
        let moved = seen("B", r(800, 100, 640, 480));
        assert_ne!(layout_key(&[a.clone(), b]), layout_key(&[a, moved]));
    }

    #[test]
    fn restores_unless_the_user_changed_it() {
        let outs = [seen("A", r(0, 0, 800, 600)), seen("B", r(800, 0, 640, 480))];
        let saved = Placement {
            output: "B".into(),
            frame: r(900, 100, 200, 100),
            layout: Layout::Free,
            fullscreen: false,
            restore: None,
            fs_restore: None,
            moves: 2,
        };
        // Moved over to A by the WM: returns.
        let now = Placement {
            output: "A".into(),
            frame: r(150, 138, 200, 100),
            ..saved.clone()
        };
        assert!(should_restore(&now, &saved, None, None, &outs));
        // Moved by hand since, or maximized: stays.
        let dragged = Placement {
            moves: 3,
            ..now.clone()
        };
        assert!(!should_restore(&dragged, &saved, None, None, &outs));
        let maximized = Placement {
            layout: Layout::Maximized,
            ..now.clone()
        };
        assert!(!should_restore(&maximized, &saved, None, None, &outs));
        // ... unless its output in the layout being left is gone.
        let left = Placement {
            output: "C".into(),
            ..now.clone()
        };
        assert!(should_restore(&dragged, &saved, None, Some(&left), &outs));
        // A custom tile's window, freed when its output went, returns.
        let tiled = Placement {
            layout: Layout::Tile(1),
            ..saved.clone()
        };
        assert!(should_restore(&now, &tiled, None, None, &outs));
        // The state the last return gave it, on the same output: returns.
        let last = Placement {
            moves: 3,
            ..now.clone()
        };
        assert!(should_restore(&dragged, &saved, Some(&last), None, &outs));
        let elsewhere = Placement {
            output: "B".into(),
            ..last
        };
        assert!(!should_restore(
            &dragged,
            &saved,
            Some(&elsewhere),
            None,
            &outs
        ));
    }
}
