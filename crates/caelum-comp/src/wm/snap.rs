//! Snapping while moving and resizing, ported from KWin's
//! `Workspace::adjustWindowPosition` and `adjustWindowSize`
//! (workspace.cpp) with the user's settings: border and window snap
//! zones of `windows.snap_distance`, no centre snap, snapping not limited
//! to overlapping windows. Right and bottom edges are exclusive
//! (`x + width`), as KWin's `RectF` has them. KWin's quirks are kept: a
//! border snap from inside the area leaves a negative delta that no
//! window snap can beat.
//!
//! Rectangles are frames (title bar included), in global coordinates.

use smithay::utils::{Logical, Point, Rectangle, Size};

use super::Edges;

type Rect = Rectangle<i32, Logical>;

fn bounds(r: &Rect) -> (i32, i32, i32, i32) {
    (r.loc.x, r.loc.y, r.loc.x + r.size.w, r.loc.y + r.size.h)
}

/// Where a frame moved to `frame` snaps: to the edges of `area` (the
/// work area) within `border` px, to the edges and corners of `others`
/// within `window` px.
#[cfg(test)]
pub fn adjust_position(
    frame: Rect,
    area: Rect,
    others: &[Rect],
    border: i32,
    window: i32,
) -> Point<i32, Logical> {
    adjust_position_guided(frame, area, others, (border, border), window, (false, false))
}

/// The border snap zone on an axis a moved window is maximized along:
/// KWin widens it to `max(zone + 2, area / 16)` so the window stays
/// maximized until it is dragged that far.
pub fn maximized_zone(zone: i32, area_len: i32) -> i32 {
    (zone + 2).max(area_len / 16)
}

/// [`adjust_position`] for a (partially) maximized window: border zones
/// per axis (`(x, y)`), and no window snapping along the maximized axes
/// `guide` (horizontal, vertical), as KWin's `guideMaximized`.
pub fn adjust_position_guided(
    frame: Rect,
    area: Rect,
    others: &[Rect],
    border: (i32, i32),
    window: i32,
    guide: (bool, bool),
) -> Point<i32, Logical> {
    let (xmin, ymin, xmax, ymax) = bounds(&area);
    let (cx, cy, rx, ry) = bounds(&frame);
    let (cw, ch) = (frame.size.w, frame.size.h);
    let (mut nx, mut ny) = (cx, cy);
    let (mut dx, mut dy) = (xmax, ymax);
    let (bx, by) = border;
    let (gh, gv) = guide;

    if bx > 0 || by > 0 {
        if (xmin - cx).abs() < bx {
            dx = xmin - cx;
            nx = xmin;
        }
        if (rx - xmax).abs() < bx && (xmax - rx).abs() < dx {
            dx = rx - xmax;
            nx = xmax - cw;
        }
        if (ymin - cy).abs() < by {
            dy = ymin - cy;
            ny = ymin;
        }
        if (ry - ymax).abs() < by && (ymax - ry).abs() < dy {
            dy = ry - ymax;
            ny = ymax - ch;
        }
    }

    if window > 0 {
        for o in others {
            let (lx, ly, lrx, lry) = bounds(o);
            if !gh && cy <= lry && ly <= ry {
                if (lrx - cx).abs() < window && (lrx - cx).abs() < dx {
                    dx = (lrx - cx).abs();
                    nx = lrx;
                }
                if (rx - lx).abs() < window && (rx - lx).abs() < dx {
                    dx = (rx - lx).abs();
                    nx = lx - cw;
                }
            }
            if !gv && cx <= lrx && lx <= rx {
                if (lry - cy).abs() < window && (lry - cy).abs() < dy {
                    dy = (lry - cy).abs();
                    ny = lry;
                }
                if (ry - ly).abs() < window && (ry - ly).abs() < dy {
                    dy = (ry - ly).abs();
                    ny = ly - ch;
                }
            }
            // Corners: line up with a window snapped beside.
            if !gv && (nx == lrx || nx + cw == lx) {
                if (lry - ry).abs() < window && (lry - ry).abs() < dy {
                    dy = (lry - ry).abs();
                    ny = lry - ch;
                }
                if (cy - ly).abs() < window && (cy - ly).abs() < dy {
                    dy = (cy - ly).abs();
                    ny = ly;
                }
            }
            if !gh && (ny == lry || ny + ch == ly) {
                if (lrx - rx).abs() < window && (lrx - rx).abs() < dx {
                    dx = (lrx - rx).abs();
                    nx = lrx - cw;
                }
                if (cx - lx).abs() < window && (cx - lx).abs() < dx {
                    dx = (cx - lx).abs();
                    nx = lx;
                }
            }
        }
    }
    Point::from((nx, ny))
}

/// Snaps the moving `edges` of a frame being resized to `rect`.
pub fn adjust_size(
    rect: Rect,
    edges: Edges,
    area: Rect,
    others: &[Rect],
    border: i32,
    window: i32,
) -> Rect {
    let (xmin, ymin, xmax, ymax) = bounds(&area);
    let (cx, cy, rx, ry) = bounds(&rect);
    let (mut ncx, mut ncy, mut nrx, mut nry) = (cx, cy, rx, ry);

    // Opposite edges never move together, so each border snap stands alone.
    if border > 0 {
        if edges.top && (ymin - ncy).abs() < border {
            ncy = ymin;
        }
        if edges.bottom && (ymax - nry).abs() < border {
            nry = ymax;
        }
        if edges.left && (xmin - ncx).abs() < border {
            ncx = xmin;
        }
        if edges.right && (xmax - nrx).abs() < border {
            nrx = xmax;
        }
    }

    if window > 0 {
        let (mut dx, mut dy) = (window, window);
        for o in others {
            let (lx, ly, lrx, lry) = bounds(o);
            let within_width = cx <= lrx && lx <= rx;
            if edges.top && within_width && (lry - ncy).abs() < dy {
                dy = (lry - ncy).abs();
                ncy = lry;
            }
            if edges.bottom && within_width && (ly - nry).abs() < dy {
                dy = (ly - nry).abs();
                nry = ly;
            }
            let within_height = ncy <= lry && ly <= nry;
            if edges.left && within_height && (lrx - ncx).abs() < dx {
                dx = (lrx - ncx).abs();
                ncx = lrx;
            }
            if edges.right && within_height && (lx - nrx).abs() < dx {
                dx = (lx - nrx).abs();
                nrx = lx;
            }
            let beside = ncx == lrx || nrx == lx;
            if edges.top && beside && (ly - ncy).abs() < dy {
                dy = (ly - ncy).abs();
                ncy = ly;
            }
            if edges.bottom && beside && (lry - nry).abs() < dy {
                dy = (lry - nry).abs();
                nry = lry;
            }
            let stacked = ncy == lry || nry == ly;
            if edges.left && stacked && (lx - ncx).abs() < dx {
                dx = (lx - ncx).abs();
                ncx = lx;
            }
            if edges.right && stacked && (lrx - nrx).abs() < dx {
                dx = (lrx - nrx).abs();
                nrx = lrx;
            }
        }
    }
    Rectangle::new((ncx, ncy).into(), (nrx - ncx, nry - ncy).into())
}

/// KWin's `confineInteractiveMove`, for one output: keeps a strip of the
/// title bar (`min_visible`: 100 px wide, the title bar's height) inside
/// `screen` horizontally and inside the work area `area` vertically.
pub fn confine_move(
    frame: Rect,
    screen: Rect,
    area: Rect,
    min_visible: Size<i32, Logical>,
) -> Point<i32, Logical> {
    let mw = min_visible.w.min(frame.size.w);
    let mh = min_visible.h.min(frame.size.h);
    let x_lo = screen.loc.x - frame.size.w + mw;
    let x_hi = screen.loc.x + screen.size.w - mw;
    let y_lo = area.loc.y;
    let y_hi = (area.loc.y + area.size.h - mh).max(y_lo);
    Point::from((
        frame.loc.x.clamp(x_lo, x_hi.max(x_lo)),
        frame.loc.y.clamp(y_lo, y_hi),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    const AREA: (i32, i32, i32, i32) = (0, 0, 1920, 1034);

    fn area() -> Rect {
        r(AREA.0, AREA.1, AREA.2, AREA.3)
    }

    #[test]
    fn snaps_to_work_area_edges() {
        let p = adjust_position(r(7, 500, 400, 300), area(), &[], 10, 10);
        assert_eq!(p, (0, 500).into());
        let p = adjust_position(r(1525, 728, 400, 300), area(), &[], 10, 10);
        assert_eq!(p, (1520, 734).into());
        // Outside the zone: unchanged.
        let p = adjust_position(r(11, 500, 400, 300), area(), &[], 10, 10);
        assert_eq!(p, (11, 500).into());
    }

    #[test]
    fn snaps_beside_and_to_corners_of_windows() {
        let other = r(600, 200, 400, 300);
        // Left edge near the other's right edge, tops 4 px apart: snaps
        // beside it and lines the tops up.
        let p = adjust_position(r(1006, 204, 300, 200), area(), &[other], 10, 10);
        assert_eq!(p, (1000, 200).into());
        // Right edge near the other's left edge.
        let p = adjust_position(r(295, 400, 300, 200), area(), &[other], 10, 10);
        assert_eq!(p, (300, 400).into());
        // Below it: top to its bottom.
        let p = adjust_position(r(650, 508, 300, 200), area(), &[other], 10, 10);
        assert_eq!(p, (650, 500).into());
    }

    #[test]
    fn border_snap_from_inside_wins_over_windows() {
        // 5 px inside the left border and 3 px from a window's right edge:
        // KWin keeps the border snap (its delta is negative).
        let other = r(-400, 0, 408, 300);
        let p = adjust_position(r(5, 100, 300, 200), area(), &[other], 10, 10);
        assert_eq!(p, (0, 100).into());
    }

    #[test]
    fn resize_snaps_moving_edges_only() {
        let e = Edges {
            right: true,
            bottom: true,
            ..Edges::default()
        };
        let got = adjust_size(r(100, 100, 1815, 929), e, area(), &[], 10, 10);
        assert_eq!(got, r(100, 100, 1820, 934));
        // A window's left edge catches the right edge.
        let other = r(1000, 0, 300, 600);
        let got = adjust_size(r(100, 100, 896, 300), e, area(), &[other], 10, 10);
        assert_eq!(got, r(100, 100, 900, 300));
        let left = Edges {
            left: true,
            ..Edges::default()
        };
        let got = adjust_size(r(1304, 100, 300, 300), left, area(), &[other], 10, 10);
        assert_eq!(got, r(1300, 100, 304, 300));
    }

    #[test]
    fn confine_keeps_title_reachable() {
        let screen = r(0, 0, 1920, 1080);
        let mv = Size::from((100, 29));
        // Far left: 100 px of the title stay on screen.
        let p = confine_move(r(-900, 300, 800, 600), screen, area(), mv);
        assert_eq!(p, (-700, 300).into());
        // Above the work area or under the bottom panel: pulled back.
        let p = confine_move(r(300, -40, 800, 600), screen, area(), mv);
        assert_eq!(p, (300, 0).into());
        let p = confine_move(r(300, 1040, 800, 600), screen, area(), mv);
        assert_eq!(p, (300, 1005).into());
    }

    #[test]
    fn maximized_window_stays_until_a_sixteenth() {
        // A fully maximized frame dragged sideways: KWin's widened border
        // zone pulls it back until the drag passes area / 16.
        let a = area();
        let (zx, zy) = (maximized_zone(10, a.size.w), maximized_zone(10, a.size.h));
        let near = Rectangle::new((a.loc.x + zx - 1, a.loc.y + 3).into(), a.size);
        let p = adjust_position_guided(near, a, &[], (zx, zy), 10, (true, true));
        assert_eq!(p, a.loc);
        let far = Rectangle::new((a.loc.x + zx + 1, a.loc.y).into(), a.size);
        let p = adjust_position_guided(far, a, &[], (zx, zy), 10, (true, true));
        assert_ne!(p.x, a.loc.x);
        // Vertically maximized: sideways moves are free, windows do not
        // snap vertically.
        let other = r(a.loc.x + 900, a.loc.y + 300, 200, 200);
        let v = Rectangle::new((a.loc.x + 300, a.loc.y + 5).into(), (400, a.size.h).into());
        let p = adjust_position_guided(v, a, &[other], (10, zy), 10, (false, true));
        assert_eq!(p, (a.loc.x + 300, a.loc.y).into());
    }
}
