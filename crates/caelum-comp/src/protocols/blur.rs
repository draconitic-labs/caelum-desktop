//! Background blur (`ext_background_effect_manager_v1` v1, capability
//! `blur`), as KWin 6.8.4 offers it: a translucent surface asks for the
//! content behind a region of it to be blurred (Konsole, Plasma's panels
//! and menus through `KWindowEffects::enableBlurBehind`). KWin 6.8 has
//! neither `org_kde_kwin_blur` nor `org_kde_kwin_contrast`; this is its
//! blur protocol, and the old contrast survives as the blur's saturation.
//!
//! Protocol (`wayland/backgroundeffect_v1.cpp`): one effect object per
//! surface (`background_effect_exists` otherwise); `set_blur_region` is
//! double-buffered with the surface's commit; a null or empty region, or
//! destroying the object, means no blur; setting a region after the surface
//! is gone is `surface_destroyed`.
//!
//! Drawing (`plugins/blur/blur.cpp`, defaults: strength 15, noise 5,
//! saturation 150 %): the region `G`, in surface coordinates, clipped to
//! the window's contents (toplevels and popups: their window geometry) is
//! blurred over its bounding box `B` by dual Kawase — four downsamples with
//! offset 8, upsamples back to half size, a last upsample to full size with
//! the saturation applied — then drawn over `G` under the window with
//! opacity², rounded where the window's frame is, with a 0..4/255 grain.
//! As in KWin, only a window drawn as it is gets blur: one an effect moves
//! or scales (`wm::fx`, the switcher's and overview's thumbnails) does not.
//!
//! Unlike KWin, the background is not copied back from the framebuffer: it
//! is drawn offscreen from this frame's elements below the window (colour
//! managed as on screen), and kept with the list of what it was drawn from
//! (ids, commits, geometry, alpha of the elements below that meet `B`).
//! While that list is the same the blurred texture is reused, so a window
//! redrawing over a still background (typing in Konsole) costs one texture
//! draw, and no repaint ever needs widening to stay correct. Tearing and commit timing are
//! untouched: this adds work inside a frame, nothing to its scheduling.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Mutex;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::texture::{TextureRenderBuffer, TextureRenderElement};
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement};
use smithay::backend::renderer::element::{Element, Id, Kind};
use smithay::backend::renderer::gles::{
    GlesError, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName, UniformType,
};
use smithay::backend::renderer::utils::{CommitCounter, draw_render_elements};
use smithay::backend::renderer::{Bind, Color32F, ContextId, Frame, Offscreen, Renderer};
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{
    Cacheable, RectangleKind, TraversalAction, get_region_attributes, get_role, with_states,
    with_surface_tree_downward,
};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::SurfaceCachedState;
use smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_manager_v1::{
    self, ExtBackgroundEffectManagerV1,
};
use smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_surface_v1::{
    self, ExtBackgroundEffectSurfaceV1,
};

use crate::color::Managed;
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration;
use crate::state::State;

/// The passes' settings from Plasma's `[Effect-blur]`: `BlurStrength`
/// (1..=15, through KWin's `blurStrengthValues`), `NoiseStrength`,
/// `Saturation` / 100. The defaults (15, 5, 150) are 4 iterations at
/// offset 8.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Strength {
    iterations: usize,
    offset: f32,
    noise: f32,
    saturation: f32,
}

impl Strength {
    fn new(cfg: &caelum_config::BlurEffect) -> Strength {
        let (iterations, offset) = strength_value(cfg.strength);
        Strength {
            iterations,
            offset,
            noise: cfg.noise as f32,
            saturation: cfg.saturation as f32 / 100.0,
        }
    }
}

/// `initBlurStrengthValues`: the 15 slider steps spread over the
/// iterations' {min, max} offsets by the share of each range (ceil, the
/// last cut to fit), each step `min + (max − min) / n · j`, in floats.
fn strength_value(strength: u32) -> (usize, f32) {
    const OFFSETS: [(f32, f32); 4] = [(1.0, 2.0), (2.0, 3.0), (2.0, 5.0), (3.0, 8.0)];
    const STEPS: i32 = 15;
    let sum: f32 = OFFSETS.iter().map(|(lo, hi)| hi - lo).sum();
    let mut remaining = STEPS;
    let mut values = Vec::new();
    for (i, (lo, hi)) in OFFSETS.iter().enumerate() {
        let mut n = ((hi - lo) / sum * STEPS as f32).ceil() as i32;
        remaining -= n;
        if remaining < 0 {
            n += remaining;
        }
        let diff = hi - lo;
        for j in 1..=n {
            values.push((i + 1, lo + (diff / n as f32) * j as f32));
        }
    }
    let at = (strength.clamp(1, STEPS as u32) - 1) as usize;
    values[at.min(values.len() - 1)]
}
/// A kept blur unused for this many frames is dropped.
const KEEP_FRAMES: u64 = 300;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, ExtBackgroundEffectManagerV1, _>(1, ());
}

/// The blur state: the surfaces that set a region, the programs, and the
/// kept blurred backgrounds.
#[derive(Default)]
pub struct Blur {
    surfaces: RefCell<Vec<Weak<WlSurface>>>,
    programs: RefCell<Option<(ContextId<GlesTexture>, Option<Programs>)>>,
    kept: RefCell<HashMap<Key, Kept>>,
    frame: Cell<u64>,
}

/// A surface's committed blur region, surface-local (KWin's
/// `SurfaceState::blurRegion`); empty: no blur.
#[derive(Debug, Default, Clone)]
struct Region(Vec<Rectangle<i32, Logical>>);

impl Cacheable for Region {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

/// Whether a surface has an effect object (`background_effect_exists`).
#[derive(Debug, Default)]
struct HasEffect(Mutex<bool>);

/// The region as disjoint rectangles (a `wl_region`'s adds and subtracts
/// in order).
fn rects(region: &smithay::wayland::compositor::RegionAttributes) -> Vec<Rectangle<i32, Logical>> {
    let mut out: Vec<Rectangle<i32, Logical>> = Vec::new();
    for (kind, r) in &region.rects {
        match kind {
            RectangleKind::Add => {
                let new = Rectangle::subtract_rects_many([*r], out.iter().copied());
                out.extend(new);
            }
            RectangleKind::Subtract => {
                out = Rectangle::subtract_rects_many(out, [*r]);
            }
        }
    }
    out.retain(|r| !r.is_empty());
    out
}

fn set_pending(surface: &WlSurface, region: Vec<Rectangle<i32, Logical>>) {
    with_states(surface, |states| {
        states.cached_state.get::<Region>().pending().0 = region;
    });
}

fn committed(surface: &WlSurface) -> Vec<Rectangle<i32, Logical>> {
    with_states(surface, |states| {
        states.cached_state.get::<Region>().current().0.clone()
    })
}

impl GlobalDispatch<ExtBackgroundEffectManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtBackgroundEffectManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ());
        manager.capabilities(ext_background_effect_manager_v1::Capability::Blur);
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        manager: &ExtBackgroundEffectManagerV1,
        request: ext_background_effect_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use ext_background_effect_manager_v1::Request;
        if let Request::GetBackgroundEffect { id, surface } = request {
            let taken = with_states(&surface, |states| {
                states
                    .data_map
                    .insert_if_missing_threadsafe(HasEffect::default);
                let has = states.data_map.get::<HasEffect>().expect("inserted");
                std::mem::replace(&mut *has.0.lock().unwrap(), true)
            });
            if taken {
                manager.post_error(
                    ext_background_effect_manager_v1::Error::BackgroundEffectExists,
                    "surface already has a background effect object",
                );
                return;
            }
            data_init.init(id, surface.downgrade());
            let mut surfaces = state.protocols.blur.surfaces.borrow_mut();
            surfaces.retain(|s| s.upgrade().is_ok() && s.id() != surface.id());
            surfaces.push(surface.downgrade());
        }
    }
}

impl Dispatch<ExtBackgroundEffectSurfaceV1, Weak<WlSurface>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        effect: &ExtBackgroundEffectSurfaceV1,
        request: ext_background_effect_surface_v1::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use ext_background_effect_surface_v1::Request;
        match request {
            Request::SetBlurRegion { region } => {
                let Ok(surface) = surface.upgrade() else {
                    effect.post_error(
                        ext_background_effect_surface_v1::Error::SurfaceDestroyed,
                        "set_blur_region after the surface was destroyed",
                    );
                    return;
                };
                let region = region
                    .map(|r| rects(&get_region_attributes(&r)))
                    .unwrap_or_default();
                set_pending(&surface, region);
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        _: &ExtBackgroundEffectSurfaceV1,
        surface: &Weak<WlSurface>,
    ) {
        // KWin clears the pending region; the next commit removes the blur.
        if let Ok(surface) = surface.upgrade() {
            set_pending(&surface, Vec::new());
            with_states(&surface, |states| {
                if let Some(has) = states.data_map.get::<HasEffect>() {
                    *has.0.lock().unwrap() = false;
                }
            });
        }
    }
}

/// The custom texture programs of the passes.
#[derive(Debug)]
pub struct Programs {
    down: GlesTexProgram,
    up: GlesTexProgram,
    last: GlesTexProgram,
}

const HEAD: &str = r#"#version 100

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

uniform float offset;
uniform vec2 halfpixel;

vec4 at(vec2 p) {
#if defined(NO_ALPHA)
    return vec4(texture2D(tex, p).rgb, 1.0);
#else
    return texture2D(tex, p);
#endif
}

vec4 upsample(vec2 uv) {
    vec4 sum = at(uv + vec2(-halfpixel.x * 2.0, 0.0) * offset);
    sum += at(uv + vec2(-halfpixel.x, halfpixel.y) * offset) * 2.0;
    sum += at(uv + vec2(0.0, halfpixel.y * 2.0) * offset);
    sum += at(uv + vec2(halfpixel.x, halfpixel.y) * offset) * 2.0;
    sum += at(uv + vec2(halfpixel.x * 2.0, 0.0) * offset);
    sum += at(uv + vec2(halfpixel.x, -halfpixel.y) * offset) * 2.0;
    sum += at(uv + vec2(0.0, -halfpixel.y * 2.0) * offset);
    sum += at(uv + vec2(-halfpixel.x, -halfpixel.y) * offset) * 2.0;
    return sum / 12.0;
}
"#;

/// KWin's `downsample.frag`.
const DOWN: &str = r#"
void main() {
    vec2 uv = v_coords;
    vec4 sum = at(uv) * 4.0;
    sum += at(uv - halfpixel.xy * offset);
    sum += at(uv + halfpixel.xy * offset);
    sum += at(uv + vec2(halfpixel.x, -halfpixel.y) * offset);
    sum += at(uv - vec2(halfpixel.x, -halfpixel.y) * offset);
    gl_FragColor = sum / 8.0 * alpha;
}
"#;

/// KWin's `upsample.frag`.
const UP: &str = r#"
void main() {
    gl_FragColor = upsample(v_coords) * alpha;
}
"#;

/// KWin's `onscreen_rounded.frag` (with `sdfRoundedBox`) and `noise.frag`
/// in one pass: the result is premultiplied, so drawn over the background
/// it gives `m·blur + n + (1 − m)·background` on the region, as KWin's
/// blended onscreen pass followed by its additive noise pass does. The
/// grain is a hash of the output pixel instead of KWin's random 256 × 256
/// tile (values 0..strength−1 over 255 either way).
const LAST: &str = r#"
uniform float saturation;
uniform float modulation;
uniform vec2 size;
uniform vec4 box;
uniform vec4 radius;
uniform float noise;
uniform vec2 origin;

float rounded_box(vec2 p) {
    vec2 d = p - box.xy;
    float r = d.x > 0.0 ? (d.y < 0.0 ? radius.y : radius.w) : (d.y < 0.0 ? radius.x : radius.z);
    vec2 q = abs(d) - box.zw + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

float grain(vec2 p) {
    vec3 q = fract(vec3(p.xyx) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

void main() {
    vec4 c = upsample(v_coords);
    float luma = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
    c.rgb = saturation * c.rgb + (1.0 - saturation) * luma;
    vec2 p = v_coords * size;
    float inside = clamp(0.5 - rounded_box(p), 0.0, 1.0);
    float n = floor(grain(floor(origin + p)) * noise) / 255.0;
    gl_FragColor = (c * modulation + vec4(vec3(n), 0.0)) * inside * alpha;
}
"#;

fn pass_uniforms() -> Vec<UniformName<'static>> {
    vec![
        UniformName::new("offset", UniformType::_1f),
        UniformName::new("halfpixel", UniformType::_2f),
    ]
}

pub fn compile(renderer: &mut GlesRenderer) -> Result<Programs, GlesError> {
    let mut last = pass_uniforms();
    last.extend([
        UniformName::new("saturation", UniformType::_1f),
        UniformName::new("modulation", UniformType::_1f),
        UniformName::new("size", UniformType::_2f),
        UniformName::new("box", UniformType::_4f),
        UniformName::new("radius", UniformType::_4f),
        UniformName::new("noise", UniformType::_1f),
        UniformName::new("origin", UniformType::_2f),
    ]);
    Ok(Programs {
        down: renderer.compile_custom_texture_shader(format!("{HEAD}{DOWN}"), &pass_uniforms())?,
        up: renderer.compile_custom_texture_shader(format!("{HEAD}{UP}"), &pass_uniforms())?,
        last: renderer.compile_custom_texture_shader(format!("{HEAD}{LAST}"), &last)?,
    })
}

/// Where a kept blur is drawn: the surface, the output (or a capture),
/// the target's size and scale.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    surface: ObjectId,
    output: Option<String>,
    /// Drawn for an sRGB capture rather than the output itself.
    srgb: bool,
    area: (i32, i32),
    scale: u64,
}

/// What a kept blur was drawn from (an element below that meets `B`).
#[derive(Debug, Clone, PartialEq)]
struct Below {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    src: Rectangle<f64, Buffer>,
    transform: Transform,
    alpha: f32,
}

/// The rest of a blur's inputs.
#[derive(Debug, Clone, PartialEq)]
struct Shape {
    strength: Strength,
    b: Rectangle<i32, Physical>,
    g: Vec<Rectangle<i32, Physical>>,
    modulation: f32,
    rounding: [f32; 8],
    clear: [f32; 4],
}

/// A kept blurred background: its inputs, the pass textures, the result.
struct Kept {
    ctx: ContextId<GlesTexture>,
    below: Vec<Below>,
    shape: Shape,
    chain: Vec<GlesTexture>,
    out: TextureRenderBuffer<GlesTexture>,
    used: u64,
}

/// A surface to blur behind in this frame.
struct Job {
    surface: WlSurface,
    /// The index of its tree's lowest element (the blur goes right under).
    lowest: usize,
    b_log: Rectangle<i32, Logical>,
    shape: Shape,
}

/// `ColorState::manage` for a frame of `output` (into `target`'s colours:
/// the output, or `None` for an sRGB capture), then the blurred
/// backgrounds put under the surfaces that asked for them. `clear` is the
/// frame's clear colour, sRGB (as `ColorState::clear_color` takes it).
pub fn manage(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    output: &Output,
    target: Option<&Output>,
    elements: Vec<CaelumElement<GlesRenderer>>,
    clear: Color32F,
) -> Vec<Managed> {
    let mut managed = scene.protocols.color.manage(renderer, target, elements);
    let Some(geo) = scene.space.output_geometry(output) else {
        return managed;
    };
    let scale = Scale::from(output.current_scale().fractional_scale());
    let area = geo.size.to_f64().to_physical(scale).to_i32_round();
    let clear = scene.protocols.color.clear_color(target, clear);
    scene.protocols.blur.apply(
        renderer,
        scene,
        Some(output),
        target,
        &mut managed,
        scale,
        area,
        clear,
    );
    managed
}

impl Blur {
    #[allow(clippy::too_many_arguments)]
    fn apply(
        &self,
        renderer: &mut GlesRenderer,
        scene: &Scene,
        output: Option<&Output>,
        target: Option<&Output>,
        managed: &mut Vec<Managed>,
        scale: Scale<f64>,
        area: Size<i32, Physical>,
        clear: Color32F,
    ) {
        // Plasma's `blurEnabled` off: nothing blurs behind.
        if !scene.config.effects.blur.enabled {
            return;
        }
        let surfaces: Vec<WlSurface> = {
            let mut s = self.surfaces.borrow_mut();
            s.retain(|w| w.upgrade().is_ok());
            s.iter().filter_map(|w| w.upgrade().ok()).collect()
        };
        if surfaces.is_empty() {
            return;
        }
        let frame = self.frame.get() + 1;
        self.frame.set(frame);
        let mut jobs: Vec<Job> = surfaces
            .into_iter()
            .filter_map(|s| job(scene, managed, s, scale, area, clear))
            .collect();
        if !jobs.is_empty() {
            let Some(programs) = self.programs(renderer) else {
                return;
            };
            // Bottom first, so an insertion moves only what is below it,
            // and a blur below is part of the background of one above.
            jobs.sort_by_key(|j| std::cmp::Reverse(j.lowest));
            let ctx = renderer.context_id();
            for j in jobs {
                let key = Key {
                    surface: j.surface.id(),
                    output: output.map(|o| o.name()),
                    srgb: target.is_none(),
                    area: (area.w, area.h),
                    scale: scale.x.to_bits(),
                };
                let below: Vec<Below> = managed[j.lowest + 1..]
                    .iter()
                    .filter_map(|e| {
                        let geometry = e.geometry(scale);
                        geometry.overlaps(j.shape.b).then(|| Below {
                            id: e.id().clone(),
                            commit: e.current_commit(),
                            geometry,
                            src: e.src(),
                            transform: e.transform(),
                            alpha: e.alpha(),
                        })
                    })
                    .collect();
                let mut kept = self.kept.borrow_mut();
                let fresh = kept
                    .get(&key)
                    .is_some_and(|k| k.ctx == ctx && k.below == below && k.shape == j.shape);
                if !fresh {
                    tracing::debug!(b = ?j.shape.b, "blur: drawing the background");
                    let old = kept.remove(&key).filter(|k| k.ctx == ctx);
                    match draw(
                        renderer,
                        &programs,
                        old,
                        &managed[j.lowest + 1..],
                        &j.shape,
                        scale,
                    ) {
                        Ok((chain, out)) => {
                            kept.insert(
                                key.clone(),
                                Kept {
                                    ctx: ctx.clone(),
                                    below,
                                    shape: j.shape.clone(),
                                    chain,
                                    out,
                                    used: frame,
                                },
                            );
                        }
                        Err(e) => {
                            tracing::warn!("blur: {e}");
                            continue;
                        }
                    }
                }
                let Some(k) = kept.get_mut(&key) else {
                    continue;
                };
                k.used = frame;
                let e = TextureRenderElement::from_texture_render_buffer(
                    j.shape.b.loc.to_f64(),
                    &k.out,
                    None,
                    None,
                    Some(j.b_log.size),
                    Kind::Unspecified,
                );
                managed.insert(j.lowest + 1, Managed::output_space(crate::wm::fx::plain(e)));
            }
        }
        self.kept
            .borrow_mut()
            .retain(|_, k| frame.saturating_sub(k.used) < KEEP_FRAMES);
    }

    /// The programs for `renderer`'s context, compiled on first use (`None`
    /// after a failed compile: no blur).
    fn programs(&self, renderer: &mut GlesRenderer) -> Option<std::cell::Ref<'_, Programs>> {
        let ctx = renderer.context_id();
        let stale = self
            .programs
            .borrow()
            .as_ref()
            .is_none_or(|(c, _)| *c != ctx);
        if stale {
            let p = compile(renderer)
                .inspect_err(|e| tracing::warn!("blur shaders: {e}; no blur"))
                .ok();
            *self.programs.borrow_mut() = Some((ctx, p));
        }
        std::cell::Ref::filter_map(self.programs.borrow(), |p| p.as_ref()?.1.as_ref()).ok()
    }
}

/// The blur `surface` asks for in this frame, if it is drawn as it is.
fn job(
    scene: &Scene,
    managed: &[Managed],
    surface: WlSurface,
    scale: Scale<f64>,
    area: Size<i32, Physical>,
    clear: Color32F,
) -> Option<Job> {
    if get_role(&surface) == Some("subsurface") {
        return None;
    }
    let region = committed(&surface);
    if region.is_empty() {
        return None;
    }
    // Its elements in the list, drawn plainly (not through an effect;
    // clipped to the frame's rounded corners counts as plain).
    let mut tree = Vec::new();
    with_surface_tree_downward(
        &surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |s, _, _| tree.push(Id::from_wayland_resource(s)),
        |_, _, _| true,
    );
    let root = Id::from_wayland_resource(&surface);
    let plain = |m: &Managed| {
        matches!(
            m.inner(),
            CaelumElement::Surface(_) | CaelumElement::Rounded(_)
        )
    };
    let root_at = managed.iter().position(|m| plain(m) && *m.id() == root)?;
    let lowest = managed
        .iter()
        .enumerate()
        .filter(|(_, m)| plain(m) && tree.contains(m.id()))
        .map(|(i, _)| i)
        .max()?;
    let root_geo = managed[root_at].geometry(scale);
    let alpha = managed[root_at].alpha();
    // The contents: the window geometry, else the whole surface.
    let surface_size = root_geo.size.to_f64().to_logical(scale).to_i32_round();
    let geometry = with_states(&surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    });
    let window: Option<Window> = scene
        .space
        .elements()
        .find(|w| w.wl_surface().as_deref() == Some(&surface))
        .cloned();
    let contents = window
        .as_ref()
        .map(|w| w.geometry())
        .or(geometry)
        .unwrap_or_else(|| Rectangle::from_size(surface_size));
    let g_log: Vec<Rectangle<i32, Logical>> = region
        .iter()
        .filter_map(|r| r.intersection(contents))
        .collect();
    let b_log = g_log.iter().copied().reduce(|a, b| a.merge(b))?;
    let origin = root_geo.loc;
    let b = Rectangle::new(
        origin + b_log.loc.to_physical_precise_round(scale),
        b_log.size.to_physical_precise_round(scale),
    );
    if b.is_empty() || !b.overlaps(Rectangle::from_size(area)) {
        return None;
    }
    let g = g_log
        .iter()
        .map(|r| Rectangle::new(r.loc - b_log.loc, r.size).to_physical_precise_round(scale))
        .collect();
    // The frame's rounded corners (Caelum's title bar's bottom corners,
    // all four with only a shadow), as KWin rounds the blur to the
    // window's border radius.
    let rounding = match &window {
        Some(w) => {
            let th = decoration::titlebar_height(scene.config, w);
            let r = decoration::bottom_radius(scene.config, w) as f64 * scale.x;
            let geo = w.geometry();
            let frame = Rectangle::<i32, Logical>::new(
                geo.loc - Point::from((0, th)),
                geo.size + Size::from((0, th)),
            );
            let size = frame.size.to_f64().to_physical(scale);
            let corner = (frame.loc - b_log.loc).to_f64().to_physical(scale);
            let (hw, hh) = (size.w / 2.0, size.h / 2.0);
            // The top corners too with only a shadow.
            let t = if decoration::top_rounded(scene.config, w) {
                r
            } else {
                0.0
            };
            [corner.x + hw, corner.y + hh, hw, hh, t, t, r, r].map(|v| v as f32)
        }
        None => {
            let (hw, hh) = (b.size.w as f64 / 2.0, b.size.h as f64 / 2.0);
            [hw, hh, hw, hh, 0.0, 0.0, 0.0, 0.0].map(|v| v as f32)
        }
    };
    Some(Job {
        surface,
        lowest,
        b_log,
        shape: Shape {
            strength: Strength::new(&scene.config.effects.blur),
            b,
            g,
            modulation: alpha * alpha,
            rounding,
            clear: clear.components(),
        },
    })
}

/// Draws a blurred background: the elements `below` into the first
/// texture, the passes, the last pass into the result (reusing `old`'s
/// textures where their sizes still fit).
fn draw(
    renderer: &mut GlesRenderer,
    programs: &Programs,
    old: Option<Kept>,
    below: &[Managed],
    shape: &Shape,
    scale: Scale<f64>,
) -> Result<(Vec<GlesTexture>, TextureRenderBuffer<GlesTexture>), GlesError> {
    let b = shape.b;
    let Strength {
        iterations,
        offset,
        noise,
        saturation,
    } = shape.strength;
    let sizes: Vec<Size<i32, Physical>> = (0..=iterations)
        .map(|i| Size::from(((b.size.w >> i).max(1), (b.size.h >> i).max(1))))
        .collect();
    let buffer = |s: Size<i32, Physical>| Size::<i32, Buffer>::from((s.w, s.h));
    let (mut chain, out) = match old {
        Some(k) => (k.chain, Some(k.out).filter(|_| k.shape.b.size == b.size)),
        None => (Vec::new(), None),
    };
    use smithay::backend::renderer::Texture;
    if chain.len() != sizes.len()
        || chain
            .iter()
            .zip(&sizes)
            .any(|(t, s)| t.size() != buffer(*s))
    {
        chain = sizes
            .iter()
            .map(|s| renderer.create_buffer(Fourcc::Abgr8888, buffer(*s)))
            .collect::<Result<_, _>>()?;
    }
    let none = Color32F::TRANSPARENT;
    // The background, as this frame draws it.
    {
        let full = Rectangle::from_size(b.size);
        let mut fb = renderer.bind(&mut chain[0])?;
        let mut frame = renderer.render(&mut fb, b.size, Transform::Normal)?;
        frame.clear(Color32F::from(shape.clear), &[full])?;
        let moved: Vec<_> = below
            .iter()
            .filter(|e| e.geometry(scale).overlaps(b))
            .map(|e| {
                RelocateRenderElement::from_element(
                    e,
                    Point::from((-b.loc.x, -b.loc.y)),
                    Relocate::Relative,
                )
            })
            .collect();
        draw_render_elements::<GlesRenderer, _, _>(&mut frame, scale, &moved, &[full])?;
        // One context: GL orders the passes and the frame that samples
        // them, so the sync point need not be waited for.
        let _ = frame.finish()?;
    }
    let pass = |renderer: &mut GlesRenderer,
                read: &GlesTexture,
                draw: &mut GlesTexture,
                size: Size<i32, Physical>,
                program: &GlesTexProgram|
     -> Result<(), GlesError> {
        let full = Rectangle::from_size(size);
        let rs = read.size();
        let halfpixel = (0.5 / rs.w as f32, 0.5 / rs.h as f32);
        let mut fb = renderer.bind(draw)?;
        let mut frame = renderer.render(&mut fb, size, Transform::Normal)?;
        frame.clear(none, &[full])?;
        frame.render_texture_from_to(
            read,
            Rectangle::from_size(rs.to_f64()),
            full,
            &[full],
            &[],
            Transform::Normal,
            1.0,
            Some(program),
            &[
                Uniform::new("offset", offset),
                Uniform::new("halfpixel", halfpixel),
            ],
        )?;
        let _ = frame.finish()?;
        Ok(())
    };
    for i in 1..=iterations {
        let (read, draw) = chain.split_at_mut(i);
        pass(
            renderer,
            &read[i - 1],
            &mut draw[0],
            sizes[i],
            &programs.down,
        )?;
    }
    for i in (1..iterations).rev() {
        let (draw, read) = chain.split_at_mut(i + 1);
        pass(renderer, &read[0], &mut draw[i], sizes[i], &programs.up)?;
    }
    // The last pass, into the result over the region only.
    let mut out = match out {
        Some(o) => o,
        None => {
            let t: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, buffer(b.size))?;
            TextureRenderBuffer::from_texture(renderer, t, 1, Transform::Normal, None)
        }
    };
    let read = chain[1].clone();
    let rs = read.size();
    let r = shape.rounding;
    let full = Rectangle::from_size(b.size);
    let uniforms = [
        Uniform::new("offset", offset),
        Uniform::new("halfpixel", (0.5 / rs.w as f32, 0.5 / rs.h as f32)),
        Uniform::new("saturation", saturation),
        Uniform::new("modulation", shape.modulation),
        Uniform::new("size", (b.size.w as f32, b.size.h as f32)),
        Uniform::new("box", (r[0], r[1], r[2], r[3])),
        Uniform::new("radius", (r[4], r[5], r[6], r[7])),
        Uniform::new("noise", noise),
        Uniform::new("origin", (b.loc.x as f32, b.loc.y as f32)),
    ];
    out.render()
        .draw(|t: &mut GlesTexture| -> Result<_, GlesError> {
            let mut fb = renderer.bind(t)?;
            let mut frame = renderer.render(&mut fb, b.size, Transform::Normal)?;
            frame.clear(none, &[full])?;
            frame.render_texture_from_to(
                &read,
                Rectangle::from_size(rs.to_f64()),
                full,
                &shape.g,
                &[],
                Transform::Normal,
                1.0,
                Some(&programs.last),
                &uniforms,
            )?;
            let _ = frame.finish()?;
            Ok(vec![Rectangle::from_size(buffer(b.size))])
        })?;
    Ok((chain, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::wayland::compositor::RegionAttributes;

    #[test]
    fn strength_steps_follow_kwins_table() {
        // 2, 2, 5 and 6 steps over the four iterations.
        let near = |s: u32, (i, o): (usize, f32)| {
            let (si, so) = strength_value(s);
            assert!(si == i && (so - o).abs() < 1e-5, "{s}: {si} {so}");
        };
        near(15, (4, 8.0));
        near(1, (1, 1.5));
        near(4, (2, 3.0));
        near(5, (3, 2.6));
        near(9, (3, 5.0));
        near(10, (4, 3.0 + 5.0 / 6.0));
        // Out of range: the nearest end.
        assert_eq!(strength_value(0), strength_value(1));
        assert_eq!(strength_value(99), strength_value(15));
    }

    #[test]
    fn region_adds_and_subtracts_in_order() {
        let r = |x, y, w, h| Rectangle::<i32, Logical>::new((x, y).into(), (w, h).into());
        let attrs = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, r(0, 0, 100, 100)),
                (RectangleKind::Add, r(50, 50, 100, 100)),
                (RectangleKind::Subtract, r(0, 0, 10, 10)),
            ],
        };
        let out = rects(&attrs);
        let area: i32 = out.iter().map(|x| x.size.w * x.size.h).sum();
        assert_eq!(area, 100 * 100 + 100 * 100 - 50 * 50 - 10 * 10);
        for (i, a) in out.iter().enumerate() {
            for b in &out[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} {b:?}");
            }
        }
        assert!(!out.iter().any(|x| x.overlaps(r(0, 0, 10, 10))));
    }
}
