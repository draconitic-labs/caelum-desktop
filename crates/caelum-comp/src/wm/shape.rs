//! Shaped X11 windows (the SHAPE extension's bounding shape): Xwayland
//! gives the compositor only the input shape, so a round Wine skin or a
//! Java `setShape` splash would show its buffer's black outside the shape.
//! KWin clips the window to it (`m_shapeRegion`) and hit-tests with it.
//! [`Shaped`] draws only the damage inside the shape; [`contains`] is the
//! hit test.

use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{ImportAll, Renderer, Texture};
use smithay::desktop::Window;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};

/// An X11 window's bounding shape in physical pixels relative to its
/// surface at `scale`, or `None` when it is not shaped.
pub fn rects(w: &Window, scale: Scale<f64>) -> Option<Vec<Rectangle<i32, Physical>>> {
    let shape = w.x11_surface()?.bounding_shape()?;
    Some(
        shape
            .into_iter()
            .map(|r| r.to_f64().to_physical(scale).to_i32_round())
            .collect(),
    )
}

/// Whether `p`, relative to the window's surface, is inside its bounding
/// shape (always, unshaped).
pub fn contains(w: &Window, p: Point<f64, Logical>) -> bool {
    match w.x11_surface().and_then(|x| x.bounding_shape()) {
        Some(shape) => shape.iter().any(|r| r.to_f64().contains(p)),
        None => true,
    }
}

/// A client surface element drawn only inside its window's bounding shape.
pub struct Shaped<R: Renderer> {
    inner: WaylandSurfaceRenderElement<R>,
    /// The shape relative to the element's geometry when made.
    rects: Vec<Rectangle<i32, Physical>>,
    size: Size<i32, Physical>,
}

impl<R: Renderer + ImportAll> Shaped<R>
where
    R::TextureId: Texture + 'static,
{
    /// `rects` relative to the window surface's origin, which the element
    /// (the window's own surface) starts at.
    pub fn new(
        inner: WaylandSurfaceRenderElement<R>,
        rects: Vec<Rectangle<i32, Physical>>,
        scale: Scale<f64>,
    ) -> Self {
        let size = inner.geometry(scale).size;
        Shaped { inner, rects, size }
    }

    /// The shape where the element is drawn at `dst`, relative to `dst`.
    fn in_dst(&self, dst: Rectangle<i32, Physical>) -> Vec<Rectangle<i32, Physical>> {
        if dst.size == self.size {
            return self.rects.clone();
        }
        let sx = dst.size.w as f64 / self.size.w.max(1) as f64;
        let sy = dst.size.h as f64 / self.size.h.max(1) as f64;
        self.rects
            .iter()
            .map(|r| {
                Rectangle::from_extremities(
                    (
                        (r.loc.x as f64 * sx).round() as i32,
                        (r.loc.y as f64 * sy).round() as i32,
                    ),
                    (
                        ((r.loc.x + r.size.w) as f64 * sx).round() as i32,
                        ((r.loc.y + r.size.h) as f64 * sy).round() as i32,
                    ),
                )
            })
            .collect()
    }
}

/// The parts of `regions` inside `shape`.
fn inside(
    regions: impl IntoIterator<Item = Rectangle<i32, Physical>>,
    shape: &[Rectangle<i32, Physical>],
) -> Vec<Rectangle<i32, Physical>> {
    regions
        .into_iter()
        .flat_map(|d| shape.iter().filter_map(move |r| d.intersection(*r)))
        .collect()
}

impl<R: Renderer + ImportAll> Element for Shaped<R>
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

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        inside(self.inner.damage_since(scale, commit), &self.rects)
            .into_iter()
            .collect()
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        inside(self.inner.opaque_regions(scale), &self.rects)
            .into_iter()
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R: Renderer + ImportAll> RenderElement<R> for Shaped<R>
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
        let shape = self.in_dst(dst);
        let damage = inside(damage.iter().copied(), &shape);
        if damage.is_empty() {
            return Ok(());
        }
        let opaque = inside(opaque_regions.iter().copied(), &shape);
        self.inner.draw(frame, src, dst, &damage, &opaque)
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        // Never scanned out directly: a plane would show the whole buffer.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_keeps_only_the_shape() {
        let shape = [
            Rectangle::<i32, Physical>::new((10, 0).into(), (20, 10).into()),
            Rectangle::new((0, 10).into(), (40, 10).into()),
        ];
        let damage = [Rectangle::new((0, 0).into(), (40, 20).into())];
        let got = inside(damage, &shape);
        assert_eq!(got, shape.to_vec());
        // Damage outside the shape draws nothing.
        assert!(inside([Rectangle::new((0, 0).into(), (10, 10).into())], &shape).is_empty());
    }
}
