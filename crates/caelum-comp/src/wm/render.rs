//! What the WM draws itself: the outline of the tile a dragged window
//! would drop into (KWin's outline), right below the dragged window; the
//! rescale wrapper the overview and zoom use. Where panels go among the
//! windows is `stacking`'s.

use caelum_config::{Color, Config};
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::desktop::Window;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform};

use super::Wm;
use super::thumb::ThumbDraw;
use crate::render::CaelumElement;

/// Border width of the outline.
const BORDER: i32 = 2;

pub fn premul(c: Color, alpha: f32) -> Color32F {
    let [r, g, b, a] = c.to_f32();
    let a = a * alpha;
    Color32F::new(r * a, g * a, b * a, a)
}

/// The outline's elements on the output at `out_geo`, top first.
pub fn preview(
    wm: &Wm,
    config: &Config,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Vec<CaelumElement<GlesRenderer>> {
    let Some(r) = wm.preview.filter(|r| r.overlaps(out_geo)) else {
        return Vec::new();
    };
    let accent = config.theme.accent;
    let (x, y, w, h) = (r.loc.x, r.loc.y, r.size.w, r.size.h);
    let b = BORDER.min(w / 2).min(h / 2);
    let pieces = [
        (Rectangle::new((x, y).into(), (w, b).into()), 0.9),
        (Rectangle::new((x, y + h - b).into(), (w, b).into()), 0.9),
        (
            Rectangle::new((x, y + b).into(), (b, h - 2 * b).into()),
            0.9,
        ),
        (
            Rectangle::new((x + w - b, y + b).into(), (b, h - 2 * b).into()),
            0.9,
        ),
        (
            Rectangle::new((x + b, y + b).into(), (w - 2 * b, h - 2 * b).into()),
            0.2,
        ),
    ];
    let mut bufs = wm.preview_bufs.borrow_mut();
    bufs.resize_with(pieces.len(), SolidColorBuffer::default);
    pieces
        .iter()
        .zip(bufs.iter_mut())
        .filter(|((rect, _), _)| rect.size.w > 0 && rect.size.h > 0)
        .map(|((rect, alpha), buf)| {
            buf.update(rect.size, premul(accent, *alpha));
            let loc = (rect.loc - out_geo.loc).to_physical_precise_round(scale);
            CaelumElement::from(SolidColorRenderElement::from_buffer(
                buf,
                loc,
                scale,
                1.0,
                Kind::Unspecified,
            ))
        })
        .collect()
}

/// Called before each window, top first: puts the outline above the
/// first window below the dragged one.
pub fn preview_before(
    out: &mut Vec<CaelumElement<GlesRenderer>>,
    preview: &mut Vec<CaelumElement<GlesRenderer>>,
    wm: &Wm,
    w: &Window,
) {
    let Some(g) = &wm.grab else {
        return;
    };
    let index = |x: &Window| wm.stack.iter().position(|s| s == x);
    if !preview.is_empty() && index(w) < index(g) {
        out.append(preview);
    }
}

/// `e` scaled by `s` about `origin` (the overview's thumbnails, zoom).
/// An element that is already scaled is returned as it is.
pub fn rescale(
    e: CaelumElement<GlesRenderer>,
    origin: Point<i32, Physical>,
    s: f64,
) -> CaelumElement<GlesRenderer> {
    match e {
        CaelumElement::Surface(e) => {
            CaelumElement::ScaledSurface(RescaleRenderElement::from_element(e, origin, s))
        }
        CaelumElement::Solid(e) => {
            CaelumElement::ScaledSolid(RescaleRenderElement::from_element(e, origin, s))
        }
        CaelumElement::Memory(e) => {
            CaelumElement::ScaledMemory(RescaleRenderElement::from_element(e, origin, s))
        }
        CaelumElement::Rounded(e) => {
            CaelumElement::ScaledRounded(RescaleRenderElement::from_element(e, origin, s))
        }
        // Effects and thumbnails (their corner clips scale with them,
        // M14), and elements already rescaled (a thumbnail's title bar
        // under zoom): nested.
        other => CaelumElement::Zoomed(RescaleRenderElement::from_element(
            Nested(Box::new(other)),
            origin,
            s,
        )),
    }
}

/// Any element inside a rescale (`CaelumElement::Zoomed`); it draws at
/// the `dst` it is given, which the rescale has already scaled.
pub struct Nested(pub Box<CaelumElement<GlesRenderer>>);

impl Element for Nested {
    fn id(&self) -> &Id {
        self.0.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.0.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(scale)
    }

    fn transform(&self) -> Transform {
        self.0.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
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

impl<R: ThumbDraw> RenderElement<R> for Nested {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        R::draw_nested(self, frame, src, dst, damage, opaque_regions)
    }

    /// Never scanned out: the plane would show it unscaled.
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Zoom (D9): every element scaled about the pointer, so what is under the
/// pointer stays under it and input needs no mapping.
pub fn zoom(out: &mut Vec<CaelumElement<GlesRenderer>>, wm: &Wm, pointer: Point<i32, Physical>) {
    let z = wm.zoom();
    if z > 1.0 {
        let all = std::mem::take(out);
        out.extend(all.into_iter().map(|e| rescale(e, pointer, z)));
    }
}
