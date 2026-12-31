//! Geometry of the custom tile layout ([`TileNode`]), shared by the
//! compositor (where a tiled window goes) and the shell's tile editor
//! (where the tiles are drawn).
//!
//! Every split boundary is rounded to a whole pixel once and shared by the
//! tiles on both sides, so the leaves cover the area exactly: no gap and no
//! overlap for any sizes or depth (`proofs/Shortcuts.lean`, G1
//! `count_inside`). KWin rounds each tile's position and size on its own,
//! which can leave a pixel uncovered (G1 `independent_rounding_gap`).
//! Padding is KWin's (`Tile::windowGeometry`): the full amount against the
//! area's edges, half on each side of a boundary between tiles.

use crate::{TileDirection, TileNode};

/// A rectangle in whole logical pixels: x, y, width, height.
pub type Cell = [i32; 4];

/// The edges of a split of `[x, x + w)` into parts of the given sizes:
/// `x + round(w · prefix / total)`, the last forced to `x + w`, monotone
/// even for odd input (negative sizes count as 0). `sizes.len() + 1` edges.
pub fn split_edges(sizes: &[f64], x: i32, w: i32) -> Vec<i32> {
    let total: f64 = sizes.iter().map(|f| f.max(0.0)).sum();
    let n = sizes.len();
    let mut edges = Vec::with_capacity(n + 1);
    edges.push(x);
    let mut acc = 0.0;
    for (i, f) in sizes.iter().enumerate() {
        acc += f.max(0.0);
        let e = if i + 1 == n || total <= 0.0 { x + w } else { x + (w as f64 * acc / total).round() as i32 };
        let prev = *edges.last().unwrap_or(&x);
        edges.push(e.clamp(prev, (x + w).max(prev)));
    }
    edges
}

impl TileNode {
    /// Every tile (layouts and leaves) with its cell in `area`, depth
    /// first, parents before their children; each with its path (child
    /// indices from the root).
    pub fn node_cells(&self, area: Cell) -> Vec<(Vec<usize>, Cell)> {
        let mut out = Vec::new();
        walk(self, area, &mut Vec::new(), &mut out);
        out
    }

    /// The leaves' cells in `area`, in leaf order (depth first), without
    /// padding. Leaf `i` is the compositor's `Layout::Tile(i)`.
    pub fn leaf_cells(&self, area: Cell) -> Vec<Cell> {
        self.node_cells(area).into_iter().filter(|(p, _)| self.get(p).is_some_and(|n| n.children.is_empty())).map(|(_, c)| c).collect()
    }

    /// Where a window in each leaf goes: the leaf's cell less the padding.
    pub fn leaf_rects(&self, area: Cell, padding: i32) -> Vec<Cell> {
        self.leaf_cells(area).into_iter().map(|c| pad(c, area, padding.max(0))).collect()
    }

    /// The leaf under `(x, y)`: the last one in leaf order, so a floating
    /// tile wins over the tiles under it.
    pub fn leaf_at(&self, area: Cell, x: f64, y: f64) -> Option<usize> {
        self.leaf_cells(area).iter().rposition(|c| x >= c[0] as f64 && y >= c[1] as f64 && x < (c[0] + c[2]) as f64 && y < (c[1] + c[3]) as f64)
    }

    /// The paths of the leaves, in leaf order.
    pub fn leaf_paths(&self) -> Vec<Vec<usize>> {
        self.node_cells([0, 0, 0, 0]).into_iter().filter(|(p, _)| self.get(p).is_some_and(|n| n.children.is_empty())).map(|(p, _)| p).collect()
    }

    pub fn get(&self, path: &[usize]) -> Option<&TileNode> {
        path.iter().try_fold(self, |n, &i| n.children.get(i))
    }

    pub fn get_mut(&mut self, path: &[usize]) -> Option<&mut TileNode> {
        path.iter().try_fold(self, |n, &i| n.children.get_mut(i))
    }
}

fn walk(node: &TileNode, area: Cell, path: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, Cell)>) {
    out.push((path.clone(), area));
    if node.children.is_empty() {
        return;
    }
    let [x, y, w, h] = area;
    let sizes: Vec<f64> = node.children.iter().map(|c| c.size).collect();
    let cells: Vec<Cell> = match node.direction {
        TileDirection::Horizontal => {
            let e = split_edges(&sizes, x, w);
            (0..sizes.len()).map(|i| [e[i], y, e[i + 1] - e[i], h]).collect()
        }
        TileDirection::Vertical => {
            let e = split_edges(&sizes, y, h);
            (0..sizes.len()).map(|i| [x, e[i], w, e[i + 1] - e[i]]).collect()
        }
        TileDirection::Floating => node
            .children
            .iter()
            .map(|c| {
                let [rx, ry, rw, rh] = c.rect.unwrap_or([0.0, 0.0, 1.0, 1.0]);
                let at = |o: i32, len: i32, f: f64| (o + (len as f64 * f.clamp(0.0, 1.0)).round() as i32).clamp(o, o + len);
                let (x0, y0) = (at(x, w, rx), at(y, h, ry));
                let (x1, y1) = (at(x, w, rx + rw).max(x0), at(y, h, ry + rh).max(y0));
                [x0, y0, x1 - x0, y1 - y0]
            })
            .collect(),
    };
    for (i, (child, cell)) in node.children.iter().zip(cells).enumerate() {
        path.push(i);
        walk(child, cell, path, out);
        path.pop();
    }
}

/// `cell` less the padding: `p` against the area's edges, and across a
/// boundary `p - p/2` before it and `p/2` after it, so neighbours are
/// exactly `p` apart (the columns' rule, `Wm.lean` W2).
fn pad(cell: Cell, area: Cell, p: i32) -> Cell {
    let (before, after) = (p - p / 2, p / 2);
    let [x, y, w, h] = cell;
    let left = if x <= area[0] { p } else { after };
    let top = if y <= area[1] { p } else { after };
    let right = if x + w >= area[0] + area[2] { p } else { before };
    let bottom = if y + h >= area[1] + area[3] { p } else { before };
    [x + left, y + top, (w - left - right).max(1), (h - top - bottom).max(1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's layout gives the rectangles the column code gave
    /// (`caelum-comp` `wm/tile.rs`, `three_columns`).
    #[test]
    fn three_columns() {
        let t = TileNode::columns(&[0.25, 0.5, 0.25]);
        let area = [0, 0, 1920, 1034];
        assert_eq!(t.leaf_cells(area).iter().map(|c| c[0]).collect::<Vec<_>>(), [0, 480, 1440]);
        assert_eq!(t.leaf_rects(area, 4), [[4, 4, 474, 1026], [482, 4, 956, 1026], [1442, 4, 474, 1026]]);
        assert_eq!(t.leaf_at(area, 479.9, 10.0), Some(0));
        assert_eq!(t.leaf_at(area, 480.0, 10.0), Some(1));
        assert_eq!(t.leaf_at(area, 1920.0, 10.0), None);
    }

    fn sample() -> TileNode {
        // KWin's "2 columns, split" preset, then the right column split in three.
        let mut left = TileNode::leaf(0.4);
        left.direction = TileDirection::Vertical;
        left.children = vec![TileNode::leaf(0.5), TileNode::leaf(0.5)];
        let mut right = TileNode::leaf(0.6);
        right.direction = TileDirection::Vertical;
        right.children = vec![TileNode::leaf(1.0), TileNode::leaf(1.0), TileNode::leaf(1.0)];
        TileNode { children: vec![left, right], ..TileNode::default() }
    }

    /// Every pixel of the area is in exactly one leaf (G1 on a real tree).
    #[test]
    fn leaves_cover_the_area_once() {
        let t = sample();
        for area in [[0, 0, 1920, 1034], [-1280, 37, 1279, 1001], [5, 5, 3, 7]] {
            let cells = t.leaf_cells(area);
            assert_eq!(cells.len(), 5);
            for px in area[0]..area[0] + area[2] {
                for py in area[1]..area[1] + area[3] {
                    let n = cells.iter().filter(|c| px >= c[0] && py >= c[1] && px < c[0] + c[2] && py < c[1] + c[3]).count();
                    assert_eq!(n, 1, "{area:?} ({px}, {py})");
                }
            }
        }
    }

    #[test]
    fn padding_is_full_at_edges_and_split_between_tiles() {
        let t = sample();
        let r = t.leaf_rects([0, 0, 1000, 900], 5);
        // Left column: 0..400; its rows split at 450.
        assert_eq!(r[0], [5, 5, 400 - 5 - 3, 450 - 5 - 3]);
        assert_eq!(r[1], [5, 452, 392, 900 - 452 - 5]);
        // Right column: 400..1000, rows at 300 and 600.
        assert_eq!(r[2], [402, 5, 1000 - 402 - 5, 300 - 5 - 3]);
        assert_eq!(r[3][1], 302);
        assert_eq!(r[4], [402, 602, 593, 900 - 602 - 5]);
        assert_eq!(t.leaf_paths(), [vec![0, 0], vec![0, 1], vec![1, 0], vec![1, 1], vec![1, 2]]);
    }

    #[test]
    fn floating_tiles_sit_on_top() {
        let mut t = TileNode { direction: TileDirection::Floating, ..TileNode::default() };
        t.children = vec![TileNode { rect: Some([0.0, 0.0, 1.0, 1.0]), ..TileNode::default() }, TileNode { rect: Some([0.25, 0.25, 0.5, 0.5]), ..TileNode::default() }];
        let area = [0, 0, 100, 100];
        assert_eq!(t.leaf_cells(area)[1], [25, 25, 50, 50]);
        assert_eq!(t.leaf_at(area, 50.0, 50.0), Some(1));
        assert_eq!(t.leaf_at(area, 10.0, 50.0), Some(0));
    }

    /// Thirds cover exactly (`Wm.lean` W1), and an odd padding leaves a
    /// gap of exactly the padding between neighbours (W2).
    #[test]
    fn thirds_and_odd_padding() {
        let e = split_edges(&[1.0 / 3.0; 3], 0, 10);
        assert_eq!((e[0], e[3]), (0, 10));
        assert!(e.windows(2).all(|p| p[0] <= p[1]));
        let r = TileNode::columns(&[0.5, 0.5]).leaf_rects([0, 0, 100, 100], 5);
        assert_eq!(r[1][0] - (r[0][0] + r[0][2]), 5);
    }

    #[test]
    fn odd_sizes_stay_inside() {
        let e = split_edges(&[-1.0, 0.0, 0.0, 2.0], 10, 7);
        assert_eq!(e, [10, 10, 10, 10, 17]);
        assert_eq!(split_edges(&[0.0, 0.0], 3, 4), [3, 7, 7]);
    }
}
