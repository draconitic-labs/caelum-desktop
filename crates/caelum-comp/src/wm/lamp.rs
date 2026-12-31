//! KWin's `magiclamp` effect (`plugins/magiclamp/magiclamp.cpp`, KWin
//! 6.8.4), off by default: Plasma's Animations page offers it for
//! minimizing in place of squash. A minimizing window pours into the
//! point it goes to, its far end first, as a genie from a lamp; restoring
//! runs it back. The time line is linear, `animationTime(AnimationDuration
//! or 250 ms)`, turned round when the window changes its mind midway.
//!
//! As in KWin (an `OffscreenEffect`), the window is drawn offscreen every
//! frame and the texture is bent. KWin bends a grid of 40 px quads; here
//! the texture goes in strips a few pixels thick along the axis the window
//! pours along, each placed by KWin's formula at its own edges, so the
//! curve is followed closely rather than in 40 px pieces. Caelum's panels
//! publish no icon geometry, so the point is KWin's choice without one,
//! made at each frame: where the pointer is, moved onto the nearest edge
//! when it is over the window.

use std::cell::RefCell;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement};
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{CommitCounter, draw_render_elements};
use smithay::backend::renderer::{Bind, Color32F, Frame, Offscreen, Renderer, Texture};
use smithay::desktop::Window;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};

use crate::render::CaelumElement;

/// The thickness of a strip, in texture pixels, before it is bent.
const STRIP: i32 = 2;
/// The most a strip may be drawn along the axis, in output pixels: where
/// the window stretches, its strips are cut finer, so the straight sides
/// of each stay within this of the curve.
const STEP: f64 = 2.0;

/// The side of the window the point is on (KWin's `IconPosition`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

/// KWin's choice without icon geometry, for frame `geo` and the pointer at
/// `pt` (global logical, whole pixels as KWin's `toRect`/`toPoint`): the
/// side and the point, an empty rectangle. Over the window the nearest
/// edge wins (top, left, bottom, right on ties) and the point moves onto
/// it; outside, the first of above, left of, below, right of; top else.
pub fn toward(
    geo: Rectangle<i32, Logical>,
    pt: Point<i32, Logical>,
) -> (Side, Rectangle<i32, Logical>) {
    let (left, top) = (geo.loc.x, geo.loc.y);
    let (right, bottom) = (left + geo.size.w, top + geo.size.h);
    let mut p = pt;
    let side;
    if geo.contains(pt) {
        let mut s = Side::Top;
        let mut di = pt.y - top;
        if pt.x - left < di {
            di = pt.x - left;
            s = Side::Left;
        }
        if bottom - pt.y < di {
            di = bottom - pt.y;
            s = Side::Bottom;
        }
        if right - pt.x < di {
            s = Side::Right;
        }
        match s {
            Side::Top => p.y = top,
            Side::Left => p.x = left,
            Side::Bottom => p.y = bottom,
            Side::Right => p.x = right,
        }
        side = s;
    } else if pt.y < top {
        side = Side::Top;
    } else if pt.x < left {
        side = Side::Left;
    } else if pt.y > bottom {
        side = Side::Bottom;
    } else if pt.x > right {
        side = Side::Right;
    } else {
        side = Side::Top;
    }
    (side, Rectangle::new(p, Size::from((0, 0))))
}

/// KWin's `p_progress`: `|min(offset / distance, 1)|`, 1 where the
/// distance is nothing.
fn share(offset: f64, distance: f64) -> f64 {
    let r = (offset / distance).min(1.0).abs();
    if r.is_finite() { r } else { 1.0 }
}

/// Where the line of the window at `u` along the axis it pours along
/// (frame-local logical: y for top and bottom, x for left and right) goes
/// at `progress`, with the two ends `lo` and `hi` of the line across it:
/// `(u', lo', hi')`, frame-local. KWin's `apply`, per side.
pub fn bend(
    geo: Rectangle<f64, Logical>,
    icon: Rectangle<f64, Logical>,
    side: Side,
    progress: f64,
    u: f64,
    lo: f64,
    hi: f64,
) -> (f64, f64, f64) {
    let p = progress;
    let (gx, gy, w, h) = (geo.loc.x, geo.loc.y, geo.size.w, geo.size.h);
    let (ix, iy, iw, ih) = (icon.loc.x, icon.loc.y, icon.size.w, icon.size.h);
    // Across: towards the matching point of the icon's span.
    let across_x = |x: f64, t: f64| (ix + iw * (x / w) - (x + gx)) * t + x;
    let across_y = |y: f64, t: f64| (iy + ih * (y / h) - (y + gy)) * t + y;
    match side {
        Side::Bottom => {
            let q = u + (h - u) * p;
            let offset = (iy + u - gy) * p * (q * q * q / (h * h * h));
            let t = share(offset, iy - gy - u);
            ((u + offset).min(iy - gy), across_x(lo, t), across_x(hi, t))
        }
        Side::Top => {
            let q = h - u + u * p;
            let offset = (gy - ih + h + u - iy) * p * (q * q * q / (h * h * h));
            let t = share(offset, gy - ih + h - iy - (h - u));
            (
                (u - offset).max(iy + ih - gy),
                across_x(lo, t),
                across_x(hi, t),
            )
        }
        Side::Left => {
            let q = w - u + u * p;
            let offset = (gx - iw + w + u - ix) * p * (q * q * q / (w * w * w));
            let t = share(offset, gx - iw + w - ix - (w - u));
            (
                (u - offset).max(ix + iw - gx),
                across_y(lo, t),
                across_y(hi, t),
            )
        }
        Side::Right => {
            let q = u + (w - u) * p;
            let offset = (ix + u - gx) * p * (q * q * q / (w * w * w));
            let t = share(offset, ix - gx - u);
            ((u + offset).min(ix - gx), across_y(lo, t), across_y(hi, t))
        }
    }
}

/// The strips of a texture of `tex` pixels holding the window's frame
/// `geo` (global logical) and what is drawn around it, its top-left at
/// `area` (frame-local logical, `area.size` the texture's extent): each
/// strip's pixels and where it goes, through `phys` (global logical to
/// output physical). Strips that bend to nothing are left out.
pub fn strips(
    geo: Rectangle<f64, Logical>,
    icon: Rectangle<f64, Logical>,
    side: Side,
    progress: f64,
    area: Rectangle<f64, Logical>,
    tex: Size<i32, Buffer>,
    phys: impl Fn(Point<f64, Logical>) -> Point<f64, Physical>,
) -> Vec<(Rectangle<f64, Buffer>, Rectangle<i32, Physical>)> {
    if geo.size.w <= 0.0 || geo.size.h <= 0.0 || tex.w <= 0 || tex.h <= 0 {
        return Vec::new();
    }
    let along_y = matches!(side, Side::Top | Side::Bottom);
    let (len, start, extent, lo, hi) = if along_y {
        (
            tex.h,
            area.loc.y,
            area.size.h,
            area.loc.x,
            area.loc.x + area.size.w,
        )
    } else {
        (
            tex.w,
            area.loc.x,
            area.size.w,
            area.loc.y,
            area.loc.y + area.size.h,
        )
    };
    let line = |c: f64| {
        bend(
            geo,
            icon,
            side,
            progress,
            start + extent * c / len as f64,
            lo,
            hi,
        )
    };
    // Where a line lands along the axis, in output pixels.
    let reach = |a: f64| {
        let p = phys(
            geo.loc
                + if along_y {
                    Point::from((0.0, a))
                } else {
                    Point::from((a, 0.0))
                },
        );
        if along_y { p.y } else { p.x }
    };
    let mut cuts = vec![0.0];
    let mut lines = vec![line(0.0)];
    for c in (STRIP..len).step_by(STRIP as usize).chain([len]) {
        let (c0, c1) = (*cuts.last().unwrap_or(&0.0), c as f64);
        let end = line(c1);
        let long = (reach(end.0) - reach(lines[lines.len() - 1].0)).abs();
        let n = (long / STEP).ceil().clamp(1.0, 256.0) as usize;
        for k in 1..n {
            let ck = c0 + (c1 - c0) * k as f64 / n as f64;
            cuts.push(ck);
            lines.push(line(ck));
        }
        cuts.push(c1);
        lines.push(end);
    }
    let mut out = Vec::new();
    for k in 0..cuts.len() - 1 {
        let ((a0, l0, h0), (a1, l1, h1)) = (lines[k], lines[k + 1]);
        let (l, h) = ((l0 + l1) / 2.0, (h0 + h1) / 2.0);
        let (x0, y0, x1, y1) = if along_y {
            (l, a0, h, a1)
        } else {
            (a0, l, a1, h)
        };
        let p0 = phys(geo.loc + Point::from((x0, y0)));
        let p1 = phys(geo.loc + Point::from((x1, y1)));
        let (px0, py0) = (p0.x.round() as i32, p0.y.round() as i32);
        let (px1, py1) = (p1.x.round() as i32, p1.y.round() as i32);
        if px1 <= px0 || py1 <= py0 {
            continue;
        }
        let dst = Rectangle::new(Point::from((px0, py0)), Size::from((px1 - px0, py1 - py0)));
        let (c0, c1) = (cuts[k], cuts[k + 1]);
        let src = if along_y {
            Rectangle::new(Point::from((0.0, c0)), Size::from((tex.w as f64, c1 - c0)))
        } else {
            Rectangle::new(Point::from((c0, 0.0)), Size::from((c1 - c0, tex.h as f64)))
        };
        out.push((src, dst));
    }
    out
}

/// A window's lamp between frames: its element id, the commit, the
/// offscreen texture.
pub struct Kept {
    pub window: Window,
    id: Id,
    commit: CommitCounter,
    texture: Option<GlesTexture>,
}

/// The kept state of the windows in a lamp (`wm::fx::Fx::lamps`).
pub type Lamps = RefCell<Vec<Kept>>;

/// `elements` (top first, output physical) drawn into a texture over
/// `bbox`, reusing `old` when its size still fits.
fn offscreen(
    renderer: &mut GlesRenderer,
    elements: &[CaelumElement<GlesRenderer>],
    bbox: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    old: Option<GlesTexture>,
) -> Result<GlesTexture, GlesError> {
    let size = Size::<i32, Buffer>::from((bbox.size.w, bbox.size.h));
    let mut tex = match old {
        Some(t) if t.size() == size => t,
        _ => renderer.create_buffer(Fourcc::Abgr8888, size)?,
    };
    {
        let full = Rectangle::from_size(bbox.size);
        let mut fb = renderer.bind(&mut tex)?;
        let mut frame = renderer.render(&mut fb, bbox.size, Transform::Normal)?;
        frame.clear(Color32F::TRANSPARENT, &[full])?;
        let moved: Vec<_> = elements
            .iter()
            .map(|e| {
                RelocateRenderElement::from_element(
                    e,
                    Point::from((-bbox.loc.x, -bbox.loc.y)),
                    Relocate::Relative,
                )
            })
            .collect();
        draw_render_elements::<GlesRenderer, _, _>(&mut frame, scale, &moved, &[full])?;
        let _ = frame.finish()?;
    }
    Ok(tex)
}

/// Replaces the window's elements `out[start..]` (its frame `frame`,
/// global logical, on the output at `out_geo`) by the lamp at `progress`:
/// drawn offscreen, then bent towards the point the pointer at `pointer`
/// gives. On a failure the window is drawn as it is.
#[allow(clippy::too_many_arguments)]
pub fn push(
    renderer: &mut GlesRenderer,
    lamps: &Lamps,
    w: &Window,
    frame: Rectangle<f64, Logical>,
    pointer: Point<f64, Logical>,
    progress: f64,
    start: usize,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    if progress <= 0.0 || start >= out.len() {
        return;
    }
    let Some(bbox) = out[start..]
        .iter()
        .map(|e| e.geometry(scale))
        .reduce(|a, b| a.merge(b))
        .filter(|b| b.size.w > 0 && b.size.h > 0)
    else {
        return;
    };
    let mut lamps = lamps.borrow_mut();
    let at = match lamps.iter().position(|k| k.window == *w) {
        Some(i) => i,
        None => {
            lamps.push(Kept {
                window: w.clone(),
                id: Id::new(),
                commit: CommitCounter::default(),
                texture: None,
            });
            lamps.len() - 1
        }
    };
    let kept = &mut lamps[at];
    let texture = match offscreen(renderer, &out[start..], bbox, scale, kept.texture.take()) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("magic lamp: {e}");
            return;
        }
    };
    kept.texture = Some(texture.clone());
    kept.commit.increment();
    // KWin bends the frame's whole-pixel rectangle towards the pointer's
    // whole pixel.
    let geo = frame.to_i32_round::<i32>();
    let pt = Point::<i32, Logical>::from((pointer.x.floor() as i32, pointer.y.floor() as i32));
    let (side, icon) = toward(geo, pt);
    let o = out_geo.loc.to_f64();
    let phys = |p: Point<f64, Logical>| (p - o).to_physical(scale);
    let origin = phys(geo.loc.to_f64());
    let area = Rectangle::new(
        Point::from((
            (bbox.loc.x as f64 - origin.x) / scale.x,
            (bbox.loc.y as f64 - origin.y) / scale.y,
        )),
        Size::from((bbox.size.w as f64 / scale.x, bbox.size.h as f64 / scale.y)),
    );
    let tex = Size::<i32, Buffer>::from((bbox.size.w, bbox.size.h));
    let strips = strips(geo.to_f64(), icon.to_f64(), side, progress, area, tex, phys);
    out.truncate(start);
    let Some(geometry) = strips.iter().map(|(_, d)| *d).reduce(|a, b| a.merge(b)) else {
        return;
    };
    out.push(super::fx::lamped(Lamped {
        id: kept.id.clone(),
        commit: kept.commit,
        texture,
        strips,
        geometry,
    }));
}

/// The bent window: strips of its offscreen texture.
pub struct Lamped {
    id: Id,
    commit: CommitCounter,
    texture: GlesTexture,
    strips: Vec<(Rectangle<f64, Buffer>, Rectangle<i32, Physical>)>,
    geometry: Rectangle<i32, Physical>,
}

impl Element for Lamped {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.texture.size()).to_f64()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for Lamped {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        let shift = dst.loc - self.geometry.loc;
        for (src, to) in &self.strips {
            let to = Rectangle::new(to.loc + shift, to.size);
            // The damage is relative to `dst`; each strip takes its part,
            // relative to itself.
            let part: Vec<_> = damage
                .iter()
                .filter_map(|d| Rectangle::new(d.loc + dst.loc, d.size).intersection(to))
                .map(|d| Rectangle::new(d.loc - to.loc, d.size))
                .collect();
            if part.is_empty() {
                continue;
            }
            frame.render_texture_from_to(
                &self.texture,
                *src,
                to,
                &part,
                &[],
                Transform::Normal,
                1.0,
                None,
                &[],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn point_comes_from_the_pointer() {
        let geo = r(100, 100, 400, 300);
        // Below, as from a bottom panel.
        assert_eq!(
            toward(geo, (300, 1000).into()),
            (Side::Bottom, r(300, 1000, 0, 0))
        );
        assert_eq!(toward(geo, (300, 50).into()), (Side::Top, r(300, 50, 0, 0)));
        assert_eq!(
            toward(geo, (50, 200).into()),
            (Side::Left, r(50, 200, 0, 0))
        );
        assert_eq!(
            toward(geo, (900, 200).into()),
            (Side::Right, r(900, 200, 0, 0))
        );
        // Over the window: onto the nearest edge.
        assert_eq!(
            toward(geo, (110, 250).into()),
            (Side::Left, r(100, 250, 0, 0))
        );
        assert_eq!(
            toward(geo, (300, 390).into()),
            (Side::Bottom, r(300, 400, 0, 0))
        );
        assert_eq!(
            toward(geo, (495, 250).into()),
            (Side::Right, r(500, 250, 0, 0))
        );
    }

    #[test]
    fn nothing_bends_at_the_start() {
        let geo = Rectangle::<f64, Logical>::new((100.0, 100.0).into(), (400.0, 300.0).into());
        // Each side with a point on that side, as KWin picks them.
        for (side, x, y) in [
            (Side::Top, 300.0, 50.0),
            (Side::Bottom, 300.0, 1000.0),
            (Side::Left, 50.0, 200.0),
            (Side::Right, 900.0, 200.0),
        ] {
            let icon = Rectangle::new((x, y).into(), (0.0, 0.0).into());
            for u in [0.0, 37.0, 150.0, 300.0] {
                let (a, l, h) = bend(geo, icon, side, 0.0, u, -10.0, 410.0);
                assert!(
                    (a - u).abs() < 1e-9 && (l + 10.0).abs() < 1e-9 && (h - 410.0).abs() < 1e-9,
                    "{side:?} {u}"
                );
            }
        }
    }

    #[test]
    fn everything_reaches_the_point_at_the_end() {
        let geo = Rectangle::<f64, Logical>::new((100.0, 100.0).into(), (400.0, 300.0).into());
        let icon = Rectangle::new((300.0, 1000.0).into(), (0.0, 0.0).into());
        for u in [0.0, 120.0, 300.0] {
            let (a, l, h) = bend(geo, icon, Side::Bottom, 1.0, u, 0.0, 400.0);
            // At the point, frame-local (300 − 100, 1000 − 100).
            assert!(
                (a - 900.0).abs() < 1e-9 && (l - 200.0).abs() < 1e-9 && (h - 200.0).abs() < 1e-9
            );
        }
        // Midway the far end is further on than the near one.
        let (near, _, _) = bend(geo, icon, Side::Bottom, 0.5, 0.0, 0.0, 400.0);
        let (far, _, _) = bend(geo, icon, Side::Bottom, 0.5, 300.0, 0.0, 400.0);
        assert!(far - 300.0 > near);
    }

    #[test]
    fn stretched_strips_are_cut_finer() {
        let geo = Rectangle::<f64, Logical>::new((0.0, 0.0).into(), (40.0, 30.0).into());
        let icon = Rectangle::new((20.0, 600.0).into(), (0.0, 0.0).into());
        let area = Rectangle::new((0.0, 0.0).into(), (40.0, 30.0).into());
        let s = strips(geo, icon, Side::Bottom, 0.6, area, (40, 30).into(), |p| {
            (p.x, p.y).into()
        });
        assert!(s.len() > 15);
        // Edge to edge, none longer than STEP (and rounding), down to the
        // bottom row.
        for w in s.windows(2) {
            assert!(w[0].1.loc.y + w[0].1.size.h <= w[1].1.loc.y);
            assert!(w[0].1.size.h <= STEP as i32 + 1);
        }
        let last = s.last().unwrap();
        assert!((last.0.loc.y + last.0.size.h - 30.0).abs() < 1e-9);
    }

    #[test]
    fn strips_tile_the_window_unbent() {
        let geo = Rectangle::<f64, Logical>::new((0.0, 0.0).into(), (40.0, 30.0).into());
        let icon = Rectangle::new((20.0, 100.0).into(), (0.0, 0.0).into());
        let area = Rectangle::new((0.0, 0.0).into(), (40.0, 30.0).into());
        let s = strips(geo, icon, Side::Bottom, 0.0, area, (40, 30).into(), |p| {
            (p.x, p.y).into()
        });
        assert_eq!(s.len(), 15);
        // Each strip's rows go where they were, edge to edge.
        let mut y = 0;
        for (src, dst) in &s {
            assert_eq!(src.loc.y as i32, y);
            assert_eq!((dst.loc.x, dst.loc.y, dst.size.w), (0, y, 40));
            y += dst.size.h;
        }
        assert_eq!(y, 30);
    }
}
