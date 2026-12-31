//! Plasma's desktop grid:
//! cell sizes from the work area, saved cells, the first free cell for
//! the rest, hit testing, arrow-key moves and drag-moves.

use std::collections::BTreeMap;

/// Kirigami's `smallSpacing`.
pub const SPACING: f32 = 4.0;
/// Kirigami's `gridUnit` for Noto Sans 10 pt. The user's grid comes out
/// the same for 18 and 20 (`grid_matches_plasma`), so font metrics do not matter.
pub const GRID_UNIT: u32 = 18;
/// Label lines (Plasma's `textLines` default).
pub const TEXT_LINES: u32 = 2;

/// The grid over one work area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub cols: u32,
    pub rows: u32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub icon: f32,
}

impl Grid {
    /// `FolderView.qml`'s cell size for icon size `icon` on a `w×h` work
    /// area: a minimum cell, widened so whole cells fill the area.
    pub fn new(icon: u32, w: u32, h: u32) -> Grid {
        let g = GRID_UNIT;
        let min_w = (icon + 2 * g + 2 * SPACING as u32).max(16 * (2 + 4));
        let min_h = icon + g * TEXT_LINES + 3 * SPACING as u32;
        let cols = (w / min_w).max(1);
        let rows = (h / min_h).max(1);
        let cell_w = min_w + w.saturating_sub(cols * min_w) / cols;
        let cell_h = min_h + h.saturating_sub(rows * min_h) / rows;
        Grid {
            cols,
            rows,
            cell_w: cell_w as f32,
            cell_h: cell_h as f32,
            icon: icon as f32,
        }
    }

    pub fn origin(&self, (c, r): (u32, u32)) -> (f32, f32) {
        (c as f32 * self.cell_w, r as f32 * self.cell_h)
    }

    /// The icon's square in a cell (`FolderItemDelegate.qml`: top-centred
    /// in the frame, which is inset by `smallSpacing`).
    pub fn icon_rect(&self, cell: (u32, u32)) -> [f32; 4] {
        let (x, y) = self.origin(cell);
        [
            x + ((self.cell_w - self.icon) / 2.0).floor(),
            y + 2.0 * SPACING,
            self.icon,
            self.icon,
        ]
    }

    /// The label box: under the icon, the frame's width less one spacing.
    pub fn label_rect(&self, cell: (u32, u32), label_h: f32) -> [f32; 4] {
        let (x, y) = self.origin(cell);
        [
            x + 1.5 * SPACING,
            y + 3.0 * SPACING + self.icon,
            self.label_width(),
            label_h,
        ]
    }

    pub fn label_width(&self) -> f32 {
        self.cell_w - 3.0 * SPACING
    }

    /// The highlight frame, as tall as icon and label plus padding.
    pub fn frame_rect(&self, cell: (u32, u32), label_h: f32) -> [f32; 4] {
        let (x, y) = self.origin(cell);
        [
            x + SPACING,
            y + SPACING,
            self.cell_w - 2.0 * SPACING,
            self.icon + label_h + 3.0 * SPACING,
        ]
    }

    /// The cell under a point, if inside the grid.
    pub fn cell_at(&self, x: f32, y: f32) -> Option<(u32, u32)> {
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let (c, r) = ((x / self.cell_w) as u32, (y / self.cell_h) as u32);
        (c < self.cols && r < self.rows).then_some((c, r))
    }

    pub fn contains(&self, (c, r): (u32, u32)) -> bool {
        c < self.cols && r < self.rows
    }
}

/// Cells for `names` (in their listing order): the saved cell when it is
/// inside the grid and not taken, else the first free cell in row-major
/// order, as Plasma's positioner fills its stripes (rows by default).
/// Names that find no cell (a full grid) are left out.
pub fn place(
    grid: &Grid,
    names: &[&str],
    saved: &BTreeMap<String, [u32; 2]>,
) -> Vec<Option<(u32, u32)>> {
    let mut taken = vec![false; (grid.cols * grid.rows) as usize];
    let idx = |(c, r): (u32, u32)| (r * grid.cols + c) as usize;
    let mut out: Vec<Option<(u32, u32)>> = names
        .iter()
        .map(|n| {
            let cell = saved
                .get(*n)
                .map(|p| (p[0], p[1]))
                .filter(|&c| grid.contains(c) && !taken[idx(c)])?;
            taken[idx(cell)] = true;
            Some(cell)
        })
        .collect();
    let mut next = 0usize;
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        while next < taken.len() && taken[next] {
            next += 1;
        }
        if next == taken.len() {
            break;
        }
        taken[next] = true;
        *slot = Some((next as u32 % grid.cols, next as u32 / grid.cols));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// The item an arrow key moves to from `from`: the nearest occupied cell
/// that way, staying in the same row (or column) when it can: ranked by
/// distance across the arrow, then along it.
pub fn neighbour(cells: &[(u32, u32)], from: (u32, u32), dir: Dir) -> Option<usize> {
    let (fc, fr) = (from.0 as i64, from.1 as i64);
    cells
        .iter()
        .enumerate()
        .filter_map(|(i, &(c, r))| {
            let (dc, dr) = (c as i64 - fc, r as i64 - fr);
            let (along, across) = match dir {
                Dir::Right => (dc, dr),
                Dir::Left => (-dc, dr),
                Dir::Down => (dr, dc),
                Dir::Up => (-dr, dc),
            };
            (along > 0).then_some((i, (across.abs(), along)))
        })
        .min_by_key(|&(_, key)| key)
        .map(|(i, _)| i)
}

/// Where the selected items land when dragged by `(dc, dr)` cells: each
/// keeps its offset when that cell is inside and free, else takes the free
/// cell nearest to it. `cells` holds every item's cell, `moving` the
/// indices dragged.
pub fn drag_targets(
    grid: &Grid,
    cells: &[(u32, u32)],
    moving: &[usize],
    (dc, dr): (i64, i64),
) -> Vec<(u32, u32)> {
    let mut taken = vec![false; (grid.cols * grid.rows) as usize];
    let idx = |(c, r): (u32, u32)| (r * grid.cols + c) as usize;
    for (i, &c) in cells.iter().enumerate() {
        if !moving.contains(&i) && grid.contains(c) {
            taken[idx(c)] = true;
        }
    }
    let clamp = |v: i64, n: u32| v.clamp(0, n as i64 - 1) as u32;
    moving
        .iter()
        .map(|&i| {
            let (c, r) = cells[i];
            let want = (
                clamp(c as i64 + dc, grid.cols),
                clamp(r as i64 + dr, grid.rows),
            );
            let got = nearest_free(grid, &taken, want).unwrap_or(cells[i]);
            if grid.contains(got) {
                taken[idx(got)] = true;
            }
            got
        })
        .collect()
}

fn nearest_free(grid: &Grid, taken: &[bool], want: (u32, u32)) -> Option<(u32, u32)> {
    let idx = |(c, r): (u32, u32)| (r * grid.cols + c) as usize;
    let max = grid.cols.max(grid.rows) as i64;
    for d in 0..=max {
        // The ring at Chebyshev distance d, nearest by Manhattan first.
        let mut ring: Vec<(i64, (u32, u32))> = Vec::new();
        for dr in -d..=d {
            for dc in -d..=d {
                if dc.abs().max(dr.abs()) != d {
                    continue;
                }
                let (c, r) = (want.0 as i64 + dc, want.1 as i64 + dr);
                if c < 0 || r < 0 || c >= grid.cols as i64 || r >= grid.rows as i64 {
                    continue;
                }
                let cell = (c as u32, r as u32);
                if !taken[idx(cell)] {
                    ring.push((dc.abs() + dr.abs(), cell));
                }
            }
        }
        if let Some(&(_, cell)) = ring.iter().min_by_key(|(m, (c, r))| (*m, *r, *c)) {
            return Some(cell);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_matches_plasma() {
        let g = Grid::new(48, 1920, 1034);
        assert_eq!((g.cols, g.rows, g.cell_w, g.cell_h), (20, 10, 96.0, 103.0));
        assert_eq!(g.icon_rect((0, 0)), [24.0, 8.0, 48.0, 48.0]);
        assert_eq!(
            g.label_rect((1, 2), 36.0),
            [96.0 + 6.0, 206.0 + 60.0, 84.0, 36.0]
        );
        assert_eq!(
            g.frame_rect((0, 0), 36.0),
            [4.0, 4.0, 88.0, 48.0 + 36.0 + 12.0]
        );
        assert_eq!(g.cell_at(95.9, 102.9), Some((0, 0)));
        assert_eq!(g.cell_at(96.0, 103.0), Some((1, 1)));
        assert_eq!(g.cell_at(1920.0, 0.0), None);
        // Icon 32 would give 12 rows (`icon32_contradicts_saved_rows`).
        assert_eq!(Grid::new(32, 1920, 1034).rows, 12);
    }

    #[test]
    fn saved_cells_win_and_the_rest_fill_rows() {
        let g = Grid::new(48, 1920, 1034);
        let saved = BTreeMap::from([
            ("b".to_owned(), [0, 0]),
            ("c".to_owned(), [0, 0]),
            ("d".to_owned(), [25, 0]),
        ]);
        let cells = place(&g, &["a", "b", "c", "d"], &saved);
        // b keeps its cell; c's is taken and d's is off the grid, so a, c
        // and d take the first free cells in row-major order.
        assert_eq!(
            cells,
            vec![Some((1, 0)), Some((0, 0)), Some((2, 0)), Some((3, 0))]
        );
        let tiny = Grid::new(48, 96, 103);
        assert_eq!(
            place(&tiny, &["x", "y"], &BTreeMap::new()),
            vec![Some((0, 0)), None]
        );
    }

    #[test]
    fn arrows_move_to_the_nearest_item_that_way() {
        let cells = [(0, 0), (3, 0), (1, 1), (1, 5)];
        assert_eq!(
            neighbour(&cells, (0, 0), Dir::Right),
            Some(1),
            "the same row first"
        );
        assert_eq!(neighbour(&cells, (1, 1), Dir::Down), Some(3));
        assert_eq!(neighbour(&cells, (1, 1), Dir::Up), Some(0));
        assert_eq!(neighbour(&cells, (0, 0), Dir::Left), None);
    }

    #[test]
    fn drags_keep_offsets_and_avoid_taken_cells() {
        let g = Grid::new(48, 1920, 1034);
        let cells = [(0, 0), (1, 0), (2, 0)];
        // Move the first two right by one: (1,0) is moving away, (2,0) is
        // taken by the third, so the second goes to the nearest free cell.
        assert_eq!(
            drag_targets(&g, &cells, &[0, 1], (1, 0)),
            vec![(1, 0), (3, 0)]
        );
        // Off the left edge clamps to the grid.
        assert_eq!(drag_targets(&g, &cells, &[2], (-10, 0)), vec![(0, 1)]);
        assert_eq!(drag_targets(&g, &cells, &[2], (0, 3)), vec![(2, 3)]);
    }
}
