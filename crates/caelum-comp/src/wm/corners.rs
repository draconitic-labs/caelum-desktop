//! Rounded bottom corners for windows whose client draws none: KWin clips
//! the window item to the decoration's border radius, which Breeze sets
//! on the bottom corners of a window that is not tiled and has no borders, and on the top ones too when it
//! hides the title bar (its shadow style).
//!
//! The clip covers every surface of the window, subsurfaces included, and
//! the whole frame box, not only its corners: KWin pushes the window
//! container's box (the frame geometry) on its corner stack and every
//! surface item under it draws with the rounded-corner shader
//! (`itemrenderer_opengl.cpp`), so a subsurface past the frame is cut at
//! the frame's edge. Popups are windows of their own and stay whole.
//!
//! The coverage of a pixel is KWin's (`opengl/sdf.glsl`, `base.frag`):
//! `1 - clamp(0.5 + f / fwidth(f), 0, 1)`, `f` the rounded box's signed
//! distance at the pixel's centre, `fwidth` taken from the distance's
//! gradient. Only the corner squares draw differently: covered
//! pixels as they are, partly covered ones one by one with the coverage as
//! alpha, uncovered ones not at all. The rest of the surface draws as
//! before, its opaque fast path intact.

use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, WaylandSurfaceTexture,
};
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{Color32F, Frame, ImportAll, Renderer, Texture};
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform};

/// A client surface element clipped to the window frame's rounded bottom
/// corners.
pub struct Rounded<R: Renderer> {
    inner: WaylandSurfaceRenderElement<R>,
    clip: Clip,
}

/// Where an element's rounded box lies: the element's geometry when made,
/// the frame (the rounded box) in the same coordinates, the bottom
/// corners' radius in the same pixels, and whether the top corners have
/// it too. Effects and thumbnails carry one too (`wm::fx`, `wm::thumb`),
/// so the corners stay clipped however the element is moved, scaled or
/// faded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub geo: Rectangle<i32, Physical>,
    pub frame: Rectangle<i32, Physical>,
    pub radius: i32,
    pub top: bool,
}

/// One part of a clipped draw ([`Clip::draw`]), relative to `dst`.
pub enum Part<'a> {
    /// Pixels away from the arcs: drawn as they are, with the element's
    /// opaque regions.
    Plain(&'a [Rectangle<i32, Physical>]),
    /// Pixels inside the arcs: drawn as they are.
    Covered(&'a [Rectangle<i32, Physical>]),
    /// One pixel an arc crosses: drawn with the element's alpha times the
    /// coverage.
    Partial(Rectangle<i32, Physical>, f32),
}

/// [`Clip::drawn`].
struct Drawn {
    frame: (f64, f64, f64, f64),
    radius: f64,
    inside: Rectangle<i32, Physical>,
    squares: Vec<Rectangle<i32, Physical>>,
}

impl Clip {
    /// The frame relative to the element's own geometry.
    pub fn frame_local(&self) -> Rectangle<i32, Physical> {
        Rectangle::new(self.frame.loc - self.geo.loc, self.frame.size)
    }

    /// The frame and radius where the element is drawn at `dst`, relative
    /// to `dst` (a rescaled element is drawn at a scaled `dst`).
    pub fn in_dst(&self, dst: Rectangle<i32, Physical>) -> ((f64, f64, f64, f64), f64) {
        let sx = dst.size.w as f64 / self.geo.size.w.max(1) as f64;
        let sy = dst.size.h as f64 / self.geo.size.h.max(1) as f64;
        let b = (
            (self.frame.loc.x - self.geo.loc.x) as f64 * sx,
            (self.frame.loc.y - self.geo.loc.y) as f64 * sy,
            self.frame.size.w as f64 * sx,
            self.frame.size.h as f64 * sy,
        );
        // KWin rounds the scaled radius.
        (b, (self.radius as f64 * sx).round())
    }

    /// How the element draws at `dst`, all relative to `dst`: the scaled
    /// frame and radius, the whole pixels the frame takes, and the squares
    /// around its rounded corners, covering every pixel the arcs touch
    /// (none when no radius is left).
    fn drawn(&self, dst: Rectangle<i32, Physical>) -> Drawn {
        let (b, r) = self.in_dst(dst);
        let inside = Rectangle::<i32, Physical>::from_extremities(
            (b.0.round() as i32, b.1.round() as i32),
            ((b.0 + b.2).round() as i32, (b.1 + b.3).round() as i32),
        );
        let mut squares = Vec::new();
        if r as i32 > 0 {
            let bottom = (b.1 + b.3).ceil() as i32;
            let top = (b.1 + b.3 - r).floor() as i32;
            let left = b.0.floor() as i32;
            let right = (b.0 + b.2).ceil() as i32;
            let w = (b.0 + r).ceil() as i32 - left;
            squares.push(Rectangle::new((left, top).into(), (w, bottom - top).into()));
            squares.push(Rectangle::new((right - w, top).into(), (w, bottom - top).into()));
            if self.top {
                // Stopping where the bottom squares start, so no pixel draws
                // twice on a frame shorter than two radii (the coverage takes
                // each pixel's own corner).
                let y0 = b.1.floor() as i32;
                let y1 = ((b.1 + r).ceil() as i32).min(top).max(y0);
                squares.push(Rectangle::new((left, y0).into(), (w, y1 - y0).into()));
                squares.push(Rectangle::new((right - w, y0).into(), (w, y1 - y0).into()));
            }
            // Pixels outside `dst` are not the element's (Smithay would clamp
            // them onto its edge).
            let own = Rectangle::from_size(dst.size);
            for s in &mut squares {
                *s = s.intersection(own).unwrap_or_default();
            }
        }
        Drawn { frame: b, radius: r, inside, squares }
    }

    /// The opaque regions `opaque` of the element drawn at `dst` (relative
    /// to it) inside the frame, less the corner squares (KWin's
    /// `BorderRadius::clip`).
    pub fn opaque(
        &self,
        dst: Rectangle<i32, Physical>,
        opaque: OpaqueRegions<i32, Physical>,
    ) -> OpaqueRegions<i32, Physical> {
        let d = self.drawn(dst);
        let inside = opaque.into_iter().filter_map(|o| o.intersection(d.inside));
        Rectangle::subtract_rects_many(inside, d.squares)
            .into_iter()
            .collect()
    }

    /// Draws `damage` of the element at `dst` through `draw`: nothing
    /// outside the frame box (KWin's coverage there is 0; its box is whole
    /// pixels, so the edges need no blending), the corner squares pixel by
    /// pixel with KWin's coverage, the rest as it is. False, having drawn
    /// nothing, when no radius is left at `dst` and the damage lies inside
    /// the frame: the caller draws it as it is.
    pub fn draw<E>(
        &self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        mut draw: impl FnMut(Part<'_>) -> Result<(), E>,
    ) -> Result<bool, E> {
        let Drawn { frame: b, radius: r, inside: fr, squares: sq } = self.drawn(dst);
        let inside: Vec<_> = damage.iter().filter_map(|d| d.intersection(fr)).collect();
        if sq.is_empty() {
            if inside.len() == damage.len() && inside.iter().zip(damage).all(|(a, b)| a == b) {
                return Ok(false);
            }
            if !inside.is_empty() {
                draw(Part::Plain(&inside))?;
            }
            return Ok(true);
        }
        let damage = &inside[..];
        let plain = Rectangle::subtract_rects_many(damage.iter().copied(), sq.iter().copied());
        if !plain.is_empty() {
            draw(Part::Plain(&plain))?;
        }
        let mut covered = Vec::new();
        for s in sq {
            // Damaged pixels of the square, each once.
            let size = (s.size.w.max(0) as usize, s.size.h.max(0) as usize);
            let mut hit = vec![false; size.0 * size.1];
            for d in damage {
                if let Some(i) = d.intersection(s) {
                    for y in i.loc.y..i.loc.y + i.size.h {
                        for x in i.loc.x..i.loc.x + i.size.w {
                            hit[(y - s.loc.y) as usize * size.0 + (x - s.loc.x) as usize] = true;
                        }
                    }
                }
            }
            for y in 0..size.1 {
                let py = s.loc.y + y as i32;
                let mut run: Option<i32> = None;
                for x in 0..=size.0 {
                    let px = s.loc.x + x as i32;
                    let c = if x < size.0 && hit[y * size.0 + x] {
                        coverage(px as f64 + 0.5, py as f64 + 0.5, b, r, self.top)
                    } else {
                        0.0
                    };
                    if c >= 1.0 {
                        run.get_or_insert(px);
                        continue;
                    }
                    if let Some(x0) = run.take() {
                        covered.push(Rectangle::new((x0, py).into(), (px - x0, 1).into()));
                    }
                    if c > 0.0 {
                        let pixel = Rectangle::new((px, py).into(), Size::from((1, 1)));
                        draw(Part::Partial(pixel, c as f32))?;
                    }
                }
            }
        }
        if !covered.is_empty() {
            draw(Part::Covered(&covered))?;
        }
        Ok(true)
    }
}

/// The corner squares of `frame` with radius `r`: the bottom two, then
/// the top two if `top`.
fn squares(frame: Rectangle<i32, Physical>, r: i32, top: bool) -> Vec<Rectangle<i32, Physical>> {
    let mut ys = vec![frame.loc.y + frame.size.h - r];
    if top {
        ys.push(frame.loc.y);
    }
    ys.into_iter()
        .flat_map(|y| {
            [
                Rectangle::new((frame.loc.x, y).into(), (r, r).into()),
                Rectangle::new((frame.loc.x + frame.size.w - r, y).into(), (r, r).into()),
            ]
        })
        .collect()
}

/// How a surface of a window with a rounded frame draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Wholly inside the frame, clear of the corners: as it is.
    Plain,
    /// Reaching a corner or past the frame's edge: through a [`Clip`].
    Rounded,
    /// Wholly outside the frame: not drawn.
    Hidden,
}

/// How a surface element at `geo` draws in `frame` with bottom radius `r`,
/// on the top corners too if `top` (no radius, no clip, as in KWin).
pub fn cut(geo: Rectangle<i32, Physical>, frame: Rectangle<i32, Physical>, r: i32, top: bool) -> Cut {
    if r <= 0 {
        Cut::Plain
    } else if !frame.overlaps(geo) {
        Cut::Hidden
    } else if !frame.contains_rect(geo) || squares(frame, r, top).iter().any(|s| s.overlaps(geo)) {
        Cut::Rounded
    } else {
        Cut::Plain
    }
}

/// Whether an element at `geo` needs a [`Clip`] in `frame` with radius
/// `r` (on the top corners too if `top`): it reaches a rounded corner or
/// lies past the frame (a subsurface; one wholly outside draws nothing
/// through its clip).
pub fn meets_corners(
    geo: Rectangle<i32, Physical>,
    frame: Rectangle<i32, Physical>,
    r: i32,
    top: bool,
) -> bool {
    cut(geo, frame, r, top) != Cut::Plain
}

/// KWin's coverage at `(x, y)` for the box `(x0, y0, w, h)` with radius
/// `r` on the bottom corners, and on the top ones if `top`.
fn coverage(x: f64, y: f64, b: (f64, f64, f64, f64), r: f64, top: bool) -> f64 {
    let (ex, ey) = (b.2 / 2.0, b.3 / 2.0);
    let (px, py) = (x - (b.0 + ex), y - (b.1 + ey));
    // `sdfRoundedBox`: y grows downwards, so the bottom corners are p.y ≥ 0.
    let rad = if py < 0.0 && !top { 0.0 } else { r };
    let (qx, qy) = (px.abs() - ex + rad, py.abs() - ey + rad);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let f = qx.max(qy).min(0.0) + outside - rad;
    // |∂f/∂x| + |∂f/∂y|: along the arc the gradient is q / |q|; elsewhere
    // an axis.
    let df = if qx > 0.0 && qy > 0.0 { (qx + qy) / outside } else { 1.0 };
    1.0 - (0.5 + f / df).clamp(0.0, 1.0)
}

impl<R: Renderer + ImportAll> Rounded<R>
where
    R::TextureId: Texture + 'static,
{
    /// `inner` at `geo` (its geometry at the output's scale), clipped to
    /// `frame` with bottom radius `radius` (on the top corners too if
    /// `top`), all in the output's pixels.
    pub fn new(
        inner: WaylandSurfaceRenderElement<R>,
        geo: Rectangle<i32, Physical>,
        frame: Rectangle<i32, Physical>,
        radius: i32,
        top: bool,
    ) -> Self {
        Rounded {
            inner,
            clip: Clip { geo, frame, radius, top },
        }
    }

    /// A single-pixel surface's colour times the element's alpha: what its
    /// pixels are filled with. `None` for a texture.
    pub fn solid_color(&self) -> Option<Color32F> {
        match self.inner.texture() {
            WaylandSurfaceTexture::SolidColor(c) => Some(*c * self.inner.alpha()),
            WaylandSurfaceTexture::Texture(_) => None,
        }
    }

    /// Draws `damage` at `dst` as a solid fill of `color`, clipped: the
    /// fill of a single-pixel surface ([`Self::solid_color`]), or that fill
    /// converted for the output (`color::Managed`).
    pub fn draw_solid(
        &self,
        frame: &mut R::Frame<'_, '_>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), R::Error> {
        let clipped = self.clip.draw(dst, damage, |part| match part {
            Part::Plain(px) | Part::Covered(px) => frame.draw_solid(dst, px, color),
            Part::Partial(px, c) => frame.draw_solid(dst, &[px], color * c),
        })?;
        if !clipped {
            frame.draw_solid(dst, damage, color)?;
        }
        Ok(())
    }
}

impl<R: Renderer + ImportAll> Element for Rounded<R>
where
    R::TextureId: Texture + 'static,
{
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    /// The client's damage inside the frame: nothing outside it draws.
    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        let frame = self.clip.frame_local();
        self.inner
            .damage_since(scale, commit)
            .into_iter()
            .filter_map(|d| d.intersection(frame))
            .collect()
    }

    /// The client's opaque region inside the frame less the corner squares
    /// (KWin's `BorderRadius::clip`).
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.clip.opaque(self.geometry(scale), self.inner.opaque_regions(scale))
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R: Renderer + ImportAll> RenderElement<R> for Rounded<R>
where
    R::TextureId: Texture + 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        let texture = match self.inner.texture() {
            WaylandSurfaceTexture::Texture(t) => t,
            WaylandSurfaceTexture::SolidColor(c) => {
                return self.draw_solid(frame, dst, damage, *c * self.inner.alpha());
            }
        };
        let alpha = self.inner.alpha();
        let transform = self.inner.transform();
        let clipped = self.clip.draw(dst, damage, |part| match part {
            Part::Plain(px) => self.inner.draw(frame, src, dst, px, opaque_regions),
            Part::Covered(px) => self.inner.draw(frame, src, dst, px, &[]),
            // The pixel with the element's alpha times the coverage.
            Part::Partial(px, c) => {
                frame.render_texture_from_to(texture, src, dst, &[px], &[], transform, alpha * c)
            }
        })?;
        if !clipped {
            self.inner.draw(frame, src, dst, damage, opaque_regions)?;
        }
        Ok(())
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        // Never scanned out directly: a plane would show the corners.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_is_kwins() {
        let b = (0.0, 0.0, 100.0, 50.0);
        // Inside, away from the corners: covered; outside: not.
        assert_eq!(coverage(50.5, 25.5, b, 5.0, false), 1.0);
        assert_eq!(coverage(-0.5, 25.5, b, 5.0, false), 0.0);
        // Top corners stay square.
        assert_eq!(coverage(0.5, 0.5, b, 5.0, false), 1.0);
        // The bottom-left corner pixel is cut, the one on the diagonal at
        // the arc partly covered, the arc's inside covered.
        assert_eq!(coverage(0.5, 49.5, b, 5.0, false), 0.0);
        let mid = 5.0 - 5.0 / 2f64.sqrt();
        let c = coverage(mid, 50.0 - mid, b, 5.0, false);
        assert!((c - 0.5).abs() < 1e-9, "{c}");
        assert_eq!(coverage(4.5, 45.5, b, 5.0, false), 1.0);
        // Symmetric on the right.
        assert_eq!(
            coverage(1.5, 48.5, b, 5.0, false),
            coverage(100.0 - 1.5, 48.5, b, 5.0, false)
        );
    }

    #[test]
    fn squares_sit_at_the_bottom() {
        let f = Rectangle::<i32, Physical>::new((10, 20).into(), (100, 50).into());
        let sq = squares(f, 5, false);
        assert_eq!(sq[0], Rectangle::new((10, 65).into(), (5, 5).into()));
        assert_eq!(sq[1], Rectangle::new((105, 65).into(), (5, 5).into()));
        assert_eq!(sq.len(), 2);
        let at = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        assert_eq!(cut(at(10, 30, 100, 40), f, 5, false), Cut::Rounded);
        assert_eq!(cut(at(20, 30, 80, 30), f, 5, false), Cut::Plain);
        // With the top corners rounded, a surface reaching them is cut too.
        let sq = squares(f, 5, true);
        assert_eq!(sq[2], Rectangle::new((10, 20).into(), (5, 5).into()));
        assert_eq!(sq[3], Rectangle::new((105, 20).into(), (5, 5).into()));
        assert_eq!(cut(at(10, 20, 100, 40), f, 5, false), Cut::Plain);
        assert_eq!(cut(at(10, 20, 100, 40), f, 5, true), Cut::Rounded);
    }

    #[test]
    fn top_corners_round_with_top() {
        let b = (0.0, 0.0, 100.0, 50.0);
        // The top-left corner pixel is cut, the arc's inside covered, and
        // the top corners mirror the bottom ones.
        assert_eq!(coverage(0.5, 0.5, b, 5.0, true), 0.0);
        assert_eq!(coverage(4.5, 4.5, b, 5.0, true), 1.0);
        for (x, y) in [(1.5, 1.5), (0.5, 3.5), (2.5, 0.5)] {
            assert_eq!(coverage(x, y, b, 5.0, true), coverage(x, 50.0 - y, b, 5.0, true));
            assert_eq!(coverage(x, y, b, 5.0, true), coverage(100.0 - x, y, b, 5.0, true));
        }
        // A clipped draw leaves the top corner pixels out.
        let at = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        let f = at(0, 0, 100, 50);
        let c = Clip { geo: f, frame: f, radius: 5, top: true };
        let (handled, px) = drawn(&c, f, &[f]);
        assert!(handled);
        let hits = |x: i32, y: i32| px.iter().any(|r| r.contains((x, y)));
        assert!(!hits(0, 0) && !hits(99, 0) && !hits(0, 49) && !hits(99, 49));
        assert!(hits(50, 0) && hits(0, 25) && hits(4, 4));
    }

    #[test]
    fn subsurfaces_cut_at_the_frame() {
        let f = Rectangle::<i32, Physical>::new((10, 20).into(), (100, 50).into());
        let at = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        // Past the right edge, clear of the corners: cut.
        assert_eq!(cut(at(90, 30, 40, 10), f, 5, false), Cut::Rounded);
        // Above the frame: cut.
        assert_eq!(cut(at(30, 0, 20, 30), f, 5, false), Cut::Rounded);
        // Wholly outside, or only touching the edge: not drawn.
        assert_eq!(cut(at(110, 30, 40, 10), f, 5, false), Cut::Hidden);
        assert_eq!(cut(at(200, 200, 10, 10), f, 5, false), Cut::Hidden);
        // No radius (maximized, tiled, no title bar): no clip at all.
        assert_eq!(cut(at(200, 200, 10, 10), f, 0, false), Cut::Plain);
        assert_eq!(cut(at(90, 30, 40, 10), f, 0, false), Cut::Plain);
    }

    /// Every pixel a clipped draw touches, per part kind.
    fn drawn(
        c: &Clip,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
    ) -> (bool, Vec<Rectangle<i32, Physical>>) {
        let mut px = Vec::new();
        let r: Result<bool, ()> = c.draw(dst, damage, |part| {
            match part {
                Part::Plain(r) | Part::Covered(r) => px.extend_from_slice(r),
                Part::Partial(r, _) => px.push(r),
            }
            Ok(())
        });
        (r.unwrap(), px)
    }

    #[test]
    fn clipped_draws_stay_in_the_frame() {
        let at = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        // A subsurface 100 wide whose frame ends 60 px in, at output (0, 0).
        let geo = at(0, 0, 100, 50);
        let dst = at(0, 0, 100, 50);
        let frame = at(0, 0, 60, 50);
        let all = [at(0, 0, 100, 50)];
        for radius in [5, 0] {
            let c = Clip { geo, frame, radius, top: false };
            let (handled, px) = drawn(&c, dst, &all);
            assert!(handled, "radius {radius}");
            assert!(px.iter().all(|r| r.loc.x + r.size.w <= 60), "radius {radius}: {px:?}");
            assert!(!px.is_empty());
        }
        // Inside the frame with no radius left: the caller draws as it is.
        let c = Clip { geo, frame: at(0, 0, 100, 50), radius: 0, top: false };
        assert_eq!(drawn(&c, dst, &all), (false, Vec::new()));
        // Damage wholly past the frame: nothing drawn.
        let c = Clip { geo, frame, radius: 5, top: false };
        assert_eq!(drawn(&c, dst, &[at(70, 0, 30, 50)]), (true, Vec::new()));
        // The opaque region stops at the frame too.
        let opaque = c.opaque(dst, vec![at(0, 0, 100, 50)].into_iter().collect());
        assert!(opaque.iter().all(|r| r.loc.x + r.size.w <= 60));
    }

    /// A pixel claimed opaque is one the draw fills whole, however the
    /// window is scaled. Claiming a rounded corner's pixel left what an
    /// older frame had there showing through it in the overview.
    #[test]
    fn opaque_pixels_are_drawn_whole() {
        let at = |x, y, w, h| Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into());
        // A window's surface under its title bar, and the same without one.
        for (geo, frame, top) in [
            (at(0, 28, 90, 60), at(0, 0, 90, 88), false),
            (at(0, 0, 90, 60), at(0, 0, 90, 60), true),
        ] {
            for step in 10..=150 {
                let k = step as f64 / 100.0;
                let size = |n: i32| (n as f64 * k).round() as i32;
                let dst = at(7, 9, size(geo.size.w), size(geo.size.h));
                let all = at(0, 0, dst.size.w, dst.size.h);
                let c = Clip { geo, frame, radius: 5, top };
                let mut whole = Vec::new();
                let handled: Result<bool, ()> = c.draw(dst, &[all], |part| {
                    if let Part::Plain(r) | Part::Covered(r) = part {
                        whole.extend_from_slice(r);
                    }
                    Ok(())
                });
                if !handled.unwrap() {
                    whole.push(all);
                }
                let opaque = c.opaque(dst, vec![all].into_iter().collect());
                assert!(!opaque.is_empty(), "scale {k}");
                let claimed = Rectangle::subtract_rects_many(opaque.iter().copied(), whole);
                assert!(claimed.is_empty(), "scale {k}: {claimed:?}");
            }
        }
    }
}
