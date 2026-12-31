//! Overscan (the Display page's, KWin's `overscan`). A TV that cuts off the edges of
//! its picture gets the picture drawn smaller by the configured percentage,
//! centred, with black around it. KWin can only ask the driver (the
//! connector's `underscan` properties, which few drivers have); here every
//! element of the frame is scaled about the centre, so it works on any
//! output, at no cost when it is 0. An element is boxed into the wrapper
//! first, so those already scaled (zoom, the overview's thumbnails) scale
//! once more, as one picture.

use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{ImportAll, ImportMem, Renderer, RendererSuper};
use smithay::output::Output;
use smithay::utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform};

use crate::render::CaelumElement;
use crate::wm::thumb::ThumbDraw;

/// An element in a box, so the element enum can hold a scaled copy of
/// itself (colour management draws what it holds, `color::draw_element`).
pub struct Boxed<R: Renderer>(pub Box<CaelumElement<R>>);

impl<R> Element for Boxed<R>
where
    R: Renderer + ImportAll + ImportMem + ThumbDraw,
    <R as RendererSuper>::TextureId: 'static,
{
    fn id(&self) -> &Id {
        self.0.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.0.location(scale)
    }
    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.0.src()
    }
    fn transform(&self) -> Transform {
        self.0.transform()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(scale)
    }
    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        self.0.damage_since(scale, commit)
    }
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.0.opaque_regions(scale)
    }
    fn alpha(&self) -> f32 {
        self.0.alpha()
    }
    fn kind(&self) -> Kind {
        self.0.kind()
    }
}

impl<R> RenderElement<R> for Boxed<R>
where
    R: Renderer + ImportAll + ImportMem + ThumbDraw,
    <R as RendererSuper>::TextureId: 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        self.0.draw(frame, src, dst, damage, opaque_regions)
    }
    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        self.0.underlying_storage(renderer)
    }
}

/// The factor a picture is drawn at for `percent` of overscan (at most
/// half the picture is given up).
pub fn factor(percent: u32) -> f64 {
    1.0 - f64::from(percent.min(50)) / 100.0
}

/// Where the picture lands on an output of `size` drawn at `s` about its
/// centre `c` (`p' = c + (p - c)·s`, as `RescaleRenderElement` rounds).
pub fn inner(size: Size<i32, Physical>, s: f64) -> Rectangle<i32, Physical> {
    let c = Point::<i32, Physical>::from((size.w / 2, size.h / 2));
    let full = Rectangle::<i32, Physical>::from_size(size);
    let mut r = Rectangle::new(full.loc - c, full.size).to_f64().upscale(s).to_i32_round();
    r.loc += c;
    r
}

/// Draws everything in `out` (an output of `size`) smaller by `percent`,
/// about the centre, with black bars around it; the first `extras`
/// elements stay first.
pub fn apply(out: &mut Vec<CaelumElement<GlesRenderer>>, output: &Output, size: Size<i32, Physical>, percent: u32, extras: usize) {
    if percent == 0 {
        return;
    }
    let s = factor(percent);
    let c = Point::<i32, Physical>::from((size.w / 2, size.h / 2));
    let all = std::mem::take(out);
    out.extend(all.into_iter().map(|e| {
        CaelumElement::Overscan(RescaleRenderElement::from_element(Boxed(Box::new(e)), c, s))
    }));
    let bars = crate::mirror::bars::<1>(output, size, inner(size, s));
    out.splice(extras..extras, bars.into_iter().map(CaelumElement::from));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame on a GPU: a full-size red fill at 20% overscan lands in
    /// the middle 80x80 of 100x100, black around it.
    #[test]
    fn draws_smaller_with_black_around() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::damage::OutputDamageTracker;
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::backend::renderer::{Bind, Color32F, ExportMem, Offscreen};
        let Some((mut r, _gbm)) = crate::color::tests::gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let output = Output::new("TV".into(), smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: "x".into(),
            model: "y".into(),
        });
        let red = SolidColorRenderElement::new(
            Id::new(),
            Rectangle::from_size((100, 100).into()),
            CommitCounter::default(),
            [1.0, 0.0, 0.0, 1.0],
            Kind::Unspecified,
        );
        let mut out = vec![CaelumElement::Solid(red)];
        apply(&mut out, &output, (100, 100).into(), 20, 0);
        let size = Size::<i32, BufferCoords>::from((100, 100));
        let mut tex: smithay::backend::renderer::gles::GlesTexture =
            r.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut fb = r.bind(&mut tex).unwrap();
        let mut tracker = OutputDamageTracker::new((100, 100), 1.0, Transform::Normal);
        tracker
            .render_output(&mut r, &mut fb, 0, &out, Color32F::new(0.0, 1.0, 0.0, 1.0))
            .unwrap();
        let mapping = r
            .copy_framebuffer(&fb, Rectangle::from_size(size), Fourcc::Abgr8888)
            .unwrap();
        drop(fb);
        let px = r.map_texture(&mapping).unwrap().to_vec();
        let at = |x: usize, y: usize| px[(y * 100 + x) * 4..(y * 100 + x) * 4 + 3].to_vec();
        assert_eq!(at(50, 50), [255, 0, 0]);
        assert_eq!(at(11, 50), [255, 0, 0]);
        assert_eq!(at(88, 89), [255, 0, 0]);
        for (x, y) in [(5, 50), (95, 50), (50, 5), (50, 95), (9, 9)] {
            assert_eq!(at(x, y), [0, 0, 0], "({x}, {y})");
        }
    }

    #[test]
    fn five_percent_of_1080p() {
        // 1920x1080 at 95%: 1824x1026, 48 and 27 pixels of border.
        let r = inner((1920, 1080).into(), factor(5));
        assert_eq!(r, Rectangle::new((48, 27).into(), (1824, 1026).into()));
        assert_eq!(factor(0), 1.0);
        assert_eq!(factor(80), 0.5);
    }
}
