//! The tile editor (Meta+T), as KWin's `tileseditor` effect: a full-screen
//! overlay over the windows showing the custom tile layout of the work
//! area. Each tile offers "Split Left/Right", "Split Top/Bottom" and
//! "Delete"; the boundaries between neighbours are dragged to resize them; a bar at the top right sets the padding and
//! offers KWin's three preset layouts ("Load Layout…"). Escape, Meta+T or
//! a click on anything but a control closes it.
//!
//! As KWin's, it edits the layout of the current virtual desktop on the
//! output it opens on; each desktop on each output has its own. Every
//! change applies at once (`Request::SetTileSet`, windows in the tiles
//! follow); the layout is written to the config file when the editor
//! closes, as that pair's `[[windows.tile_set]]`.
//!
//! KWin's floating tiles and corner handles are not offered here (a
//! floating layout imported from Plasma is kept and drawn).

use super::ui::{Gesture, Place, Pointer};
use super::{Cx, ShortcutsMsg};
use crate::theme::{color, pt_to_px};
use crate::widget::Msg;
use caelum_config::tiles::Cell;
use caelum_config::{Theme as Palette, TileDirection, TileNode, TileSet};
use caelum_ipc::{Rect, Request};
use std::path::Path;
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::{Ctx, WindowId};

/// KWin's smallest tile, as a fraction of the work area.
const MIN_TILE: f64 = 0.15;
/// How far from a boundary a press still grabs it (logical px).
const GRAB: f32 = 8.0;
/// The padding spin box's range (KWin: 0 to 2 grid units).
const MAX_PADDING: u32 = 36;

#[derive(Clone, Debug, PartialEq)]
pub enum TilesMsg {
    Split(usize, TileDirection),
    Delete(usize),
    Padding(i32),
    Presets(bool),
    Preset(usize),
    Pointer(Gesture),
    Close,
}

fn msg(m: TilesMsg) -> Msg {
    Msg::Shortcuts(ShortcutsMsg::Tiles(m))
}

fn pointer_msg(g: Gesture) -> Msg {
    msg(TilesMsg::Pointer(g))
}

/// A boundary being dragged: between children `k` and `k + 1` of the
/// tile at `path`.
#[derive(Clone, Debug)]
struct Drag {
    path: Vec<usize>,
    k: usize,
    horizontal: bool,
    start: f32,
    /// The two sizes when the drag began, and the layout's total.
    a: f64,
    b: f64,
    total: f64,
    /// The layout's extent along the drag (px), and the smallest size.
    extent: f32,
    min: f64,
}

struct Open {
    window: WindowId,
    /// The virtual desktop and output whose layout this is.
    desktop: u32,
    output: String,
    /// The output's area and its work area, in global coordinates.
    logical: Rect,
    work: Rect,
    tree: TileNode,
    padding: u32,
    presets: bool,
    drag: Option<Drag>,
    pressed: bool,
    changed: bool,
}

#[derive(Default)]
pub struct Editor {
    open: Option<Open>,
    /// The layouts set here (the shell does not reread its config).
    last: Vec<TileSet>,
}

/// KWin's presets ("Load Layout…"): two columns, three columns
/// (¼ ½ ¼), and two columns with the left one (0.4) split in two rows.
pub fn preset(i: usize) -> TileNode {
    match i {
        0 => TileNode::columns(&[0.5, 0.5]),
        1 => TileNode::columns(&[0.25, 0.5, 0.25]),
        _ => {
            let mut left = TileNode::leaf(0.4);
            left.direction = TileDirection::Vertical;
            left.children = vec![TileNode::leaf(0.5), TileNode::leaf(0.5)];
            TileNode {
                children: vec![left, TileNode::leaf(0.6)],
                ..TileNode::default()
            }
        }
    }
}

/// Splits leaf `leaf` as KWin's `CustomTile::split`: beside it in its
/// layout when that layout runs the same way or has one tile, else into
/// two tiles inside it. Each half gets half its size. Returns the leaf
/// remap (`Request::SetTileLayout`).
pub fn split(tree: &mut TileNode, leaf: usize, dir: TileDirection) -> Option<Vec<Option<u32>>> {
    let n = tree.leaf_count();
    let path = tree.leaf_paths().get(leaf)?.clone();
    let halves = || vec![TileNode::leaf(0.5), TileNode::leaf(0.5)];
    match path.split_last() {
        None => {
            tree.direction = dir;
            tree.children = halves();
        }
        Some((&i, parent)) => {
            let parent = tree.get_mut(parent)?;
            if parent.children.len() < 2 || parent.direction == dir {
                parent.direction = dir;
                let half = parent.children[i].size / 2.0;
                parent.children[i].size = half;
                parent.children.insert(i + 1, TileNode::leaf(half));
            } else {
                let c = &mut parent.children[i];
                c.direction = dir;
                c.children = halves();
            }
        }
    }
    Some(
        (0..n)
            .map(|i| Some(if i <= leaf { i } else { i + 1 } as u32))
            .collect(),
    )
}

/// Removes leaf `leaf` as KWin's `CustomTile::remove`: its neighbours in
/// the layout take its space (half each when it had two), and a layout
/// left with one tile becomes a tile itself. Not the last tile. Its
/// windows go to the tile under their centre (remap `None`).
pub fn remove(tree: &mut TileNode, leaf: usize) -> Option<Vec<Option<u32>>> {
    let n = tree.leaf_count();
    let path = tree.leaf_paths().get(leaf)?.clone();
    let (&i, parent_path) = path.split_last()?;
    let parent = tree.get_mut(parent_path)?;
    let gone = parent.children.remove(i);
    if parent.direction != TileDirection::Floating {
        let len = parent.children.len();
        match (i.checked_sub(1), (i < len).then_some(i)) {
            (Some(p), Some(q)) => {
                parent.children[p].size += gone.size / 2.0;
                parent.children[q].size += gone.size / 2.0;
            }
            (Some(p), None) => parent.children[p].size += gone.size,
            (None, Some(q)) => parent.children[q].size += gone.size,
            (None, None) => {}
        }
        // A layout down to one plain tile is that tile (not the root).
        if !parent_path.is_empty()
            && parent.children.len() <= 1
            && parent.children.iter().all(|c| c.children.is_empty())
        {
            parent.children.clear();
        }
    }
    let shrunk = tree.leaf_count() < n;
    Some(
        (0..n)
            .map(|j| match j.cmp(&leaf) {
                std::cmp::Ordering::Less => Some(j as u32),
                std::cmp::Ordering::Equal => (!shrunk).then_some(j as u32),
                std::cmp::Ordering::Greater => Some(if shrunk { j - 1 } else { j } as u32),
            })
            .collect(),
    )
}

/// The first of two neighbours' new size when their boundary moves by
/// `delta` (in size units): clamped so both keep `min` (G2
/// `drag_keeps_min`); their sum stays the same (`drag_keeps_total`).
pub fn drag_size(a: f64, b: f64, min: f64, delta: f64) -> f64 {
    let min = min.min((a + b) / 2.0);
    (a + delta).clamp(min, a + b - min)
}

fn local(c: Cell, logical: Rect) -> [f32; 4] {
    [
        (c[0] - logical.x) as f32,
        (c[1] - logical.y) as f32,
        c[2] as f32,
        c[3] as f32,
    ]
}

/// Boundaries between neighbours of linear layouts, in surface
/// coordinates: (path, k, horizontal layout, bar rectangle).
fn boundaries(
    tree: &TileNode,
    work: Rect,
    logical: Rect,
) -> Vec<(Vec<usize>, usize, bool, [f32; 4])> {
    let cells = tree.node_cells([work.x, work.y, work.w, work.h]);
    let mut out = Vec::new();
    for (path, _) in &cells {
        let Some(node) = tree.get(path) else { continue };
        let horizontal = match node.direction {
            TileDirection::Horizontal => true,
            TileDirection::Vertical => false,
            TileDirection::Floating => continue,
        };
        for k in 0..node.children.len().saturating_sub(1) {
            let mut child = path.clone();
            child.push(k);
            let Some((_, c)) = cells.iter().find(|(p, _)| *p == child) else {
                continue;
            };
            let [x, y, w, h] = local(*c, logical);
            let bar = if horizontal {
                [x + w - GRAB, y, 2.0 * GRAB, h]
            } else {
                [x, y + h - GRAB, w, 2.0 * GRAB]
            };
            out.push((path.clone(), k, horizontal, bar));
        }
    }
    out
}

impl Editor {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn window(&self) -> Option<WindowId> {
        self.open.as_ref().map(|o| o.window)
    }

    /// Meta+T: opens on `output` (with its areas), or closes.
    pub fn toggle(&mut self, s: &mut Cx) {
        if self.open.is_some() {
            self.close(s.cx);
            return;
        }
        let Some(o) = s.output_info() else {
            return;
        };
        let layer = LayerOptions::new(Layer::Overlay, Anchor::ALL)
            .exclusive_zone(-1)
            .keyboard(KeyboardMode::Exclusive)
            .namespace("caelum-tiles-editor");
        let mut opts = WindowOptions::new("caelum-tiles-editor")
            .layer(layer)
            .transparent(true);
        opts.output = Some(o.name.clone());
        let window = s.cx.open_window(opts);
        let desktop = s.desktop.current_desktop;
        let w = &s.config.windows;
        let (tree, padding) = self
            .last
            .iter()
            .find(|t| t.desktop == desktop && t.output == o.name)
            .map(|t| (t.tiles.clone(), t.padding.unwrap_or(w.tile_padding)))
            .unwrap_or_else(|| w.tile_set_on(desktop, &o.name));
        self.open = Some(Open {
            window,
            desktop,
            output: o.name.clone(),
            logical: o.logical,
            work: o.work_area,
            tree,
            padding,
            presets: false,
            drag: None,
            pressed: false,
            changed: false,
        });
    }

    /// Closes, writing the layout to the config file if it changed.
    pub fn close(&mut self, cx: &mut Ctx<Msg>) {
        let Some(o) = self.open.take() else { return };
        cx.close_window(o.window);
        if !o.changed {
            return;
        }
        if let Some(path) = std::env::var_os("CAELUM_CONFIG")
            && let Err(e) = save(Path::new(&path), o.desktop, &o.output, &o.tree, o.padding)
        {
            eprintln!("caelum-shell: tile layout not saved: {e}");
        }
        self.last
            .retain(|t| (t.desktop, &t.output) != (o.desktop, &o.output));
        self.last.push(TileSet {
            desktop: o.desktop,
            output: o.output,
            tiles: o.tree,
            padding: Some(o.padding),
        });
    }

    /// The compositor closed the surface.
    pub fn closed(&mut self, id: WindowId, cx: &mut Ctx<Msg>) {
        if self.window() == Some(id) {
            self.close(cx);
        }
    }

    fn apply(o: &mut Open, remap: Vec<Option<u32>>, s: &mut Cx) {
        o.changed = true;
        s.outbox.borrow_mut().push_back(Request::SetTileSet {
            desktop: o.desktop,
            output: o.output.clone(),
            tiles: o.tree.clone(),
            padding: o.padding,
            remap,
        });
    }

    pub fn update(&mut self, m: TilesMsg, s: &mut Cx) {
        if m == TilesMsg::Close {
            self.close(s.cx);
            return;
        }
        let Some(o) = &mut self.open else { return };
        let n = o.tree.leaf_count();
        let identity = || (0..n as u32).map(Some).collect::<Vec<_>>();
        match m {
            TilesMsg::Split(leaf, dir) => {
                if let Some(remap) = split(&mut o.tree, leaf, dir) {
                    Self::apply(o, remap, s);
                }
            }
            TilesMsg::Delete(leaf) => {
                if n > 1
                    && let Some(remap) = remove(&mut o.tree, leaf)
                {
                    Self::apply(o, remap, s);
                }
            }
            TilesMsg::Padding(d) => {
                let p = (o.padding as i32 + d).clamp(0, MAX_PADDING as i32) as u32;
                if p != o.padding {
                    o.padding = p;
                    Self::apply(o, identity(), s);
                }
            }
            TilesMsg::Presets(open) => o.presets = open,
            TilesMsg::Preset(i) => {
                o.tree = preset(i);
                o.presets = false;
                Self::apply(o, vec![None; n], s);
            }
            TilesMsg::Pointer(Gesture::Press(x, y)) => {
                o.pressed = true;
                o.drag = boundaries(&o.tree, o.work, o.logical)
                    .into_iter()
                    .find(|(_, _, _, r)| {
                        x >= r[0] && y >= r[1] && x < r[0] + r[2] && y < r[1] + r[3]
                    })
                    .and_then(|(path, k, horizontal, _)| {
                        let node = o.tree.get(&path)?;
                        let cell = o
                            .tree
                            .node_cells([o.work.x, o.work.y, o.work.w, o.work.h])
                            .into_iter()
                            .find(|(p, _)| *p == path)?
                            .1;
                        let total: f64 = node.children.iter().map(|c| c.size.max(0.0)).sum();
                        let (extent, area) = if horizontal {
                            (cell[2], o.work.w)
                        } else {
                            (cell[3], o.work.h)
                        };
                        let extent = extent.max(1) as f32;
                        Some(Drag {
                            path,
                            k,
                            horizontal,
                            start: if horizontal { x } else { y },
                            a: node.children[k].size.max(0.0),
                            b: node.children[k + 1].size.max(0.0),
                            total,
                            extent,
                            min: MIN_TILE * area as f64 / extent as f64 * total,
                        })
                    });
            }
            TilesMsg::Pointer(Gesture::Drag(x, y)) => {
                let Some(d) = o.drag.clone() else { return };
                let delta = (if d.horizontal { x } else { y }) - d.start;
                let a = drag_size(d.a, d.b, d.min, delta as f64 / d.extent as f64 * d.total);
                if let Some(node) = o.tree.get_mut(&d.path)
                    && (node.children[d.k].size - a).abs() > f64::EPSILON
                {
                    node.children[d.k].size = a;
                    node.children[d.k + 1].size = d.a + d.b - a;
                    Self::apply(o, identity(), s);
                }
            }
            TilesMsg::Pointer(Gesture::Release(..)) => {
                let was_drag = o.drag.take().is_some();
                // A click on anything but a control closes, as in KWin.
                if std::mem::take(&mut o.pressed) && !was_drag && !o.presets {
                    self.close(s.cx);
                }
            }
            TilesMsg::Close => {}
        }
    }

    pub fn on_key(&self, window: WindowId, key: &KeyEvent) -> Option<Msg> {
        let o = self.open.as_ref().filter(|o| o.window == window)?;
        (key.key == Key::Escape).then(|| {
            msg(if o.presets {
                TilesMsg::Presets(false)
            } else {
                TilesMsg::Close
            })
        })
    }

    pub fn view(&self, window: WindowId, palette: &Palette) -> Option<Element<Msg>> {
        let o = self.open.as_ref().filter(|o| o.window == window)?;
        let fg = color(palette.text);
        let accent = color(palette.accent);
        let font = pt_to_px(palette.font_size);
        let grid = (font * 1.36).round();
        let rects = o
            .tree
            .leaf_rects([o.work.x, o.work.y, o.work.w, o.work.h], o.padding as i32);
        let removable = rects.len() > 1;
        let mut items: Vec<([f32; 4], Element<Msg>)> = Vec::new();
        for (i, r) in rects.iter().enumerate() {
            let r = local(*r, o.logical);
            let compact = r[2] < grid * 10.0 || r[3] < grid * 6.0;
            let action = |icon: &str, label: &str, m: TilesMsg| -> Element<Msg> {
                let mut content = vec![crate::glyphs::icon(icon, 16.0, fg)];
                if !compact {
                    content.push(text(label.to_owned()).color(fg).no_wrap().into());
                }
                Element::new(
                    button(row(content).gap(6.0).align(Align::Center))
                        .secondary()
                        .padding((10.0, 6.0))
                        .on_press(msg(m)),
                )
            };
            let mut buttons = vec![
                action(
                    "view-split-left-right",
                    "Split Left/Right",
                    TilesMsg::Split(i, TileDirection::Horizontal),
                ),
                action(
                    "view-split-top-bottom",
                    "Split Top/Bottom",
                    TilesMsg::Split(i, TileDirection::Vertical),
                ),
            ];
            if removable {
                buttons.push(action("edit-delete", "Delete", TilesMsg::Delete(i)));
            }
            let controls = if compact {
                row(buttons).gap(4.0)
            } else {
                column(buttons).gap(6.0).align(Align::Stretch)
            };
            let tile = container(controls)
                .center()
                .background(accent.with_alpha(0.18))
                .border(2.0, accent.with_alpha(0.85))
                .radius(palette.corner_radius);
            items.push((r, Element::new(tile)));
        }
        // The boundaries, drawn as handles in the gaps.
        for (_, _, horizontal, bar) in boundaries(&o.tree, o.work, o.logical) {
            let (w, h) = if horizontal {
                (4.0, bar[3] * 0.3)
            } else {
                (bar[2] * 0.3, 4.0)
            };
            let r = [
                bar[0] + (bar[2] - w) / 2.0,
                bar[1] + (bar[3] - h) / 2.0,
                w,
                h,
            ];
            items.push((
                r,
                Element::new(
                    container(gap(0.0))
                        .background(fg.with_alpha(0.7))
                        .radius(2.0),
                ),
            ));
        }
        // The padding and preset bar at the work area's top right.
        let small = |label: &str, m: TilesMsg| -> Element<Msg> {
            Element::new(
                button(text(label.to_owned()).color(fg))
                    .secondary()
                    .padding((10.0, 4.0))
                    .on_press(msg(m)),
            )
        };
        let bar = row![
            text("Padding:").color(fg),
            small("−", TilesMsg::Padding(-1)),
            Element::new(text(o.padding.to_string()).color(fg)).width(font * 2.0),
            small("+", TilesMsg::Padding(1)),
            small("Load Layout…", TilesMsg::Presets(true))
        ]
        .gap(8.0)
        .align(Align::Center);
        let bar = container(bar)
            .padding(8.0)
            .background(color(palette.window))
            .border(1.0, fg.with_alpha(0.15))
            .radius(palette.corner_radius);
        let bw = (font * 24.0).round();
        let work = local([o.work.x, o.work.y, o.work.w, o.work.h], o.logical);
        items.push((
            [work[0] + work[2] - bw - 8.0, work[1] + 8.0, bw, grid + 26.0],
            Element::new(bar),
        ));
        if o.presets {
            let choice = |label: &str, i: usize| -> Element<Msg> {
                Element::new(
                    button(text(label.to_owned()).color(fg))
                        .secondary()
                        .padding((14.0, 10.0))
                        .on_press(msg(TilesMsg::Preset(i))),
                )
            };
            let dialog = col![
                row![
                    choice("2 Columns", 0),
                    choice("3 Columns", 1),
                    choice("2 Columns, Split", 2)
                ]
                .gap(10.0),
                Element::new(
                    button(text("Close").color(fg))
                        .ghost()
                        .padding((14.0, 6.0))
                        .on_press(msg(TilesMsg::Presets(false)))
                )
            ]
            .gap(12.0)
            .align(Align::End);
            let dialog = container(dialog)
                .padding(16.0)
                .background(color(palette.window))
                .border(1.0, fg.with_alpha(0.15))
                .radius(palette.corner_radius);
            let (dw, dh) = ((font * 34.0).round(), (grid * 4.0 + 40.0).round());
            items.push((
                [
                    work[0] + (work[2] - dw) / 2.0,
                    work[1] + (work[3] - dh) / 2.0,
                    dw,
                    dh,
                ],
                Element::new(dialog),
            ));
        }
        let backdrop = container(Element::new(Place::new(items)).fill())
            .background(Color::BLACK.with_alpha(0.4));
        Some(Element::new(Pointer::new(Element::new(backdrop).fill(), pointer_msg)).fill())
    }
}

/// A share as written: six decimals, so a drag's float noise
/// (`0.15000000000000002`) stays out of the file.
fn tidy(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

/// The layout as TOML: an inline table per tile.
fn tile_table(t: &TileNode) -> toml_edit::InlineTable {
    let mut table = toml_edit::InlineTable::new();
    table.insert("size", tidy(t.size).into());
    if let Some(r) = t.rect {
        let mut a = toml_edit::Array::new();
        for v in r {
            a.push(tidy(v));
        }
        table.insert("rect", a.into());
    }
    let dir = match t.direction {
        TileDirection::Horizontal => "horizontal",
        TileDirection::Vertical => "vertical",
        TileDirection::Floating => "floating",
    };
    table.insert("direction", dir.into());
    if !t.children.is_empty() {
        let mut a = toml_edit::Array::new();
        for c in &t.children {
            a.push(tile_table(c));
        }
        table.insert("children", a.into());
    }
    table
}

/// Writes the layout of virtual desktop `desktop` on the output named
/// `output` into the TOML file at `path` (its `[[windows.tile_set]]`),
/// keeping the rest.
pub fn save(
    path: &Path,
    desktop: u32,
    output: &str,
    tree: &TileNode,
    padding: u32,
) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !doc.contains_table("windows") {
        doc["windows"] = toml_edit::table();
    }
    let not_tables = || {
        format!(
            "{}: windows.tile_set is not a list of tables",
            path.display()
        )
    };
    let w = doc["windows"]
        .as_table_like_mut()
        .ok_or_else(|| format!("{}: windows is not a table", path.display()))?;
    // The importer writes `tile_set = []` (an inline array) when there is
    // no set; it and inline tables become `[[windows.tile_set]]`, under a
    // key inserted afresh (the old one's spacing would show in the header).
    let mut sets = match w.remove("tile_set") {
        None => Default::default(),
        // `into_array_of_tables` refuses an empty array (no element type).
        Some(toml_edit::Item::Value(toml_edit::Value::Array(a))) if a.is_empty() => {
            Default::default()
        }
        Some(item) => item.into_array_of_tables().map_err(|_| not_tables())?,
    };
    let mut set = toml_edit::Table::new();
    set["desktop"] = toml_edit::value(desktop as i64);
    set["output"] = toml_edit::value(output);
    set["padding"] = toml_edit::value(padding as i64);
    set["tiles"] = toml_edit::value(tile_table(tree));
    let same = |t: &toml_edit::Table| {
        t.get("desktop").and_then(|v| v.as_integer()) == Some(desktop as i64)
            && t.get("output").and_then(|v| v.as_str()) == Some(output)
    };
    let found = sets.iter().position(same);
    match found.and_then(|i| sets.get_mut(i)) {
        Some(t) => *t = set,
        None => sets.push(set),
    }
    w.insert("tile_set", toml_edit::Item::ArrayOfTables(sets));
    caelum_config::Config::write_text(path, &doc.to_string()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_config::Config;

    fn widths(t: &TileNode) -> Vec<f64> {
        t.children.iter().map(|c| c.size).collect()
    }

    #[test]
    fn splitting_follows_kwin() {
        // The user's three columns; split the middle one left/right: a
        // fourth column beside it, the middle halved.
        let mut t = TileNode::columns(&[0.25, 0.5, 0.25]);
        assert_eq!(
            split(&mut t, 1, TileDirection::Horizontal).unwrap(),
            [Some(0), Some(1), Some(3)]
        );
        assert_eq!(widths(&t), [0.25, 0.25, 0.25, 0.25]);
        // Top/bottom across a horizontal layout of four: two rows inside.
        split(&mut t, 0, TileDirection::Vertical).unwrap();
        assert_eq!(t.leaf_count(), 5);
        assert_eq!(t.children[0].direction, TileDirection::Vertical);
        assert_eq!(widths(&t.children[0]), [0.5, 0.5]);
        // A single tile becomes two.
        let mut one = TileNode::default();
        split(&mut one, 0, TileDirection::Vertical).unwrap();
        assert_eq!(
            (one.direction, one.leaf_count()),
            (TileDirection::Vertical, 2)
        );
    }

    #[test]
    fn removing_gives_the_space_to_the_neighbours() {
        let mut t = TileNode::columns(&[0.25, 0.5, 0.25]);
        assert_eq!(remove(&mut t, 1).unwrap(), [Some(0), None, Some(1)]);
        assert_eq!(widths(&t), [0.5, 0.5]);
        let mut t = preset(2);
        // Deleting one of the two rows leaves the left column a plain tile.
        assert_eq!(remove(&mut t, 0).unwrap(), [None, Some(0), Some(1)]);
        assert_eq!(t.as_columns(), Some(vec![0.4, 0.6]));
        // The last tile cannot go: the root has no layout to leave.
        let mut one = TileNode::default();
        assert!(remove(&mut one, 0).is_none());
    }

    #[test]
    fn drags_keep_both_sides_at_the_minimum() {
        assert!((drag_size(0.25, 0.5, 0.15, 0.1) - 0.35).abs() < 1e-12);
        assert_eq!(drag_size(0.25, 0.5, 0.15, -0.5), 0.15);
        assert!((drag_size(0.25, 0.5, 0.15, 0.9) - 0.6).abs() < 1e-12);
        // Too small for both minimums: they meet in the middle.
        assert_eq!(drag_size(0.1, 0.1, 0.15, 0.05), 0.1);
    }

    #[test]
    fn boundaries_sit_between_neighbours() {
        let t = TileNode::columns(&[0.25, 0.5, 0.25]);
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1034,
        };
        let logical = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let b = boundaries(&t, work, logical);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].3[0] + GRAB, 480.0);
        assert_eq!(b[1].3[0] + GRAB, 1440.0);
        assert!(b.iter().all(|x| x.2));
    }

    #[test]
    fn saving_keeps_the_rest_of_the_file() {
        let dir = crate::sensors::scratch_dir("tiles-save");
        let f = dir.join("caelum.toml");
        std::fs::write(
            &f,
            "# mine\n[windows]\ndesktops = [\"A\"]\ntile_layout = [0.25, 0.5, 0.25]\n",
        )
        .unwrap();
        save(&f, 0, "DP-3", &preset(2), 6).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        let cfg = Config::from_toml(&text).unwrap();
        assert_eq!(cfg.windows.tile_set_on(0, "DP-3"), (preset(2), 6));
        // Only that desktop on that output (KWin's root tile per pair).
        let others = (preset(1), 4);
        assert_eq!(cfg.windows.tile_set_on(1, "DP-3"), others);
        assert_eq!(cfg.windows.tile_set_on(0, "HDMI-A-1"), others);
        // Saving the pair again replaces it; another pair is added.
        save(&f, 0, "DP-3", &preset(0), 4).unwrap();
        save(&f, 1, "DP-3", &preset(2), 0).unwrap();
        let cfg = Config::from_toml(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(cfg.windows.tile_sets.len(), 2);
        assert_eq!(cfg.windows.tile_set_on(0, "DP-3"), (preset(0), 4));
        assert_eq!(cfg.windows.tile_set_on(1, "DP-3"), (preset(2), 0));
        assert_eq!(cfg.windows.tile_tree(), preset(1));
        assert_eq!(cfg.windows.desktops, ["A"]);
        // An imported file has `tile_set = []`, an inline array.
        std::fs::write(&f, "[windows]\ntile_set = []\n").unwrap();
        save(&f, 0, "DP-3", &preset(2), 6).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("[[windows.tile_set]]\n"), "{text}");
        let cfg = Config::from_toml(&text).unwrap();
        assert_eq!(cfg.windows.tile_set_on(0, "DP-3"), (preset(2), 6));
    }
}
