//! Quick tiles (halves and quarters) and the custom tile layout.
//!
//! Quick tiles follow KWin's quicktile.cpp (no padding) and its shortcut
//! combination (`combineQuickTileMode`). Custom tiles follow tile.cpp:
//! columns lerped over the work area, full padding at the work area's
//! edges and half on inner edges. Integer edges come from rounded prefix
//! sums with the ends forced, and the padding is split `p/2` / `p - p/2`
//! (Wm.lean W1, W2).

use smithay::utils::{Logical, Point, Rectangle};

/// A quick tile mode: a half (one flag) or a quarter (two flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quick {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl Quick {
    pub const LEFT: Quick = Quick {
        left: true,
        right: false,
        top: false,
        bottom: false,
    };
    pub const RIGHT: Quick = Quick {
        left: false,
        right: true,
        top: false,
        bottom: false,
    };
    pub const TOP: Quick = Quick {
        left: false,
        right: false,
        top: true,
        bottom: false,
    };
    pub const BOTTOM: Quick = Quick {
        left: false,
        right: false,
        top: false,
        bottom: true,
    };

    pub fn is_none(self) -> bool {
        self == Quick::default()
    }

    fn horizontal(self) -> bool {
        self.left || self.right
    }

    fn vertical(self) -> bool {
        self.top || self.bottom
    }

    /// The rectangle of this tile in `area` (KWin's quick tiles have no padding).
    pub fn rect(self, area: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
        let (x0, x1) = (area.loc.x, area.loc.x + area.size.w);
        let (y0, y1) = (area.loc.y, area.loc.y + area.size.h);
        let xm = x0 + area.size.w / 2;
        let ym = y0 + area.size.h / 2;
        let (l, r) = match (self.left, self.right) {
            (true, false) => (x0, xm),
            (false, true) => (xm, x1),
            _ => (x0, x1),
        };
        let (t, b) = match (self.top, self.bottom) {
            (true, false) => (y0, ym),
            (false, true) => (ym, y1),
            _ => (y0, y1),
        };
        Rectangle::new((l, t).into(), (r - l, b - t).into())
    }
}

/// KWin's `combineQuickTileMode(mode, other)` for a single-flag `mode`.
pub fn combine(mode: Quick, other: Quick) -> Quick {
    if other.horizontal() != other.vertical() {
        let mut out = other;
        if mode.left {
            out.right = false;
            out.left = true;
        } else if mode.right {
            out.left = false;
            out.right = true;
        } else if mode.top {
            out.bottom = false;
            out.top = true;
        } else if mode.bottom {
            out.top = false;
            out.bottom = true;
        }
        return out;
    }
    let mut c = other;
    if mode.left {
        if other.right {
            c.right = false;
        } else {
            c.left = true;
        }
    }
    if mode.right {
        if other.left {
            c.left = false;
        } else {
            c.right = true;
        }
    }
    if mode.top {
        if other.bottom {
            c.bottom = false;
        } else {
            c.top = true;
        }
    }
    if mode.bottom {
        if other.top {
            c.top = false;
        } else {
            c.bottom = true;
        }
    }
    c
}

/// KWin's quick-tile zones while dragging (window.cpp
/// `checkQuickTilingMaximizationZones`): within 20 px of a side of the
/// work area tiles a half, also within the top or bottom `corner_ratio` of
/// its height a quarter; within 5 px of its top maximizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Quick(Quick),
    Maximize,
}

pub fn zone_at(p: Point<f64, Logical>, area: Rectangle<i32, Logical>) -> Option<Zone> {
    const CORNER_RATIO: f64 = 0.25;
    let (ax, ay) = (area.loc.x as f64, area.loc.y as f64);
    let (aw, ah) = (area.size.w as f64, area.size.h as f64);
    let mut q = Quick::default();
    if p.x <= ax + 20.0 {
        q.left = true;
    } else if p.x >= ax + aw - 20.0 {
        q.right = true;
    }
    if !q.is_none() {
        if p.y <= ay + ah * CORNER_RATIO {
            q.top = true;
        } else if p.y >= ay + ah - ah * CORNER_RATIO {
            q.bottom = true;
        }
        return Some(Zone::Quick(q));
    }
    (p.y <= ay + 5.0).then_some(Zone::Maximize)
}

/// Where KWin looks for another output to call a zone's border inner
/// (`checkQuickTilingMaximizationZones`): one pixel past the work area's
/// edge, at the pointer.
pub fn inner_probe(
    zone: Zone,
    p: Point<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    match zone {
        Zone::Quick(q) if q.left => (area.loc.x - 1, p.y).into(),
        Zone::Quick(_) => (area.loc.x + area.size.w + 1, p.y).into(),
        Zone::Maximize => (p.x, area.loc.y - 1).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inner_probe_is_past_the_edge() {
        let area = r(1920, 0, 1920, 1080);
        let left = zone_at((1925.0, 500.0).into(), area).unwrap();
        assert_eq!(inner_probe(left, (1925, 500).into(), area), (1919, 500).into());
        let right = zone_at((3835.0, 500.0).into(), area).unwrap();
        assert_eq!(inner_probe(right, (3835, 500).into(), area), (3841, 500).into());
        let top = zone_at((2500.0, 2.0).into(), area).unwrap();
        assert_eq!(inner_probe(top, (2500, 2).into(), area), (2500, -1).into());
    }

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn combine_matches_kwin() {
        let tl = Quick {
            left: true,
            top: true,
            ..Default::default()
        };
        assert_eq!(combine(Quick::RIGHT, Quick::LEFT), Quick::RIGHT);
        assert_eq!(combine(Quick::TOP, Quick::LEFT), tl);
        assert_eq!(combine(Quick::RIGHT, tl), Quick::TOP);
        assert_eq!(combine(Quick::LEFT, Quick::default()), Quick::LEFT);
        assert_eq!(combine(Quick::LEFT, Quick::LEFT), Quick::LEFT);
    }

    #[test]
    fn zones() {
        let area = r(0, 0, 1920, 1034);
        assert_eq!(
            zone_at((5.0, 500.0).into(), area),
            Some(Zone::Quick(Quick::LEFT))
        );
        assert_eq!(
            zone_at((1915.0, 10.0).into(), area),
            Some(Zone::Quick(Quick {
                right: true,
                top: true,
                ..Default::default()
            }))
        );
        assert_eq!(zone_at((900.0, 2.0).into(), area), Some(Zone::Maximize));
        assert_eq!(zone_at((900.0, 400.0).into(), area), None);
    }
}
