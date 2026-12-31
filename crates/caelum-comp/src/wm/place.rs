//! Placement of new windows: KWin's default `PlacementCentered`
//! (placement.cpp `placeCentered` + `cascadeIfCovering`), and transients
//! centred on their parent (KWin's `placeOnMainWindow`).

use smithay::desktop::{Window, WindowSurface};
use smithay::utils::{Logical, Point, Rectangle, Size};

use crate::state::State;

/// KWin's `cascadeOffset`: a 48th of the area each way.
fn cascade_offset(area: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    Point::from(((area.size.w / 48).max(1), (area.size.h / 48).max(1)))
}

fn right(r: Rectangle<i32, Logical>) -> i32 {
    r.loc.x + r.size.w
}

fn bottom(r: Rectangle<i32, Logical>) -> i32 {
    r.loc.y + r.size.h
}

/// The bounding box of two rectangles (KWin's `RectF |=`).
fn unite(
    a: Option<Rectangle<i32, Logical>>,
    b: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    match a {
        Some(a) => a.merge(b),
        None => b,
    }
}

/// `cascadeIfCovering`: while the candidate completely contains another
/// window's frame that windows above have not already covered, move it to
/// that window's top-left plus the cascade offset; if that leaves the area,
/// keep the original spot. `others` are frames from the top of the stack down.
pub fn cascade_if_covering(
    geometry: Rectangle<i32, Logical>,
    area: Rectangle<i32, Logical>,
    others: &[Rectangle<i32, Logical>],
) -> Rectangle<i32, Logical> {
    let offset = cascade_offset(area);
    let mut possible = geometry;
    // Each step moves right and down by at least one pixel, so this ends.
    'outer: loop {
        let mut covered: Option<Rectangle<i32, Logical>> = None;
        for &other in others {
            if !other.overlaps(possible) {
                continue;
            }
            if possible.contains_rect(other) && !covered.is_some_and(|c| c.contains_rect(other)) {
                possible.loc = other.loc + offset;
                if right(possible) > right(area) || bottom(possible) > bottom(area) {
                    return geometry;
                }
                continue 'outer;
            }
            let c = unite(covered, other);
            covered = Some(c);
            if c.contains_rect(area) {
                break;
            }
        }
        return possible;
    }
}

/// `placeCentered`: the frame centred in `area` (not above or left of it),
/// then cascaded if it would cover another window.
pub fn centered(
    frame_size: Size<i32, Logical>,
    area: Rectangle<i32, Logical>,
    others: &[Rectangle<i32, Logical>],
) -> Point<i32, Logical> {
    let x = (area.loc.x + (area.size.w - frame_size.w) / 2).max(area.loc.x);
    let y = (area.loc.y + (area.size.h - frame_size.h) / 2).max(area.loc.y);
    cascade_if_covering(Rectangle::new((x, y).into(), frame_size), area, others).loc
}

impl State {
    /// The parent window of a transient (dialog), if it is managed; a kill
    /// prompt's is the window it asks about.
    pub fn wm_parent(&self, w: &Window) -> Option<Window> {
        match w.underlying_surface() {
            WindowSurface::Wayland(t) => match t.parent() {
                Some(parent) => self.wm_window_for_toplevel(&parent),
                None => self
                    .wm_kill_prompt_parent(w)
                    .or_else(|| self.wm_action_prompt_parent(w)),
            },
            WindowSurface::X11(x) => {
                let id = x.is_transient_for()?;
                self.wm
                    .stack
                    .iter()
                    .find(|o| o.x11_surface().is_some_and(|s| s.window_id() == id))
                    .cloned()
            }
        }
    }

    /// Where a new window's frame goes: on its parent if it is a transient,
    /// otherwise centred in the work area with KWin's cascade.
    pub fn wm_initial_frame_loc(
        &self,
        w: &Window,
        frame_size: Size<i32, Logical>,
        area: Rectangle<i32, Logical>,
    ) -> Point<i32, Logical> {
        if let Some(parent) = self.wm_parent(w) {
            let p = self.wm_frame(&parent);
            let x = p.loc.x + (p.size.w - frame_size.w) / 2;
            let y = p.loc.y + (p.size.h - frame_size.h) / 2;
            // Kept inside the work area where it fits: the one under its
            // centre, since the main window may be on another screen
            // (KWin's `placeOnMainWindow`).
            let centre = Point::from((x + frame_size.w / 2, y + frame_size.h / 2));
            let area = self
                .output_at(centre.to_f64())
                .map_or(area, |o| self.work_area(&o));
            let x = x.min(right(area) - frame_size.w).max(area.loc.x);
            let y = y.min(bottom(area) - frame_size.h).max(area.loc.y);
            return (x, y).into();
        }
        let others: Vec<Rectangle<i32, Logical>> = self
            .space
            .elements()
            .rev()
            .filter(|o| *o != w)
            .map(|o| self.wm_frame(o))
            .collect();
        centered(frame_size, area, &others)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn centred_when_free() {
        let area = r(0, 0, 1920, 1034);
        assert_eq!(
            centered((800, 600).into(), area, &[]),
            Point::from((560, 217))
        );
    }

    #[test]
    fn cascades_over_a_covered_window() {
        let area = r(0, 0, 1920, 1034);
        // Same size, same spot: the new one cascades by (40, 21).
        let first = r(560, 217, 800, 600);
        assert_eq!(
            centered((800, 600).into(), area, &[first]),
            Point::from((600, 238))
        );
        // A smaller window inside the candidate also triggers the cascade.
        let small = r(700, 300, 100, 100);
        assert_eq!(
            centered((800, 600).into(), area, &[small]),
            Point::from((740, 321))
        );
        // A larger window is not covered: no cascade.
        let big = r(100, 100, 1500, 900);
        assert_eq!(
            centered((800, 600).into(), area, &[big]),
            Point::from((560, 217))
        );
    }

    #[test]
    fn keeps_spot_when_cascade_leaves_area() {
        let area = r(0, 0, 1000, 700);
        let first = r(0, 0, 1000, 700);
        assert_eq!(
            centered((1000, 700).into(), area, &[first]),
            Point::from((0, 0))
        );
    }

    #[test]
    fn larger_than_area_sticks_to_top_left() {
        let area = r(0, 0, 800, 600);
        assert_eq!(centered((1000, 700).into(), area, &[]), Point::from((0, 0)));
    }
}
