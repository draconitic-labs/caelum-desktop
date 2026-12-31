//! Window thumbnails drawn straight from the windows' own textures.
//!
//! No offscreen pass and no copy: each surface of the window is drawn from
//! its client texture into the thumbnail's rectangle, with a box filter
//! instead of the plain bilinear sample. A thumbnail is about 1/7 of the
//! window's size, so bilinear would read 4 of the ~44 texels under each
//! pixel and drop thin text strokes; the filter reads all of them with
//! ⌈k/2⌉² bilinear taps per pixel, each tap the mean of a 2×2 block (T3).
//!
//! A [`Thumb`] keeps the surface's element id, so the window drawn in place
//! and as a thumbnail in the same frame are two instances of one element
//! for Smithay's damage tracker: damage stays exact and the thumbnail's
//! visible area counts for the surface's frame callbacks.

use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, WaylandSurfaceTexture, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{
    GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName,
    UniformType,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{Renderer, Texture};
use smithay::desktop::Window;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Transform};
use smithay::wayland::seat::WaylandFocus;

use super::corners::{self, Clip, Part};
use super::render::rescale;
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration;

/// Taps per axis at most (GLSL ES 1.00 loops need a constant bound). Eight
/// covers footprints up to 16 texels: a 4600 px window into a 288 px cell.
const MAX_TAPS: f32 = 8.0;

/// The box filter: `taps` bilinear taps per axis spread over one output
/// pixel's footprint `span` (texture coordinates), clamped half a texel
/// inside the texture so a repeating texture cannot wrap its far edge in.
const AREA_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec2 span;
uniform vec2 taps;
uniform vec2 half_texel;

void main() {
    vec2 step = span / taps;
    vec2 first = v_coords - 0.5 * span + 0.5 * step;
    vec2 lo = half_texel;
    vec2 hi = vec2(1.0) - half_texel;
    vec4 sum = vec4(0.0);
    for (int y = 0; y < 8; y++) {
        if (float(y) >= taps.y) break;
        for (int x = 0; x < 8; x++) {
            if (float(x) >= taps.x) break;
            vec2 p = clamp(first + vec2(float(x), float(y)) * step, lo, hi);
            sum += texture2D(tex, p);
        }
    }
    vec4 color = sum / (taps.x * taps.y);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// The box-filter programs: for an output in sRGB, and spliced into the
/// colour conversion (`color::SHADER`) for one that converts.
#[derive(Clone)]
pub struct ThumbPrograms {
    plain: GlesTexProgram,
    converting: Option<GlesTexProgram>,
}

fn box_uniforms() -> [UniformName<'static>; 3] {
    [
        UniformName::new("span", UniformType::_2f),
        UniformName::new("taps", UniformType::_2f),
        UniformName::new("half_texel", UniformType::_2f),
    ]
}

/// Compiles the box-filter programs (once per renderer; the caller keeps
/// them).
pub fn compile(renderer: &mut GlesRenderer) -> Option<ThumbPrograms> {
    let plain = renderer
        .compile_custom_texture_shader(AREA_FRAG, &box_uniforms())
        .inspect_err(|e| tracing::warn!("thumbnail filter: {e}; using plain scaling"))
        .ok()?;
    Some(ThumbPrograms {
        plain,
        converting: compile_converting(renderer),
    })
}

/// The conversion shader with its one sample replaced by the box filter:
/// the filtered (encoded) colour is converted, as a converted texture's
/// bilinear sample is.
fn compile_converting(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    let Some(src) = converting_source() else {
        tracing::warn!(
            "thumbnail filter: the colour shader changed shape; thumbnails stay unconverted"
        );
        return None;
    };
    let names: Vec<_> = crate::color::uniform_names()
        .into_iter()
        .chain(box_uniforms())
        .collect();
    renderer
        .compile_custom_texture_shader(src, &names)
        .inspect_err(|e| tracing::warn!("thumbnail filter with colour conversion: {e}"))
        .ok()
}

fn filter_uniforms(
    tex: &GlesTexture,
    (kx, ky): (f64, f64),
    (tx, ty): (f32, f32),
) -> [Uniform<'static>; 3] {
    let size = tex.size();
    let (w, h) = (size.w.max(1) as f64, size.h.max(1) as f64);
    [
        Uniform::new("span", ((kx / w) as f32, (ky / h) as f32)),
        Uniform::new("taps", (tx, ty)),
        Uniform::new("half_texel", ((0.5 / w) as f32, (0.5 / h) as f32)),
    ]
}

/// A thumbnail on an output that converts colour (`color::Managed`): the
/// box filter with the conversion spliced in, or, where the plain sample
/// suffices, the conversion program alone.
pub fn draw_converted(
    t: &Thumb,
    c: &crate::color::Conversion,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    let transform = t.inner.transform();
    let (kx, ky) = footprint(src, dst, transform);
    let (tx, ty) = (taps(kx), taps(ky));
    if let (
        Some(tex),
        Some(ThumbPrograms {
            converting: Some(program),
            ..
        }),
    ) = (&t.texture, &t.program)
        && (tx != 1.0 || ty != 1.0)
    {
        let mut uniforms = c.uniforms().to_vec();
        uniforms.extend(filter_uniforms(tex, (kx, ky), (tx, ty)));
        return t.draw_clipped(dst, damage, opaque_regions, |px, opaque, alpha| {
            frame.render_texture_from_to(
                tex,
                src,
                dst,
                px,
                opaque,
                transform,
                alpha,
                Some(program),
                &uniforms,
            )
        });
    }
    let e = t.inner.element();
    if let WaylandSurfaceTexture::SolidColor(col) = e.texture() {
        return t.draw_clipped(dst, damage, opaque_regions, |px, _, alpha| {
            frame.draw_solid(dst, px, c.params.convert_color(*col * alpha))
        });
    }
    frame.override_default_tex_program(c.program().clone(), c.uniforms().to_vec());
    let r = t.draw_clipped(dst, damage, opaque_regions, |px, opaque, alpha| {
        t.draw_plain(frame, src, dst, px, opaque, alpha)
    });
    frame.clear_tex_program_override();
    r
}

fn converting_source() -> Option<String> {
    const SAMPLE: &str = "    vec4 color = texture2D(tex, v_coords);\n";
    let src = crate::color::SHADER;
    let body = AREA_FRAG.split_once("void main() {\n")?.1;
    let filter = body
        .split_inclusive('\n')
        .take_while(|l| !l.contains("#if defined(NO_ALPHA)"));
    let filter: String = filter.collect::<String>().trim_end().to_string() + "\n";
    if !src.contains(SAMPLE) || !filter.contains("vec4 color = sum") {
        return None;
    }
    Some(
        src.replacen(
            "void main()",
            "uniform vec2 span;\nuniform vec2 taps;\nuniform vec2 half_texel;\n\nvoid main()",
            1,
        )
        .replacen(SAMPLE, &filter, 1),
    )
}

/// Renderers that can draw a [`Thumb`]. `CaelumElement` requires it of its
/// renderer; only GLES implements it, the only renderer Caelum uses.
pub trait ThumbDraw: Renderer {
    fn draw_thumb(
        t: &Thumb,
        frame: &mut Self::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), Self::Error>;

    /// A window effect's element (`wm::fx`).
    fn draw_fx(
        e: &super::fx::FxElement,
        frame: &mut Self::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), Self::Error>;

    /// An element inside a rescale (`wm::render::Nested`).
    fn draw_nested(
        n: &super::render::Nested,
        frame: &mut Self::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), Self::Error>;
}

/// One surface of a window, scaled about `origin` and box-filtered.
pub struct Thumb {
    inner: RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    texture: Option<GlesTexture>,
    program: Option<ThumbPrograms>,
    /// The window's rounded bottom corners (`wm::corners`), scaled with it.
    clip: Option<Clip>,
}

impl Thumb {
    pub fn new(
        e: WaylandSurfaceRenderElement<GlesRenderer>,
        origin: Point<i32, Physical>,
        scale: f64,
        program: Option<ThumbPrograms>,
        clip: Option<Clip>,
    ) -> Self {
        let texture = match e.texture() {
            WaylandSurfaceTexture::Texture(t) => Some(t.clone()),
            WaylandSurfaceTexture::SolidColor(_) => None,
        };
        Thumb {
            inner: RescaleRenderElement::from_element(e, origin, scale),
            texture,
            program,
            clip,
        }
    }

    /// Draws `damage` through `draw(pixels, opaque regions, alpha)`, the
    /// corners clipped when the window has them: pixels an arc crosses
    /// with the alpha times KWin's coverage.
    fn draw_clipped<E>(
        &self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        mut draw: impl FnMut(&[Rectangle<i32, Physical>], &[Rectangle<i32, Physical>], f32) -> Result<(), E>,
    ) -> Result<(), E> {
        let alpha = self.inner.alpha();
        let Some(clip) = &self.clip else {
            return draw(damage, opaque_regions, alpha);
        };
        let clipped = clip.draw(dst, damage, |part| match part {
            Part::Plain(px) => draw(px, opaque_regions, alpha),
            Part::Covered(px) => draw(px, &[], alpha),
            Part::Partial(px, c) => draw(&[px], &[], alpha * c),
        })?;
        if !clipped {
            draw(damage, opaque_regions, alpha)?;
        }
        Ok(())
    }

    /// The surface drawn as it is (bilinear) over `pixels` with `alpha`,
    /// through the frame's texture program.
    fn draw_plain(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        pixels: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        alpha: f32,
    ) -> Result<(), GlesError> {
        match (&self.texture, self.inner.element().texture()) {
            (Some(tex), _) => frame.render_texture_from_to(
                tex,
                src,
                dst,
                pixels,
                opaque_regions,
                self.inner.transform(),
                alpha,
                None,
                &[],
            ),
            (None, WaylandSurfaceTexture::SolidColor(col)) => frame.draw_solid(dst, pixels, *col * alpha),
            (None, WaylandSurfaceTexture::Texture(_)) => Ok(()),
        }
    }
}

/// Texels of the texture under one output pixel, along the texture's axes.
fn footprint(
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    transform: Transform,
) -> (f64, f64) {
    let d = transform.transform_size(dst.size);
    (
        src.size.w / d.w.max(1) as f64,
        src.size.h / d.h.max(1) as f64,
    )
}

/// Bilinear taps per axis for a footprint of `k` texels: one per pair.
fn taps(k: f64) -> f32 {
    ((k / 2.0).ceil() as f32).clamp(1.0, MAX_TAPS)
}

impl ThumbDraw for GlesRenderer {
    fn draw_nested(
        n: &super::render::Nested,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        n.0.draw(frame, src, dst, damage, opaque_regions)
    }

    fn draw_fx(
        e: &super::fx::FxElement,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        super::fx::draw_gles(e, frame, src, dst, damage, opaque_regions)
    }

    fn draw_thumb(
        t: &Thumb,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        let transform = t.inner.transform();
        let (kx, ky) = footprint(src, dst, transform);
        let (tx, ty) = (taps(kx), taps(ky));
        let plain = |frame: &mut GlesFrame<'_, '_>| {
            t.draw_clipped(dst, damage, opaque_regions, |px, opaque, alpha| {
                t.draw_plain(frame, src, dst, px, opaque, alpha)
            })
        };
        let (Some(tex), Some(ThumbPrograms { plain: program, .. })) = (&t.texture, &t.program)
        else {
            return plain(frame);
        };
        if tx == 1.0 && ty == 1.0 {
            // Not smaller than the cell: the plain bilinear sample is exact
            // enough and the default program is cheaper.
            return plain(frame);
        }
        let uniforms = filter_uniforms(tex, (kx, ky), (tx, ty));
        t.draw_clipped(dst, damage, opaque_regions, |px, opaque, alpha| {
            frame.render_texture_from_to(
                tex,
                src,
                dst,
                px,
                opaque,
                transform,
                alpha,
                Some(program),
                &uniforms,
            )
        })
    }
}

impl Element for Thumb {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let opaque = self.inner.opaque_regions(scale);
        match &self.clip {
            Some(c) => c.opaque(self.geometry(scale), opaque),
            None => opaque,
        }
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R: ThumbDraw> RenderElement<R> for Thumb {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        R::draw_thumb(self, frame, src, dst, damage, opaque_regions)
    }

    /// Never scanned out directly: a plane would skip the filter.
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// The scale and painted frame rect for a window frame of `frame` size in
/// `cell`: aspect kept, centred, scaled up or down to fit (KWin's
/// `WindowThumbnailItem::paintedRect`, `Qt::KeepAspectRatio`).
pub fn fit(
    frame: smithay::utils::Size<i32, Logical>,
    cell: Rectangle<f64, Logical>,
) -> (Rectangle<f64, Logical>, f64) {
    let (fw, fh) = (frame.w.max(1) as f64, frame.h.max(1) as f64);
    let s = (cell.size.w / fw).min(cell.size.h / fh);
    let (w, h) = (fw * s, fh * s);
    let loc = Point::from((
        cell.loc.x + (cell.size.w - w) / 2.0,
        cell.loc.y + (cell.size.h - h) / 2.0,
    ));
    (Rectangle::new(loc, (w, h).into()), s)
}

/// The window `w` drawn with its frame (title bar included) at `target`
/// (global logical) scaled by `s` with opacity `alpha`, top first: the
/// surface tree (no popups) through the box filter, then the title bar
/// rescaled.
#[allow(clippy::too_many_arguments)]
pub fn window_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    w: &Window,
    target: Point<f64, Logical>,
    s: f64,
    alpha: f32,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    program: Option<&ThumbPrograms>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let origin = (target - out_geo.loc.to_f64()).to_physical_precise_round(scale);
    let th = decoration::titlebar_height(scene.config, w);
    // Drawn as if the frame's corner were at the target's, then scaled
    // about that corner (as the overview does).
    let surface_loc = (target - out_geo.loc.to_f64() + Point::from((0.0, th as f64))
        - w.geometry().loc.to_f64())
    .to_physical_precise_round(scale);
    if let Some(surface) = w.wl_surface() {
        let elems: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
            render_elements_from_surface_tree(
                renderer,
                &surface,
                surface_loc,
                scale,
                alpha,
                Kind::Unspecified,
            );
        // The window's rounded bottom corners (`wm::corners`), at full
        // size; the clip scales them with the thumbnail.
        let radius = (decoration::bottom_radius(scene.config, w) as f64 * scale.x).round() as i32;
        let top = decoration::top_rounded(scene.config, w);
        let size = w.geometry().size + smithay::utils::Size::from((0, th));
        let frame = Rectangle::new(origin, size.to_physical_precise_round(scale));
        out.extend(elems.into_iter().map(|e| {
            let geo = e.geometry(scale);
            let clip = corners::meets_corners(geo, frame, radius, top).then_some(Clip {
                geo,
                frame,
                radius,
                top,
            });
            CaelumElement::Thumb(Thumb::new(e, origin, s, program.cloned(), clip))
        }));
    }
    if decoration::decorated(scene.config, w) {
        let active = scene.active_window == Some(w);
        out.extend(
            decoration::elements_faded(
                renderer,
                scene.config,
                scene.wm,
                w,
                origin,
                scale,
                active,
                alpha,
            )
            .into_iter()
            .map(|e| rescale(e, origin, s)),
        );
    } else {
        // The client's own shadow (`protocols/shadow.rs`), as the title
        // bar's above.
        out.extend(
            crate::protocols::shadow::toplevel_shadow(renderer, w, surface_loc, scale, alpha)
                .into_iter()
                .map(|e| rescale(e, origin, s)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converting_source_splices_the_filter() {
        let src = converting_source().expect("anchors present");
        assert!(src.contains("vec4 color = sum / (taps.x * taps.y);"));
        assert!(!src.contains("texture2D(tex, v_coords)"));
        // The conversion still runs on the filtered colour (a helper
        // function above `main` has a `vec3 nits =` of its own).
        let convert = src.find("vec3 nits = cm_matrix").expect("conversion");
        assert!(src.find("vec4 color = sum").unwrap() < convert);
        for n in ["span", "taps", "half_texel", "cm_matrix", "cm_from_lms"] {
            assert!(src.contains(&format!(" {n};")), "{n} declared");
        }
    }

    #[test]
    fn taps_pair_texels() {
        // 1920 → 288: 6.67 texels per pixel, 4 taps per axis (T3).
        assert_eq!(taps(1920.0 / 288.0), 4.0);
        assert_eq!(taps(4.0), 2.0);
        assert_eq!(taps(1.0), 1.0);
        assert_eq!(taps(0.5), 1.0);
        assert_eq!(taps(100.0), MAX_TAPS);
    }

    #[test]
    fn footprint_follows_buffer_axes() {
        let src = Rectangle::<f64, Buffer>::new((0.0, 0.0).into(), (1080.0, 1920.0).into());
        let dst = Rectangle::<i32, Physical>::new((0, 0).into(), (288, 162).into());
        // A buffer rotated by 90°: its width runs along the output's height.
        let (kx, ky) = footprint(src, dst, Transform::_90);
        assert!((kx - 1080.0 / 162.0).abs() < 1e-9 && (ky - 1920.0 / 288.0).abs() < 1e-9);
        let (kx, _) = footprint(src, dst, Transform::Normal);
        assert!((kx - 1080.0 / 288.0).abs() < 1e-9);
    }

    #[test]
    fn fit_keeps_aspect_and_centres() {
        let cell = Rectangle::new((10.0, 20.0).into(), (278.0, 152.0).into());
        let (r, s) = fit((1920, 1080).into(), cell);
        // 16:9 into 278×152: the height limits (152/1080 < 278/1920).
        assert!((s - 152.0 / 1080.0).abs() < 1e-12);
        assert!((r.loc.y - 20.0).abs() < 1e-9 && (r.size.h - 152.0).abs() < 1e-9);
        assert!(r.size.w <= 278.0);
        assert!((r.loc.x + r.size.w / 2.0 - (10.0 + 139.0)).abs() < 1e-9);
        // A small window is scaled up, as KWin does.
        let (_, s) = fit((100, 50).into(), cell);
        assert!(s > 1.0);
    }
}
