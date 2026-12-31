//! The custom tile layout as a tree (KWin's tile editor: columns split
//! into rows and so on), from `windows.tiles` or else the
//! `windows.tile_layout` columns. `Layout::Tile(i)` is leaf `i` in depth
//! first order; for plain columns that is the column index, so windows
//! tiled before keep their places. The geometry is
//! `caelum_config::tiles`.
//!
//! As KWin (`TileManager`: a root tile per desktop and output), each
//! virtual desktop on each output may have its own layout
//! (`windows.tile_set`); a window's is that of its desktop (the current
//! one for a window on all desktops) on its output.
//!
//! A window holds its own tile on each desktop, as in KWin
//! (`tileForWindow(window, desktop)`): its live layout is for the desktop
//! it shows, and [`Memory`] keeps its quick or custom tile, with the
//! output, on the others. When the desktop it shows changes (a switch for
//! a window on all desktops, the window sent elsewhere) it takes its tile
//! there, or is untiled where it holds none (`wm_tiles_follow_desktop`,
//! KWin's `requestTile` in `updateWindowVisibilityAndActivateOnDesktopChange`).
//! Tiling and untiling on the shown desktop change only that desktop's
//! tile; a maximize forgets them all (`exitQuickTileMode`). Why the live
//! layout plus a map is KWin's membership exactly: 
//! `proofs/DesktopMemory.lean`, M.
//!
//! The shell's tile editor (Meta+T) applies each change at once with
//! `Request::SetTileSet`; windows follow their tiles.

use std::cell::RefCell;
use std::collections::BTreeMap;

use caelum_config::tiles::Cell;
use caelum_config::{TileNode, TileSet};
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::utils::{Logical, Point, Rectangle};

use super::desktops::DesktopEdit;
use super::{Edges, Layout, WmData};
use crate::state::State;

fn cell(r: Rectangle<i32, Logical>) -> Cell {
    [r.loc.x, r.loc.y, r.size.w, r.size.h]
}

fn rect(c: Cell) -> Rectangle<i32, Logical> {
    Rectangle::new((c[0], c[1]).into(), (c[2], c[3]).into())
}

/// Desktop `d` after `edit`; `None` for the removed one.
pub(super) fn desktop_after(edit: DesktopEdit, d: u32) -> Option<u32> {
    match edit {
        DesktopEdit::Insert { index } if d >= index => Some(d + 1),
        DesktopEdit::Remove { index } if d == index => None,
        DesktopEdit::Remove { index } if d > index => Some(d - 1),
        _ => Some(d),
    }
}

/// The leaf of `tree` in `area` under `c`, or else the nearest (KWin's
/// `RootTile::pick`).
fn pick(tree: &TileNode, area: Rectangle<i32, Logical>, c: (i32, i32)) -> Option<usize> {
    let cells = tree.leaf_cells(cell(area));
    tree.leaf_at(cell(area), c.0 as f64, c.1 as f64)
        .or_else(|| {
            (0..cells.len()).min_by_key(|&i| {
                let k = cells[i];
                let (dx, dy) = (
                    (k[0] + k[2] / 2 - c.0) as i64,
                    (k[1] + k[3] / 2 - c.1) as i64,
                );
                dx * dx + dy * dy
            })
        })
}

/// A tile held on a desktop: the output's name and the quick or custom
/// tile.
type Held = (String, Layout);

/// A window's tiles on the desktops it does not show (window user data).
#[derive(Clone, Debug, Default, PartialEq)]
struct Memory {
    /// The desktop the live layout (`WmData::layout`) is for; `None` until
    /// the window maps and after that desktop was removed.
    live: Option<u32>,
    /// The tile held on each other desktop.
    held: BTreeMap<u32, Held>,
}

/// What a window does when the desktop it shows changes.
#[derive(Debug, PartialEq)]
enum Take {
    Keep,
    Tile(Held),
    Untile,
}

impl Memory {
    /// The window now shows desktop `r` of `count` (`Mem.move`); `live` is
    /// its live tile, if it is tiled. The old desktop keeps that tile (or
    /// holds none); `r`'s becomes live, or none (`move_cur`). A desktop
    /// that is gone keeps nothing, and its tile went with it.
    fn moved(&mut self, r: u32, live: Option<Held>, count: u32) -> Take {
        self.held.retain(|&d, _| d < count);
        if self.live == Some(r) {
            return Take::Keep;
        }
        let known = self.live.filter(|&l| l < count);
        if let Some(l) = known {
            match &live {
                Some(t) => self.held.insert(l, t.clone()),
                None => self.held.remove(&l),
            };
        }
        let left = self.live.is_some();
        self.live = Some(r);
        match self.held.remove(&r) {
            Some(t) => Take::Tile(t),
            None if left && live.is_some() => Take::Untile,
            None => Take::Keep,
        }
    }

    /// The output `gone` left ([`State::wm_tiles_output_gone`]).
    fn output_gone(&mut self, gone: &str, to: Option<&str>) {
        self.held.retain(|_, (out, l)| {
            if out != gone {
                return true;
            }
            match (*l, to) {
                (Layout::Quick(_), Some(to)) => {
                    *out = to.to_owned();
                    true
                }
                _ => false,
            }
        });
    }

    /// A desktop inserted or removed: the desktops renumbered as KWin's ids
    /// stay. Whether the live one was removed.
    fn edit(&mut self, edit: DesktopEdit) -> bool {
        let held = std::mem::take(&mut self.held);
        self.held = held
            .into_iter()
            .filter_map(|(d, t)| Some((desktop_after(edit, d)?, t)))
            .collect();
        let gone = self.live.is_some_and(|l| desktop_after(edit, l).is_none());
        self.live = self.live.and_then(|l| desktop_after(edit, l));
        gone
    }
}

#[derive(Default)]
struct WindowMemory(RefCell<Memory>);

fn memory(w: &Window) -> &RefCell<Memory> {
    w.user_data().insert_if_missing(WindowMemory::default);
    &w.user_data()
        .get::<WindowMemory>()
        .expect("inserted just above")
        .0
}

impl State {
    /// The virtual desktop whose layouts `w` uses: its own, or the
    /// current one for a window on all desktops (or no window).
    fn wm_tile_desktop(&self, w: Option<&Window>) -> u32 {
        w.and_then(|w| WmData::get(w).desktop.get())
            .unwrap_or(self.wm.desktop)
    }

    /// The custom tile layout and padding for `w` on `output`.
    pub fn wm_tile_set(&self, w: Option<&Window>, output: &Output) -> (TileNode, u32) {
        let desktop = self.wm_tile_desktop(w);
        self.config.windows.tile_set_on(desktop, &output.name())
    }

    /// The frame of leaf `i` for `w` in the work area `area` of `output`.
    pub fn wm_tile_rect(
        &self,
        w: &Window,
        output: &Output,
        area: Rectangle<i32, Logical>,
        i: usize,
    ) -> Option<Rectangle<i32, Logical>> {
        let (tree, padding) = self.wm_tile_set(Some(w), output);
        let rects = tree.leaf_rects(cell(area), padding as i32);
        rects.get(i).copied().map(rect)
    }

    /// The leaf under `pos` for `w` (Shift+drag) in the work area `area`
    /// of `output`; none without a custom layout.
    pub fn wm_tile_at(
        &self,
        w: &Window,
        output: &Output,
        area: Rectangle<i32, Logical>,
        pos: Point<f64, Logical>,
    ) -> Option<usize> {
        let (tree, _) = self.wm_tile_set(Some(w), output);
        if tree.children.is_empty() {
            return None;
        }
        tree.leaf_at(cell(area), pos.x, pos.y)
    }

    /// The work-area edges leaf `i` touches for `w` placed at `frame`
    /// (KWin's `Tile::anchors`): none with padding.
    pub fn wm_tile_edges(&self, w: &Window, frame: Rectangle<i32, Logical>, i: usize) -> Edges {
        let c = frame.loc + Point::from((frame.size.w / 2, frame.size.h / 2));
        let output = self.space.output_under(c.to_f64()).next().cloned();
        let Some(output) = output.or_else(|| self.wm_output_of(w)) else {
            return Edges::default();
        };
        let (tree, padding) = self.wm_tile_set(Some(w), &output);
        if padding != 0 {
            return Edges::default();
        }
        const N: i32 = 1 << 20;
        let cells = tree.leaf_cells([0, 0, N, N]);
        cells.get(i).map_or(Edges::default(), |c| Edges {
            left: c[0] == 0,
            right: c[0] + c[2] == N,
            top: c[1] == 0,
            bottom: c[1] + c[3] == N,
        })
    }

    /// `Request::SetTileLayout`: use `tiles` now where no desktop and
    /// output has a layout of its own.
    pub fn wm_set_tile_layout(&mut self, tiles: TileNode, padding: u32, remap: &[Option<u32>]) {
        let w = &mut self.config.windows;
        match tiles.as_columns() {
            Some(columns) if !columns.is_empty() => {
                w.tile_layout = columns;
                w.tiles = None;
            }
            _ => w.tiles = Some(tiles),
        }
        w.tile_padding = padding;
        self.wm_retile(remap, |s, desktop, output| {
            let sets = &s.config.windows.tile_sets;
            !sets
                .iter()
                .any(|t| t.desktop == desktop && t.output == output)
        });
    }

    /// `Request::SetTileSet`: use `tiles` now for virtual desktop `desktop`
    /// on the output named `output`.
    pub fn wm_set_tile_set(
        &mut self,
        desktop: u32,
        output: String,
        tiles: TileNode,
        padding: u32,
        remap: &[Option<u32>],
    ) {
        let sets = &mut self.config.windows.tile_sets;
        let at = sets
            .iter()
            .position(|t| t.desktop == desktop && t.output == output);
        let set = TileSet {
            desktop,
            output: output.clone(),
            tiles,
            padding: Some(padding),
        };
        match at {
            Some(i) => sets[i] = set,
            None => sets.push(set),
        }
        self.wm_retile(remap, |_, d, o| d == desktop && o == output);
    }

    /// The layout of some desktops and outputs changed (`changed(desktop,
    /// output name)`): a window tiled there in old leaf `i` goes to
    /// `remap[i]`, or else to the leaf under its centre (the nearest leaf
    /// when none is under it, as KWin's `RootTile::pick`).
    fn wm_retile(&mut self, remap: &[Option<u32>], changed: impl Fn(&Self, u32, &str) -> bool) {
        for win in self.wm.stack.clone() {
            let d = WmData::get(&win);
            let Layout::Tile(old) = d.layout.get() else {
                continue;
            };
            let Some(output) = self.wm_output_of(&win) else {
                continue;
            };
            if !changed(self, self.wm_tile_desktop(Some(&win)), &output.name()) {
                continue;
            }
            let (tree, _) = self.wm_tile_set(Some(&win), &output);
            let leaves = tree.leaf_count().min(u8::MAX as usize + 1);
            let mapped = remap
                .get(old as usize)
                .copied()
                .flatten()
                .map(|j| j as usize)
                .filter(|&j| j < leaves);
            let new = mapped.or_else(|| self.wm_tile_pick(&win)).unwrap_or(0);
            d.layout.set(Layout::Tile(new as u8));
        }
        // The tiles held on other desktops change with them; a removed
        // leaf's windows go to the leaf under their centre (KWin's `Tile`
        // destructor).
        for win in self.wm.stack.clone() {
            let f = self.wm_frame(&win);
            let c = (f.loc.x + f.size.w / 2, f.loc.y + f.size.h / 2);
            let mut m = memory(&win).borrow_mut();
            for (&desktop, (out, l)) in m.held.iter_mut() {
                let Layout::Tile(old) = *l else {
                    continue;
                };
                if !changed(self, desktop, out) {
                    continue;
                }
                let (tree, _) = self.config.windows.tile_set_on(desktop, out);
                let leaves = tree.leaf_count().min(u8::MAX as usize + 1);
                let mapped = remap
                    .get(old as usize)
                    .copied()
                    .flatten()
                    .map(|j| j as usize)
                    .filter(|&j| j < leaves);
                let area = self
                    .space
                    .outputs()
                    .find(|o| o.name() == *out)
                    .map(|o| self.work_area(o));
                let new = mapped.or_else(|| pick(&tree, area?, c)).unwrap_or(0);
                *l = Layout::Tile(new as u8);
            }
        }
        // Tiled windows follow their tiles (as for a work-area change).
        self.wm_outputs_changed();
    }

    /// The desktop a window shows may have changed (a desktop switch for
    /// windows on all desktops, a window sent to another desktop, the
    /// desktops edited) and so may the layouts (the config read again):
    /// each window takes its tile on the desktop it shows, or is untiled
    /// where it holds none ([`Memory::moved`]); a custom tile past the
    /// layout's last leaf becomes the leaf under the window's centre.
    pub fn wm_tiles_follow_desktop(&mut self) {
        let count = self.wm_desktop_count();
        let grabbed = self.wm_grabbed_window();
        for win in self.wm.stack.clone() {
            self.wm_tiles_sync(&win, count, grabbed.as_ref() == Some(&win));
            let d = WmData::get(&win);
            let Layout::Tile(i) = d.layout.get() else {
                continue;
            };
            let Some(output) = self.wm_output_of(&win) else {
                continue;
            };
            let (tree, _) = self.wm_tile_set(Some(&win), &output);
            if i as usize >= tree.leaf_count() {
                let new = self.wm_tile_pick(&win).unwrap_or(0);
                d.layout.set(Layout::Tile(new as u8));
            }
        }
        self.wm_outputs_changed();
    }

    /// Hook (`wm_map`, after the rules): the live layout is for the
    /// desktop the window shows.
    pub fn wm_tiles_mapped(&self, w: &Window) {
        memory(w).borrow_mut().live = Some(self.wm_tile_desktop(Some(w)));
    }

    /// Hook (`wm_maximize`, into a maximize mode): the window holds no tile
    /// on any desktop (KWin's `exitQuickTileMode`).
    pub fn wm_tiles_forget(&self, w: &Window) {
        memory(w).borrow_mut().held.clear();
    }

    /// Hook (`rearrange`, an output gone): the tiles `w` holds on other
    /// desktops on that output go as KWin's `updateOutputs` takes them. A
    /// custom tile lets the window go; a quick tile moves to the same
    /// quick tile on `to`, the output nearest the gone one's centre.
    pub fn wm_tiles_output_gone(&self, w: &Window, gone: &str, to: Option<&str>) {
        memory(w).borrow_mut().output_gone(gone, to);
    }

    /// The live tile of `w` with its output, if it is tiled.
    fn wm_tile_live(&self, w: &Window) -> Option<Held> {
        let l = WmData::get(w).layout.get();
        l.is_tile()
            .then(|| self.wm_output_of(w))
            .flatten()
            .map(|o| (o.name(), l))
    }

    /// `w` takes the tile it holds on the desktop it shows now, or is
    /// untiled (KWin's `requestTile`); a window being moved stays under
    /// the pointer.
    fn wm_tiles_sync(&mut self, w: &Window, count: u32, grabbed: bool) {
        let r = self.wm_tile_desktop(Some(w));
        let live = self.wm_tile_live(w);
        let take = memory(w).borrow_mut().moved(r, live, count);
        if grabbed {
            return;
        }
        match take {
            Take::Keep => {}
            Take::Untile => self.wm_set_layout(w, Layout::Free),
            Take::Tile((out, layout)) => self.wm_tile_take(w, &out, layout),
        }
    }

    /// Puts `w` into `layout` on the output named `out`: a tile belongs to
    /// its output (KWin moves the window back to it); the free frame stays
    /// the one to return to.
    fn wm_tile_take(&mut self, w: &Window, out: &str, layout: Layout) {
        let d = WmData::get(w);
        let free = (d.layout.get() == Layout::Free).then(|| self.wm_frame(w));
        let target = self.space.outputs().find(|o| o.name() == out).cloned();
        if let Some(t) = target
            && self.wm_output_of(w).as_ref() != Some(&t)
            && let Some(g) = self.space.output_geometry(&t)
        {
            let f = self.wm_frame(w);
            let loc = g.loc + Point::from(((g.size.w - f.size.w) / 2, (g.size.h - f.size.h) / 2));
            self.wm_set_frame(w, Rectangle::new(loc, f.size), |_| {});
        }
        self.wm_set_layout(w, layout);
        if let Some(f) = free {
            d.restore.set(Some(f));
        }
    }

    /// A desktop inserted or removed (System Settings,
    /// `wm_desktops_edit`), before the config is read again: the tiles
    /// windows hold and, in the config file, the layouts of the desktops
    /// after it move with them and a removed desktop's go, as in KWin,
    /// which keys them by desktop id. A window shown on the removed desktop
    /// loses its tile there.
    pub fn wm_tiles_desktop_edit(&mut self, edit: DesktopEdit) {
        self.wm_tile_sets_desktop_edit(edit);
        for w in self.wm.stack.clone() {
            let gone = memory(&w).borrow_mut().edit(edit);
            if gone && WmData::get(&w).layout.get().is_tile() {
                self.wm_set_layout(&w, Layout::Free);
            }
        }
    }

    /// The config file's part of [`Self::wm_tiles_desktop_edit`].
    fn wm_tile_sets_desktop_edit(&self, edit: DesktopEdit) {
        let path = self.kwin_config_file();
        let r = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
                if renumber_tile_sets(&mut doc, edit) {
                    caelum_config::Config::write_text(&path, &doc.to_string())
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            });
        if let Err(e) = r {
            tracing::warn!(
                "tile layouts after the desktop edit: {}: {e}",
                path.display()
            );
        }
    }

    /// The leaf for a window's centre on its output.
    fn wm_tile_pick(&self, w: &Window) -> Option<usize> {
        let output = self.wm_output_of(w)?;
        let f = self.wm_frame(w);
        let (tree, _) = self.wm_tile_set(Some(w), &output);
        pick(
            &tree,
            self.work_area(&output),
            (f.loc.x + f.size.w / 2, f.loc.y + f.size.h / 2),
        )
    }
}

/// `[[windows.tile_set]]` in `doc` after `edit` (inline tables too);
/// whether anything changed.
fn renumber_tile_sets(doc: &mut toml_edit::DocumentMut, edit: DesktopEdit) -> bool {
    let Some(item) = doc
        .get_mut("windows")
        .and_then(|w| w.as_table_like_mut())
        .and_then(|w| w.get_mut("tile_set"))
    else {
        return false;
    };
    let sets = match std::mem::take(item).into_array_of_tables() {
        Ok(sets) => sets,
        Err(other) => {
            *item = other;
            return false;
        }
    };
    let mut changed = false;
    let mut kept = toml_edit::ArrayOfTables::new();
    for mut t in sets {
        let d = t.get("desktop").and_then(|v| v.as_integer());
        if let Some(d) = d.and_then(|d| u32::try_from(d).ok()) {
            match desktop_after(edit, d) {
                None => {
                    changed = true;
                    continue;
                }
                Some(n) if n != d => {
                    t["desktop"] = toml_edit::value(i64::from(n));
                    changed = true;
                }
                Some(_) => {}
            }
        }
        kept.push(t);
    }
    *item = toml_edit::Item::ArrayOfTables(kept);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktops(text: &str) -> Vec<(u32, String)> {
        let cfg = caelum_config::Config::from_toml(text).unwrap();
        let sets = cfg.windows.tile_sets.iter();
        sets.map(|t| (t.desktop, t.output.clone())).collect()
    }

    #[test]
    fn layouts_move_with_their_desktops() {
        let set = |d: u32, o: &str| {
            format!(
                "[[windows.tile_set]]\ndesktop = {d}\noutput = \"{o}\"\n\
                 tiles = {{ size = 1.0, direction = \"horizontal\" }}\n"
            )
        };
        let text = format!("[windows]\n{}{}{}", set(0, "A"), set(1, "B"), set(2, "A"));
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        // Desktop 2 (index 1) removed: its layout goes, the third's moves up.
        assert!(renumber_tile_sets(
            &mut doc,
            DesktopEdit::Remove { index: 1 }
        ));
        assert_eq!(
            desktops(&doc.to_string()),
            [(0, "A".into()), (1, "A".into())]
        );
        // One inserted first: both move down.
        assert!(renumber_tile_sets(
            &mut doc,
            DesktopEdit::Insert { index: 0 }
        ));
        assert_eq!(
            desktops(&doc.to_string()),
            [(1, "A".into()), (2, "A".into())]
        );
        // Past the last: nothing to do.
        assert!(!renumber_tile_sets(
            &mut doc,
            DesktopEdit::Insert { index: 3 }
        ));
        // The importer's empty inline list.
        let mut doc: toml_edit::DocumentMut = "[windows]\ntile_set = []\n".parse().unwrap();
        assert!(!renumber_tile_sets(
            &mut doc,
            DesktopEdit::Remove { index: 0 }
        ));
    }

    fn tile(out: &str, i: u8) -> Option<Held> {
        Some((out.into(), Layout::Tile(i)))
    }

    #[test]
    fn a_window_holds_a_tile_per_desktop() {
        let mut m = Memory {
            live: Some(0),
            ..Memory::default()
        };
        // Tiled on One, shown on Two where it holds none: untiled.
        assert_eq!(m.moved(1, tile("A", 0), 3), Take::Untile);
        // Tiled on Two too, then back on One: One's tile.
        assert_eq!(
            m.moved(0, tile("B", 2), 3),
            Take::Tile(("A".into(), Layout::Tile(0)))
        );
        // And Two's on Two (`move_back`), quick tiles as well.
        assert_eq!(
            m.moved(1, tile("A", 0), 3),
            Take::Tile(("B".into(), Layout::Tile(2)))
        );
        assert_eq!(m.moved(1, None, 3), Take::Keep);
        // Untiled on Two, so free there; One still holds its tile.
        assert_eq!(m.moved(2, None, 3), Take::Keep);
        let quick = Layout::Quick(Default::default());
        assert_eq!(
            m.moved(0, Some(("B".into(), quick)), 3),
            Take::Tile(("A".into(), Layout::Tile(0)))
        );
        assert_eq!(m.moved(2, None, 3), Take::Tile(("B".into(), quick)));
        // A maximize forgets every desktop (`wm_tiles_forget`).
        m.held.clear();
        assert_eq!(m.moved(0, None, 3), Take::Keep);
        // A window never tiled keeps what it has; so does a new one.
        let mut fresh = Memory::default();
        assert_eq!(fresh.moved(1, tile("A", 1), 3), Take::Keep);
        assert_eq!(fresh.live, Some(1));
    }

    #[test]
    fn tiles_leave_an_output_gone() {
        let quick = Layout::Quick(Default::default());
        let held = |to: Option<&str>| {
            let mut m = Memory {
                live: Some(3),
                held: [
                    (0, ("A".into(), Layout::Tile(1))),
                    (1, ("A".into(), quick)),
                    (2, ("B".into(), Layout::Tile(0))),
                ]
                .into(),
            };
            m.output_gone("A", to);
            m.held.into_iter().collect::<Vec<_>>()
        };
        // KWin's `updateOutputs`: the custom tile lets go, the quick tile
        // moves to the nearest output, other outputs' tiles stay.
        assert_eq!(
            held(Some("B")),
            [(1, ("B".into(), quick)), (2, ("B".into(), Layout::Tile(0)))]
        );
        assert_eq!(held(None), [(2, ("B".into(), Layout::Tile(0)))]);
    }

    #[test]
    fn tiles_move_with_their_desktops() {
        let mut m = Memory {
            live: Some(2),
            held: [
                (0, ("A".into(), Layout::Tile(0))),
                (1, ("A".into(), Layout::Tile(1))),
            ]
            .into(),
        };
        // Desktop 2 removed (the second): its tile goes, the third's moves up.
        assert!(!m.edit(DesktopEdit::Remove { index: 1 }));
        assert_eq!(m.live, Some(1));
        assert_eq!(m.held.keys().copied().collect::<Vec<_>>(), [0]);
        assert!(!m.edit(DesktopEdit::Insert { index: 0 }));
        assert_eq!(
            (m.live, m.held.keys().copied().collect::<Vec<_>>()),
            (Some(2), vec![1])
        );
        // The shown desktop removed: the caller untiles, and the window
        // takes its tile on the desktop it shows next.
        assert!(m.edit(DesktopEdit::Remove { index: 2 }));
        assert_eq!(m.live, None);
        assert_eq!(
            m.moved(1, None, 2),
            Take::Tile(("A".into(), Layout::Tile(0)))
        );
        // A desktop gone from the config's list (the clamp): its tile went
        // with it, nothing is kept for it.
        let mut m = Memory {
            live: Some(3),
            held: [(1, ("A".into(), Layout::Tile(1)))].into(),
        };
        assert_eq!(
            m.moved(1, tile("A", 0), 2),
            Take::Tile(("A".into(), Layout::Tile(1)))
        );
        assert!(m.held.is_empty());
        let mut m = Memory {
            live: Some(3),
            ..Memory::default()
        };
        assert_eq!(m.moved(1, tile("A", 0), 2), Take::Untile);
    }
}
