//! What each output shows, and the frame callbacks that follow a frame.
//!
//! Elements are listed top first, as the damage tracker wants them:
//! cursor and drag icon, overlay layer, popups of the bottom and background
//! layers, top layer, windows from the top of the stack (each with its
//! popups and title bar), bottom layer, background layer, clear colour.
//!
//! After a frame, every surface's primary output is updated from the
//! damage tracker's element states: a surface it skipped has none, and `send_frame` answers its
//! callbacks only when overdue by the keepalive period (K2).

use std::path::Path;
use std::time::Duration;

use caelum_config::{Config, Wallpaper};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::{
    AsRenderElements, Element, Id, Kind, RenderElementStates,
    default_primary_scanout_output_compare,
};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::{Bind, Color32F, ExportMem, ImportAll, ImportMem, Offscreen};
use smithay::desktop::utils::{
    send_frames_surface_tree, surface_primary_scanout_output,
    update_surface_primary_scanout_output, with_surfaces_surface_tree,
};
use smithay::desktop::{LayerSurface, PopupManager, Space, Window, layer_map_for_output};
use smithay::wayland::seat::WaylandFocus;
use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData};
use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::wlr_layer::Layer;

use crate::cursor::Cursor;
use crate::shell::decoration;
use crate::state::State;
use crate::wm::thumb::ThumbDraw;

smithay::backend::renderer::element::render_elements! {
    pub CaelumElement<R> where R: ImportAll + ImportMem + ThumbDraw;
    Surface = WaylandSurfaceRenderElement<R>,
    Solid = SolidColorRenderElement,
    Memory = MemoryRenderBufferRenderElement<R>,
    // The overview's thumbnails and zoom (`wm::render::rescale`).
    ScaledSurface = smithay::backend::renderer::element::utils::RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
    ScaledSolid = smithay::backend::renderer::element::utils::RescaleRenderElement<SolidColorRenderElement>,
    ScaledMemory = smithay::backend::renderer::element::utils::RescaleRenderElement<MemoryRenderBufferRenderElement<R>>,
    // A client surface clipped to its window's rounded bottom corners.
    Rounded = crate::wm::corners::Rounded<R>,
    // An X11 window's surface clipped to its bounding shape (`wm::shape`).
    Shaped = crate::wm::shape::Shaped<R>,
    ScaledRounded = smithay::backend::renderer::element::utils::RescaleRenderElement<crate::wm::corners::Rounded<R>>,
    // Switcher thumbnails: box-filtered window surfaces (`wm::thumb`).
    Thumb = crate::wm::thumb::Thumb,
    // Window effects: mapped, faded or tinted elements (`wm::fx`).
    Fx = crate::wm::fx::FxElement,
    // Any other element rescaled: effects and thumbnails under zoom or in
    // the overview, and rescaled elements zoomed (`wm::render::rescale`).
    Zoomed = smithay::backend::renderer::element::utils::RescaleRenderElement<crate::wm::render::Nested>,
    // A whole frame drawn smaller for a TV's overscan (`overscan.rs`).
    Overscan = smithay::backend::renderer::element::utils::RescaleRenderElement<crate::overscan::Boxed<R>>,
}

/// Frame callbacks of a hidden surface are answered at most this often (K2).
pub const KEEPALIVE: Duration = Duration::from_secs(1);
/// The throttle given to `send_frame`, a little under the keepalive period
/// so a timer firing on time always finds hidden surfaces overdue.
const THROTTLE: Duration = Duration::from_millis(990);

/// The read-only parts of the state a frame is built from.
pub struct Scene<'a> {
    pub space: &'a Space<Window>,
    pub config: &'a Config,
    pub active_window: Option<&'a Window>,
    pub pointer: Point<f64, Logical>,
    pub dnd_icon: Option<&'a WlSurface>,
    /// Window management: decoration caches, hover state, overview, zoom.
    pub wm: &'a crate::wm::Wm,
    /// The extra protocols' state (the session lock replaces the scene).
    pub protocols: &'a crate::protocols::Protocols,
    /// Rendered for a screenshot or a screen recording: windows hidden from
    /// them are left out (KWin's `FilteredSceneView`).
    pub capture: bool,
}

/// Disjoint borrows of the state for rendering.
pub struct Parts<'a> {
    pub backend: &'a mut crate::backend::Backend,
    pub scene: Scene<'a>,
    pub cursor: &'a mut Cursor,
    pub outputs: &'a mut Vec<crate::output::OutputState>,
}

/// The colour behind everything when nothing covers it.
pub fn clear_color(config: &Config) -> Color32F {
    match &config.desktop.wallpaper {
        Wallpaper::Color { color } => {
            let [r, g, b, _] = color.to_f32();
            Color32F::new(r, g, b, 1.0)
        }
        _ => Color32F::new(0.0, 0.0, 0.0, 1.0),
    }
}

type Elements = Vec<CaelumElement<GlesRenderer>>;

/// The layer-shell namespace of `caelum-wallpaper`'s surfaces.
const WALLPAPER_ENGINE: &str = "caelum-wallpaper-engine";

#[allow(clippy::too_many_arguments)]
fn layer_surface_only(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    out: &mut Elements,
    layer: &LayerSurface,
    loc: Point<i32, Physical>,
    geo: Rectangle<i32, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) {
    // In its effect: a client's slide (`slidingpopups`, `wm::effects`).
    if crate::wm::fx::layer_animates(scene, layer.wl_surface()) {
        crate::wm::fx::layer_surface_elements(renderer, scene, layer.wl_surface(), geo, out_geo, scale, out);
        return;
    }
    // `blendchanges` holds its old look (`wm::blend`).
    if crate::wm::fx::layer_blends(scene, layer.wl_surface()) {
        crate::wm::fx::layer_blend_elements(renderer, scene, layer.wl_surface(), loc, out_geo, scale, out);
        return;
    }
    out.extend(render_elements_from_surface_tree(
        renderer,
        layer.wl_surface(),
        loc,
        scale,
        1.0,
        Kind::Unspecified,
    ));
}

fn layer_popups_only(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    out: &mut Elements,
    layer: &LayerSurface,
    loc: Point<i32, Physical>,
    scale: Scale<f64>,
) {
    for (popup, offset) in PopupManager::popups_for_surface(layer.wl_surface()) {
        // `fadingpopups`: a panel's menu fades in and out.
        let alpha = crate::wm::fx::surface_opacity(scene, popup.wl_surface());
        if alpha <= 0.0 {
            continue;
        }
        let off = (offset - popup.geometry().loc).to_physical_precise_round(scale);
        out.extend(render_elements_from_surface_tree(
            renderer,
            popup.wl_surface(),
            loc + off,
            scale,
            alpha,
            Kind::Unspecified,
        ));
        out.extend(crate::protocols::shadow::layer_popup_shadow(
            renderer,
            &popup,
            loc + off,
            scale,
        ));
    }
}

/// Cursor (if `with_cursor` and the pointer is on this output) and drag icon.
pub(crate) fn pointer_elements(
    renderer: &mut GlesRenderer,
    out: &mut Elements,
    scene: &Scene,
    cursor: &mut Cursor,
    output_loc: Point<i32, Logical>,
    scale: Scale<f64>,
) {
    let pos = (scene.pointer - output_loc.to_f64()).to_physical(scale);
    // `shakecursor`: the arrow, magnified, in place of any shape.
    let shaken = (!matches!(cursor.status, CursorImageStatus::Hidden))
        .then(|| {
            crate::wm::shake::elements(
                renderer,
                &scene.wm.fx.shake,
                &scene.config.theme.cursor_theme,
                scene.config.theme.cursor_size,
                cursor,
                pos,
            )
        })
        .flatten();
    let drawn = shaken.is_some();
    out.extend(shaken.into_iter().flatten());
    match cursor.status.clone() {
        _ if drawn => {}
        CursorImageStatus::Hidden => {}
        CursorImageStatus::Named(icon) => {
            if let Some(img) = cursor.named(icon) {
                let loc = pos - img.hotspot.to_f64();
                match MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    loc,
                    &img.buffer,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                ) {
                    Ok(e) => out.push(e.into()),
                    Err(e) => tracing::warn!("cursor upload: {e}"),
                }
            }
        }
        CursorImageStatus::Surface(surface) => {
            let hotspot = with_states(&surface, |s| {
                s.data_map
                    .get::<CursorImageSurfaceData>()
                    .map(|d| d.lock().unwrap().hotspot)
            })
            .unwrap_or_default();
            let loc = (pos - hotspot.to_f64().to_physical(scale)).to_i32_round();
            out.extend(render_elements_from_surface_tree(
                renderer,
                &surface,
                loc,
                scale,
                1.0,
                Kind::Cursor,
            ));
        }
    }
    if let Some(icon) = scene.dnd_icon {
        out.extend(render_elements_from_surface_tree(
            renderer,
            icon,
            pos.to_i32_round(),
            scale,
            1.0,
            Kind::Unspecified,
        ));
    }
}

/// Everything `output` shows, top first, as captures see it (no
/// overscan).
pub fn output_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    cursor: &mut Cursor,
    output: &Output,
    with_cursor: bool,
) -> Elements {
    scene_elements(renderer, scene, cursor, output, with_cursor).0
}

/// What the display of `output` gets: [`output_elements`] drawn smaller
/// for its overscan, and how many of them, at the front, are there only
/// `with_cursor`: the pointer, the drag icon and the picker overlay.
pub fn output_elements_counted(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    cursor: &mut Cursor,
    output: &Output,
    with_cursor: bool,
) -> (Elements, usize) {
    let (mut out, extras) = scene_elements(renderer, scene, cursor, output, with_cursor);
    overscan(&mut out, scene, output, extras);
    (out, extras)
}

fn scene_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    cursor: &mut Cursor,
    output: &Output,
    with_cursor: bool,
) -> (Elements, usize) {
    let mut out = Elements::new();
    // Ghosts of layer surfaces need it before any window is drawn.
    scene.wm.fx.note_context(renderer);
    // A replica draws its source's scene for a view of the layout with
    // its own aspect ratio, black bars over what is beyond the source.
    let mirror = crate::mirror::view(scene.space, scene.config, output);
    let (out_geo, scale, here) = match &mirror {
        Some(m) => match scene.space.output_geometry(&m.source) {
            Some(src) => (m.geo, m.scale, src),
            None => return (out, 0),
        },
        None => match scene.space.output_geometry(output) {
            Some(g) => (g, Scale::from(output.current_scale().fractional_scale()), g),
            None => return (out, 0),
        },
    };
    let replica = output;
    let output = mirror.as_ref().map_or(output, |m| &m.source);
    if with_cursor && here.to_f64().contains(scene.pointer) {
        pointer_elements(renderer, &mut out, scene, cursor, out_geo.loc, scale);
    }
    if with_cursor {
        crate::protocols::picker::push_elements(
            &mut out,
            scene.protocols.picker.as_ref(),
            scene.pointer,
            out_geo,
            scale,
        );
    }
    let extras = out.len();
    // `kscreen`: the fade to black around DPMS, under the cursor only (a
    // cast without the pointer fades too).
    crate::wm::kscreen::push_elements(scene, output, out_geo, scale, &mut out);
    if scene.protocols.lock.is_active() {
        // On a replica the source's lock surface, where the source lands.
        let at = mirror.as_ref().map_or_else(Point::default, |m| m.inner.loc);
        crate::protocols::lock::push_elements(
            renderer,
            &mut out,
            &scene.protocols.lock,
            output,
            at,
            scale,
        );
        if let Some(m) = &mirror {
            let bars = crate::mirror::bars::<0>(replica, m.size, m.inner);
            out.splice(extras..extras, bars.into_iter().map(CaelumElement::from));
        }
        return (out, extras);
    }
    // `startupfeedback`: an application's icon bouncing by the pointer
    // (not over the lock screen). KWin paints it with the scene, so a cast
    // that leaves the pointer out or sends it as metadata still shows it.
    if here.to_f64().contains(scene.pointer)
        && !matches!(cursor.status, CursorImageStatus::Hidden)
    {
        crate::wm::startup::push_elements(renderer, scene, out_geo, scale, &mut out);
    }

    // Zoom (KWin's zoom effect) scales the whole layout about the pointer:
    // this output shows the region `p + (O - p) / z`, which
    // reaches into a neighbour unless the pointer is here, so the layer
    // surfaces of every output meeting it are drawn, at their place
    // relative to this one. Inside the overview zoom stays on the pointer's
    // output (the overview's own).
    let z = scene.wm.zoom();
    let zoomed = z > 1.0 && scene.wm.overview.is_none();
    let view = if zoomed {
        let p = scene.pointer;
        let o = out_geo.to_f64();
        Rectangle::new(
            p + (o.loc - p).downscale(z),
            o.size.downscale(z),
        )
        .to_i32_up()
    } else {
        out_geo
    };
    let maps: Vec<_> = scene
        .space
        .outputs()
        .filter(|o| {
            *o == output
                || (zoomed && scene.space.output_geometry(o).is_some_and(|g| g.overlaps(view)))
        })
        .filter_map(|o| {
            let offset = scene.space.output_geometry(o)?.loc - out_geo.loc;
            Some((layer_map_for_output(o), offset))
        })
        .collect();
    let layer_locs = |layer: Layer| {
        maps.iter().flat_map(move |(map, offset)| {
            let mut ls: Vec<&LayerSurface> = map.layers_on(layer).rev().collect();
            // The wallpaper engine draws above the shell's fallback
            // wallpaper, whichever mapped first (a stable sort: the rest
            // keep their order).
            if layer == Layer::Background {
                ls.sort_by_key(|l| l.namespace() != WALLPAPER_ENGINE);
            }
            ls.into_iter().filter_map(move |l| {
                let g = map.layer_geometry(l)?;
                let geo = Rectangle::new(g.loc + *offset + out_geo.loc, g.size);
                Some((l, (g.loc + *offset).to_physical_precise_round(scale), geo))
            })
        })
    };
    // The output locator's labels (an effect's, over everything) and the
    // on-screen message (an OSD window).
    crate::wm::osd::push_elements(renderer, scene, output, out_geo, scale, &mut out);
    // The screen edges' glow (KWin's overlay item, above the layers).
    crate::wm::screen_edges::glow_elements(renderer, &scene.wm.screen_edges, out_geo, scale, &mut out);
    // The Alt+Tab switcher, above every layer (KWin's TabBox is an OSD).
    crate::wm::switcher::push_elements(renderer, scene, output, out_geo, scale, &mut out);
    for (map, offset) in &maps {
        for l in map.layers_on(Layer::Overlay).rev() {
            let Some(g) = map.layer_geometry(l) else {
                continue;
            };
            // A shell popup, menu, OSD or logout screen in its effect.
            if crate::wm::fx::layer_animates(scene, l.wl_surface()) {
                let geo = Rectangle::new(g.loc + *offset + out_geo.loc, g.size);
                crate::wm::fx::layer_elements(
                    renderer,
                    scene,
                    l.wl_surface(),
                    geo,
                    out_geo,
                    scale,
                    &mut out,
                );
                continue;
            }
            let loc = (g.loc + *offset).to_physical_precise_round(scale);
            out.extend(
                AsRenderElements::<GlesRenderer>::render_elements::<
                    WaylandSurfaceRenderElement<GlesRenderer>,
                >(l, renderer, loc, scale, 1.0)
                .into_iter()
                .map(CaelumElement::from),
            );
        }
    }
    // Popups of the panels and of the lower layers (the desktop's menus) go
    // above windows (KWin's popup layer); panels and their popups are
    // hidden in the overview.
    let overview = scene
        .wm
        .overview
        .as_ref()
        .or(scene.wm.fx.overview_out.as_ref());
    let panel_layers = if overview.is_none() {
        &[Layer::Top, Layer::Bottom, Layer::Background][..]
    } else {
        &[Layer::Bottom, Layer::Background][..]
    };
    for &layer in panel_layers {
        for (l, loc, _) in layer_locs(layer) {
            layer_popups_only(renderer, scene, &mut out, l, loc, scale);
        }
    }
    // Panels: each at its place among the windows (`wm::stacking`), top
    // first.
    let mut panels = Vec::new();
    if overview.is_none() {
        for (l, loc, geo) in layer_locs(Layer::Top) {
            let mut e = Elements::new();
            layer_surface_only(renderer, scene, &mut e, l, loc, geo, out_geo, scale);
            panels.push((crate::wm::stacking::layer_stamp(l), e));
        }
        panels.sort_by_key(|(stamp, _)| std::cmp::Reverse(*stamp));
    }

    if let Some(ov) = overview {
        // The desktop grid draws the wallpaper in each desktop's cell (the
        // layer maps are locked here).
        let wallpapers: Vec<_> = if ov.grid {
            layer_locs(Layer::Background)
                .map(|(l, _, geo)| (l.wl_surface().clone(), geo))
                .collect()
        } else {
            Vec::new()
        };
        crate::wm::overview::elements(
            renderer,
            scene,
            ov,
            output,
            out_geo,
            scale,
            &wallpapers,
            &mut out,
        );
    } else {
        windows(renderer, scene, out_geo, view, scale, &mut out, &mut panels);
    }
    for (_, mut e) in panels {
        out.append(&mut e);
    }

    // The desktop: once per virtual desktop in view while one slides.
    for offset in crate::wm::slide::background_offsets(scene, out_geo) {
        let px = offset.to_physical_precise_round(scale);
        for layer in [Layer::Bottom, Layer::Background] {
            for (l, loc, mut geo) in layer_locs(layer) {
                geo.loc += offset;
                layer_surface_only(renderer, scene, &mut out, l, loc + px, geo, out_geo, scale);
            }
        }
    }
    drop(maps);
    let p = (scene.pointer - out_geo.loc.to_f64()).to_physical_precise_round(scale);
    if zoomed || here.to_f64().contains(scene.pointer) {
        crate::wm::render::zoom(&mut out, scene.wm, p);
    }
    if let Some(m) = &mirror {
        let bars = crate::mirror::bars::<0>(replica, m.size, m.inner);
        out.splice(extras..extras, bars.into_iter().map(CaelumElement::from));
    }
    (out, extras)
}

/// The whole frame of `output` drawn smaller for its overscan, if any.
fn overscan(out: &mut Elements, scene: &Scene, output: &Output, extras: usize) {
    let percent = scene.config.output(&output.name()).map_or(0, |c| c.overscan);
    if percent > 0
        && let Some(mode) = output.current_mode()
    {
        let size = output.current_transform().transform_size(mode.size);
        crate::overscan::apply(out, output, size, percent, extras);
    }
}

/// Every panel of `panels` (stamp and elements, top first) stamped above
/// `key`, moved to `out`.
fn panels_above(out: &mut Elements, panels: &mut Vec<(u64, Elements)>, key: u64) {
    let above = panels.iter().take_while(|(stamp, _)| *stamp > key).count();
    for (_, mut e) in panels.drain(..above) {
        out.append(&mut e);
    }
}

/// The windows of the space meeting `view` (the output, or what zoom shows
/// on it), top first, with decorations, the drag outline and the effects'
/// ghosts; each of `panels` (stamp and elements, top first) goes above
/// the windows whose key is below its stamp.
/// Hidden from screenshots and screen recordings.
fn hidden_from_capture(w: &Window) -> bool {
    crate::wm::WmData::get(w).exclude_from_capture.get()
}

fn windows(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    out_geo: Rectangle<i32, Logical>,
    view: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
    panels: &mut Vec<(u64, Elements)>,
) {
    use crate::wm::fx::{self, Drawn};
    let mut preview = crate::wm::render::preview(scene.wm, scene.config, out_geo, scale);
    let now = std::time::Instant::now();
    for drawn in fx::draw_order(scene, now, out_geo.size) {
        let (w, geo) = match drawn {
            Drawn::Window(w, geo) => (w, geo),
            Drawn::Ghost(i) => {
                // A closing window (or its popup) keeps its place relative
                // to the panels; a shell overlay's stays above them.
                let g = &scene.wm.fx.ghosts[i];
                if scene.capture
                    && matches!(&g.key, fx::Key::Window(w) if hidden_from_capture(w))
                {
                    continue;
                }
                match (&g.key, &g.place) {
                    (fx::Key::Window(w), _) | (_, fx::Place::Above(w)) => {
                        panels_above(out, panels, crate::wm::stacking::panel_key(w));
                    }
                    // The desktop held while the session quits.
                    (_, fx::Place::Bottom(_)) => panels_above(out, panels, 0),
                    _ => {}
                }
                fx::ghost_elements(renderer, scene, g, out_geo, scale, out);
                continue;
            }
        };
        let w = &w;
        // A screenshot leaves out its caller's windows (`kwin/shot.rs`),
        // and captures those hidden from them.
        if scene.protocols.kwin.hidden.contains(w) || (scene.capture && hidden_from_capture(w)) {
            continue;
        }
        panels_above(out, panels, crate::wm::stacking::panel_key(w));
        crate::wm::render::preview_before(out, &mut preview, scene.wm, w);
        // Unmapped by a null buffer (its toplevel not yet destroyed): no
        // surface, so nothing to draw, title bar included.
        if geo.size.w <= 0 || geo.size.h <= 0 {
            continue;
        }
        // The switcher's highlight: a window faded out costs nothing.
        let alpha = fx::alpha(scene, w, now);
        if alpha <= 0.0 {
            continue;
        }
        // Window effects (`wm::fx`) take their own path.
        if fx::animates(scene, w) {
            fx::window_elements(renderer, scene, w, geo, alpha as f64, out_geo, scale, out);
            continue;
        }
        let th = decoration::titlebar_height(scene.config, w);
        let frame = Rectangle::new(
            geo.loc - Point::from((0, th)),
            geo.size + Size::from((0, th)),
        );
        let shadow = if decoration::decorated(scene.config, w) {
            decoration::visual_margin()
        } else {
            crate::protocols::shadow::reach(w)
        };
        let bbox = scene
            .space
            .element_bbox(w)
            .unwrap_or(geo)
            .merge(frame)
            .merge(Rectangle::new(
                frame.loc - Point::from((shadow, shadow)),
                frame.size + Size::from((2 * shadow, 2 * shadow)),
            ));
        if !bbox.overlaps(view) {
            continue;
        }
        let render_loc =
            (geo.loc - w.geometry().loc - out_geo.loc).to_physical_precise_round(scale);
        // Popups with their client shadows (`protocols/shadow.rs`), then
        // the toplevel's own surfaces.
        let (popups, elements) =
            crate::protocols::shadow::window_elements(renderer, w, render_loc, scale, alpha);
        out.extend(popups);
        // Rounded bottom corners (`wm::corners`): the toplevel's surfaces,
        // subsurfaces included, are cut to the rounded frame; its popups
        // are not. KWin rounds the scaled radius.
        let radius = (decoration::bottom_radius(scene.config, w) as f64 * scale.x).round() as i32;
        let top = decoration::top_rounded(scene.config, w);
        let mut tree = Vec::new();
        if radius > 0
            && let Some(s) = w.wl_surface()
        {
            with_surfaces_surface_tree(&s, |s, _| tree.push(Id::from_wayland_resource(s)));
        }
        let frame_px = Rectangle::new(
            (frame.loc - out_geo.loc).to_physical_precise_round(scale),
            frame.size.to_physical_precise_round(scale),
        );
        // A shaped X11 window's surface is cut to its bounding shape
        // instead (`wm::shape`).
        let shape = crate::wm::shape::rects(w, scale)
            .zip(w.wl_surface().map(|s| Id::from_wayland_resource(&*s)));
        out.extend(elements.into_iter().filter_map(|e| {
            use crate::wm::corners::{Cut, Rounded, cut};
            if let Some((rects, id)) = &shape
                && e.id() == id
            {
                return Some(crate::wm::shape::Shaped::new(e, rects.clone(), scale).into());
            }
            let g = e.geometry(scale);
            match tree.contains(e.id()).then(|| cut(g, frame_px, radius, top)) {
                Some(Cut::Hidden) => None,
                Some(Cut::Rounded) => Some(Rounded::new(e, g, frame_px, radius, top).into()),
                Some(Cut::Plain) | None => Some(CaelumElement::from(e)),
            }
        }));
        if !decoration::decorated(scene.config, w) {
            out.extend(crate::protocols::shadow::toplevel_shadow(
                renderer, w, render_loc, scale, alpha,
            ));
        } else {
            let frame_loc = (frame.loc - out_geo.loc).to_physical_precise_round(scale);
            let active = scene.active_window == Some(w);
            out.extend(decoration::elements_faded(
                renderer,
                scene.config,
                scene.wm,
                w,
                frame_loc,
                scale,
                active,
                alpha,
            ));
        }
    }
    out.append(&mut preview);
}

/// Updates every surface's primary output from a frame's element states,
/// then sends frame callbacks for `output` (C2 + K2).
pub fn post_render(state: &mut State, output: &Output, states: &RenderElementStates) {
    let time = state.clock.now();
    // A turning output drew its surfaces offscreen (`wm::turn`).
    let turned = crate::wm::turn::presented(&state.wm.fx, output, states);
    let states = turned.as_ref().unwrap_or(states);
    let update = |surface: &WlSurface, data: &smithay::wayland::compositor::SurfaceData| {
        update_surface_primary_scanout_output(
            surface,
            output,
            data,
            states,
            default_primary_scanout_output_compare,
        );
    };
    // Every window, not only those on this output: one that left the output
    // must lose it as its primary output, or it would never count as hidden.
    for w in state.space.elements() {
        w.with_surfaces(update);
        if state.space.outputs_for_element(w).contains(output) {
            w.send_frame(output, time, Some(THROTTLE), surface_primary_scanout_output);
        }
    }
    // Window effects keep frames coming while they move (`wm::fx`).
    if state.wm_fx_frame() {
        state.queue_redraw(output);
    }
    // An animated cursor asks for a frame when its next image is due.
    state.cursor_schedule();
    let map = layer_map_for_output(output);
    for l in map.layers() {
        l.with_surfaces(update);
        l.send_frame(output, time, Some(THROTTLE), surface_primary_scanout_output);
    }
    drop(map);
    let extra = [
        match &state.cursor.status {
            CursorImageStatus::Surface(s) => Some(s.clone()),
            _ => None,
        },
        state.dnd_icon.clone(),
    ];
    for s in extra.iter().flatten() {
        with_surfaces_surface_tree(s, update);
        send_frames_surface_tree(
            s,
            output,
            time,
            Some(THROTTLE),
            surface_primary_scanout_output,
        );
    }
    state.background_after_render(output, states);
}

/// Arms the one-shot keepalive (K2) unless it is already armed: zero
/// wakeups while no hidden surface commits.
pub fn arm_keepalive(state: &mut State) {
    if state.keepalive.is_some() {
        return;
    }
    let token = state
        .loop_handle
        .insert_source(Timer::from_duration(KEEPALIVE), |_, _, state| {
            state.keepalive = None;
            keepalive_pass(state);
            TimeoutAction::Drop
        });
    match token {
        Ok(t) => state.keepalive = Some(t),
        Err(e) => tracing::warn!("keepalive timer: {e}"),
    }
}

/// Answers overdue frame callbacks of hidden surfaces without rendering.
fn keepalive_pass(state: &mut State) {
    let Some(output) = state.outputs.first().map(|o| o.output.clone()) else {
        return;
    };
    let time = state.clock.now();
    for w in state.all_windows() {
        w.send_frame(
            &output,
            time,
            Some(THROTTLE),
            surface_primary_scanout_output,
        );
    }
    for o in &state.outputs {
        for l in layer_map_for_output(&o.output).layers() {
            l.send_frame(
                &output,
                time,
                Some(THROTTLE),
                surface_primary_scanout_output,
            );
        }
    }
}

impl State {
    /// Every toplevel the compositor knows, mapped or not.
    pub fn all_windows(&self) -> impl Iterator<Item = &Window> {
        self.space
            .elements()
            .chain(self.pending_windows.iter())
            .chain(self.wm.unmapped_windows())
    }

    /// Splits the state into what a frame needs: the backend (for the
    /// renderer), the scene, the cursor and the per-output states.
    pub fn scene_parts(&mut self) -> Parts<'_> {
        let scene = Scene {
            space: &self.space,
            config: &self.config,
            active_window: self.active_window.as_ref(),
            pointer: self.pointer.current_location(),
            dnd_icon: self.dnd_icon.as_ref(),
            wm: &self.wm,
            protocols: &self.protocols,
            capture: false,
        };
        Parts {
            backend: &mut self.backend,
            scene,
            cursor: &mut self.cursor,
            outputs: &mut self.outputs,
        }
    }

    /// Queues a frame on the output under the pointer (cursor changes).
    /// Safe inside pointer callbacks: it does not lock the pointer.
    pub fn queue_redraw_pointer_output(&mut self) {
        if let Some(o) = self.cursor.output.clone() {
            self.queue_redraw(&o);
        }
    }

    /// Renders `output` from scratch into memory and writes it as a PNG,
    /// cropped to `crop` (global logical coordinates) when given.
    pub fn screenshot(
        &mut self,
        output: &Output,
        crop: Option<Rectangle<i32, Logical>>,
        path: &Path,
    ) -> Result<(), String> {
        let out_geo = self.space.output_geometry(output);
        let scale = output.current_scale().fractional_scale();
        // A replica (`mirror.rs`) is not in the layout: its whole mode.
        let size: Size<i32, Physical> = match out_geo {
            Some(g) => g.size.to_f64().to_physical(scale).to_i32_round(),
            None => {
                let mode = output.current_mode().ok_or("output has no mode")?;
                output.current_transform().transform_size(mode.size)
            }
        };
        let clear = clear_color(&self.config);
        let mut parts = self.scene_parts();
        parts.scene.capture = true;
        let renderer = parts.backend.renderer();
        let elements = output_elements(renderer, &parts.scene, parts.cursor, output, false);
        // Screenshots are sRGB: described surfaces are converted to it.
        let elements =
            crate::protocols::blur::manage(renderer, &parts.scene, output, None, elements, clear);
        let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
        let mut texture: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, buffer_size)
            .map_err(|e| format!("offscreen buffer: {e}"))?;
        let mut fb = renderer
            .bind(&mut texture)
            .map_err(|e| format!("binding offscreen buffer: {e}"))?;
        let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
        tracker
            .render_output(renderer, &mut fb, 0, &elements, clear)
            .map_err(|e| format!("rendering: {e:?}"))?;
        let region = match crop {
            Some(c) => {
                let out_geo = out_geo.ok_or("region is off the output")?;
                let local = Rectangle::new(c.loc - out_geo.loc, c.size)
                    .intersection(Rectangle::from_size(out_geo.size))
                    .ok_or("region is off the output")?;
                local
                    .to_f64()
                    .to_physical(scale)
                    .to_i32_round()
                    .to_logical(1)
                    .to_buffer(1, Transform::Normal, &size.to_logical(1))
            }
            None => Rectangle::from_size(buffer_size),
        };
        let mapping = renderer
            .copy_framebuffer(&fb, region, Fourcc::Abgr8888)
            .map_err(|e| format!("reading back: {e}"))?;
        drop(fb);
        let pixels = renderer
            .map_texture(&mapping)
            .map_err(|e| format!("mapping: {e}"))?;
        write_png(path, region.size.w as u32, region.size.h as u32, pixels)
    }
}

/// Writes tightly packed RGBA8 pixels (`Abgr8888` in memory order) as PNG.
/// Every window waits for this, so the file is a quick one, not a small one.
pub(crate) fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().map_err(|e| format!("png: {e}"))?;
    writer
        .write_image_data(&rgba[..(w * h * 4) as usize])
        .map_err(|e| format!("png: {e}"))?;
    writer.finish().map_err(|e| format!("png: {e}"))
}
