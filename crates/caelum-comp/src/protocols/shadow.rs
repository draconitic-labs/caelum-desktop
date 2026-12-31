//! KDE's shadow protocol (`org_kde_kwin_shadow_manager` v2), with KWin's
//! semantics. Breeze gives every Qt menu, combo-box list, tooltip and
//! detached dock widget its shadow through it (KWindowShadow).
//!
//! The client attaches eight shm tiles and four offsets to a shadow object
//! and commits it; `create` and `unset` set the surface's shadow, applied
//! at the next `wl_surface.commit`, when the tiles are copied (KWin's
//! `Shadow::init`). The tiles are drawn as KWin's `ShadowItem` draws them:
//! around the window's frame grown by the offsets, corners at their own
//! size, edges stretched along the frame, overlapping tiles split at the
//! midpoint (`Shadow` in
//! `proofs/KwinProtocols.lean`). Not drawn for windows Caelum
//! decorates (the decoration's shadow wins, as in KWin), for maximized and
//! fullscreen windows, or below 5 px.

use std::sync::Mutex;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::utils::bbox_from_surface_tree;
use smithay::desktop::{PopupKind, PopupManager, Window, WindowSurface};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{Cacheable, add_post_commit_hook, with_states};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shm::with_buffer_contents;
use wayland_protocols_plasma::shadow::server::org_kde_kwin_shadow::{self, OrgKdeKwinShadow};
use wayland_protocols_plasma::shadow::server::org_kde_kwin_shadow_manager::{
    self, OrgKdeKwinShadowManager,
};

use crate::render::CaelumElement;
use crate::state::State;
use crate::wm::{Layout, WmData};

/// The tiles in KWin's order (`Shadow::ShadowElements`).
const TOP: usize = 0;
const TOP_RIGHT: usize = 1;
const RIGHT: usize = 2;
const BOTTOM_RIGHT: usize = 3;
const BOTTOM: usize = 4;
const BOTTOM_LEFT: usize = 5;
const LEFT: usize = 6;
const TOP_LEFT: usize = 7;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, OrgKdeKwinShadowManager, _>(2, ());
}

/// A shadow object: what the client attached since its last `commit`, and
/// what it committed (KWin's `ShadowInterfacePrivate`).
#[derive(Debug, Default)]
pub struct ShadowObject(Mutex<Obj>);

#[derive(Debug, Default)]
struct Obj {
    pending: [Option<WlBuffer>; 8],
    /// The offsets set since the last commit; unset ones are zero (KWin's
    /// `Commit::offset` starts as empty margins).
    pending_offset: Option<[f64; 4]>,
    current: [Option<WlBuffer>; 8],
    /// Left, top, right, bottom.
    offset: [f64; 4],
}

/// The surface's shadow object, double-buffered (KWin's
/// `SurfaceState::shadow`). `generation` counts `create`/`unset`, so the
/// commit hook sees when the committed state changed.
#[derive(Debug, Default, Clone)]
struct Slot {
    generation: u64,
    shadow: Option<OrgKdeKwinShadow>,
}

impl Cacheable for Slot {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

/// What a surface commit made of its shadow: the copied tiles.
#[derive(Debug, Default)]
struct Applied {
    generation: u64,
    shadow: Option<Tiles>,
}

/// A committed shadow: each tile copied (one buffer pixel is one logical
/// pixel; Breeze draws its tiles at device pixel ratio 1 and leaves the
/// scaling to the compositor), and the offsets rounded as KWin's
/// `QMarginsF::toMargins` does.
#[derive(Debug, Clone)]
struct Tiles {
    tiles: [Option<MemoryRenderBuffer>; 8],
    sizes: [Size<i32, Logical>; 8],
    /// Left, top, right, bottom.
    offset: [i32; 4],
}

/// Copies an shm buffer into a texture source; `None` for other buffers or
/// formats (KWin reads shm buffers only).
fn copy_tile(buffer: &WlBuffer) -> Option<(MemoryRenderBuffer, Size<i32, Logical>)> {
    with_buffer_contents(buffer, |ptr, len, data| {
        let format = match data.format {
            wl_shm::Format::Argb8888 => Fourcc::Argb8888,
            wl_shm::Format::Xrgb8888 => Fourcc::Xrgb8888,
            _ => return None,
        };
        let (w, h, stride) = (data.width, data.height, data.stride);
        if w <= 0 || h <= 0 || stride < w * 4 {
            return None;
        }
        let start = usize::try_from(data.offset).ok()?;
        let end = start.checked_add(stride as usize * h as usize)?;
        if end > len {
            return None;
        }
        // SAFETY: `ptr` and `len` describe the pool's mapping, valid for
        // the closure; the range was checked against `len` above.
        let pool = unsafe { std::slice::from_raw_parts(ptr, len) };
        let mut bytes = Vec::with_capacity(w as usize * h as usize * 4);
        for row in pool[start..end].chunks_exact(stride as usize) {
            bytes.extend_from_slice(&row[..w as usize * 4]);
        }
        let buf =
            MemoryRenderBuffer::from_slice(&bytes, format, (w, h), 1, Transform::Normal, None);
        Some((buf, Size::from((w, h))))
    })
    .ok()
    .flatten()
}

impl Tiles {
    fn copy(shadow: &OrgKdeKwinShadow) -> Option<Tiles> {
        let obj = shadow.data::<ShadowObject>()?.0.lock().unwrap();
        let mut tiles: [Option<MemoryRenderBuffer>; 8] = Default::default();
        let mut sizes = [Size::default(); 8];
        for (i, buffer) in obj.current.iter().enumerate() {
            if let Some((buf, size)) = buffer.as_ref().and_then(copy_tile) {
                tiles[i] = Some(buf);
                sizes[i] = size;
            }
        }
        Some(Tiles {
            tiles,
            sizes,
            offset: obj.offset.map(|o| o.round() as i32),
        })
    }
}

/// Post-commit hook: copies the tiles when the committed shadow changed.
fn committed(_: &mut State, _: &DisplayHandle, surface: &WlSurface) {
    with_states(surface, |states| {
        let slot = states.cached_state.get::<Slot>().current().clone();
        let applied = states
            .data_map
            .get::<Mutex<Applied>>()
            .expect("inserted with the hook");
        let mut applied = applied.lock().unwrap();
        if applied.generation != slot.generation {
            applied.generation = slot.generation;
            applied.shadow = slot.shadow.as_ref().and_then(Tiles::copy);
        }
    });
}

/// Sets `surface`'s pending shadow (`create`, `unset`).
fn set_pending(surface: &WlSurface, shadow: Option<OrgKdeKwinShadow>) {
    let first = with_states(surface, |states| {
        let mut cached = states.cached_state.get::<Slot>();
        let pending = cached.pending();
        pending.generation += 1;
        pending.shadow = shadow;
        states
            .data_map
            .insert_if_missing_threadsafe(|| Mutex::new(Applied::default()))
    });
    if first {
        add_post_commit_hook::<State, _>(surface, committed);
    }
}

/// An axis-aligned rectangle in integer logical coordinates, as `(x0, y0,
/// x1, y1)`; valid when it has positive width and height (`QRectF::isValid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct R {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl R {
    fn new(x: i32, y: i32, w: i32, h: i32) -> R {
        R {
            x0: x,
            y0: y,
            x1: x + w,
            y1: y + h,
        }
    }

    fn valid(&self) -> bool {
        self.x1 > self.x0 && self.y1 > self.y0
    }

    fn w(&self) -> i32 {
        self.x1 - self.x0
    }

    fn h(&self) -> i32 {
        self.y1 - self.y0
    }
}

/// KWin's `distributeHorizontally`/`distributeVertically` on one axis, in
/// integers: overlapping tiles meet at the floored midpoint of their
/// overlap. KWin works in reals and meets at the exact midpoint; the floor
/// moves the seam by at most half a logical pixel and, unlike halving
/// twice, never leaves the tiles overlapping (`Shadow.meet_int`).
fn distribute(a1: &mut i32, b0: &mut i32, a0: i32, b1: i32) {
    if *a1 > *b0 {
        let hi = (*a1).min(b1);
        let lo = a0.max(*b0);
        let m = lo + (hi - lo).div_euclid(2);
        *a1 = m;
        *b0 = m;
    }
}

/// One quad: where it goes (relative to the frame's top-left) and which
/// part of which tile it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Quad {
    tile: usize,
    dst: R,
    src: R,
}

/// KWin's `ShadowItem::buildQuads` for a frame of `size` and the tiles'
/// `sizes` and `offset`, in frame coordinates.
fn quads(size: Size<i32, Logical>, sizes: &[Size<i32, Logical>; 8], offset: [i32; 4]) -> Vec<Quad> {
    if size.w < 5 || size.h < 5 {
        return Vec::new();
    }
    let s = |i: usize| sizes[i];
    let empty = |i: usize| s(i).w <= 0 || s(i).h <= 0;
    let ml = s(TOP_LEFT).w.max(s(LEFT).w).max(s(BOTTOM_LEFT).w);
    let mt = s(TOP_LEFT).h.max(s(TOP).h).max(s(TOP_RIGHT).h);
    let mr = s(TOP_RIGHT).w.max(s(RIGHT).w).max(s(BOTTOM_RIGHT).w);
    let mb = s(BOTTOM_RIGHT).h.max(s(BOTTOM).h).max(s(BOTTOM_LEFT).h);
    let [ol, ot, or, ob] = offset;
    let outer = R {
        x0: -ol,
        y0: -ot,
        x1: size.w + or,
        y1: size.h + ob,
    };
    let corner = |i: usize, right: bool, bottom: bool| {
        if empty(i) {
            let x = if right { outer.x1 - mr } else { outer.x0 + ml };
            let y = if bottom { outer.y1 - mb } else { outer.y0 + mt };
            R::new(x, y, 0, 0)
        } else {
            let x = if right { outer.x1 - s(i).w } else { outer.x0 };
            let y = if bottom { outer.y1 - s(i).h } else { outer.y0 };
            R::new(x, y, s(i).w, s(i).h)
        }
    };
    let mut tl = corner(TOP_LEFT, false, false);
    let mut tr = corner(TOP_RIGHT, true, false);
    let mut br = corner(BOTTOM_RIGHT, true, true);
    let mut bl = corner(BOTTOM_LEFT, false, true);
    distribute(&mut tl.x1, &mut tr.x0, tl.x0, tr.x1);
    distribute(&mut bl.x1, &mut br.x0, bl.x0, br.x1);
    distribute(&mut tl.y1, &mut bl.y0, tl.y0, bl.y1);
    distribute(&mut tr.y1, &mut br.y0, tr.y0, br.y1);

    let mut out = Vec::with_capacity(8);
    // Corners show their outer part: the part nearest the outer corner.
    for (i, r, right, bottom) in [
        (TOP_LEFT, tl, false, false),
        (TOP_RIGHT, tr, true, false),
        (BOTTOM_RIGHT, br, true, true),
        (BOTTOM_LEFT, bl, false, true),
    ] {
        if r.valid() {
            let sx = if right { s(i).w - r.w() } else { 0 };
            let sy = if bottom { s(i).h - r.h() } else { 0 };
            out.push(Quad {
                tile: i,
                dst: r,
                src: R::new(sx, sy, r.w(), r.h()),
            });
        }
    }

    let mut top = R {
        x0: tl.x1,
        y0: outer.y0,
        x1: tr.x0,
        y1: outer.y0 + s(TOP).h,
    };
    let mut right = R {
        x0: outer.x1 - s(RIGHT).w,
        y0: tr.y1,
        x1: outer.x1,
        y1: br.y0,
    };
    let mut bottom = R {
        x0: bl.x1,
        y0: outer.y1 - s(BOTTOM).h,
        x1: br.x0,
        y1: outer.y1,
    };
    let mut left = R {
        x0: outer.x0,
        y0: tl.y1,
        x1: outer.x0 + s(LEFT).w,
        y1: bl.y0,
    };
    distribute(&mut left.x1, &mut right.x0, left.x0, right.x1);
    distribute(&mut top.y1, &mut bottom.y0, top.y0, bottom.y1);
    // Edges are stretched along the frame and cut across it, keeping the
    // outer part.
    if top.valid() {
        out.push(Quad {
            tile: TOP,
            dst: top,
            src: R::new(0, 0, s(TOP).w, top.h()),
        });
    }
    if right.valid() {
        out.push(Quad {
            tile: RIGHT,
            dst: right,
            src: R::new(s(RIGHT).w - right.w(), 0, right.w(), s(RIGHT).h),
        });
    }
    if bottom.valid() {
        out.push(Quad {
            tile: BOTTOM,
            dst: bottom,
            src: R::new(0, s(BOTTOM).h - bottom.h(), s(BOTTOM).w, bottom.h()),
        });
    }
    if left.valid() {
        out.push(Quad {
            tile: LEFT,
            dst: left,
            src: R::new(0, 0, left.w(), s(LEFT).h),
        });
    }
    out
}

/// The client shadow of `surface` around a frame of `size` whose top-left
/// is at `origin` (physical, output-relative), as render elements.
fn surface_shadow(
    renderer: &mut GlesRenderer,
    surface: &WlSurface,
    origin: Point<f64, Physical>,
    size: Size<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let Some(tiles) = with_states(surface, |states| {
        states
            .data_map
            .get::<Mutex<Applied>>()
            .and_then(|a| a.lock().unwrap().shadow.clone())
    }) else {
        return Vec::new();
    };
    tile_elements(renderer, &tiles, origin, size, scale, alpha)
}

/// `tiles` around a frame of `size` whose top-left is at `origin`.
fn tile_elements(
    renderer: &mut GlesRenderer,
    tiles: &Tiles,
    origin: Point<f64, Physical>,
    size: Size<i32, Logical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let mut out = Vec::new();
    for q in quads(size, &tiles.sizes, tiles.offset) {
        let Some(buf) = &tiles.tiles[q.tile] else {
            continue;
        };
        let loc = origin
            + Point::<i32, Logical>::from((q.dst.x0, q.dst.y0))
                .to_f64()
                .to_physical(scale);
        let src = Rectangle::<f64, Logical>::new(
            (q.src.x0 as f64, q.src.y0 as f64).into(),
            (q.src.w() as f64, q.src.h() as f64).into(),
        );
        match MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            loc,
            buf,
            Some(alpha),
            Some(src),
            Some((q.dst.w(), q.dst.h()).into()),
            Kind::Unspecified,
        ) {
            Ok(e) => out.push(e.into()),
            Err(e) => tracing::warn!("shadow tile upload: {e}"),
        }
    }
    out
}

/// A popup's window geometry: what the client set, else its surfaces'
/// bounding box (xdg-shell's default, which KWin follows; Smithay's
/// `PopupKind::geometry` gives an empty rectangle instead).
fn popup_geometry(popup: &PopupKind) -> Rectangle<i32, Logical> {
    let geo = popup.geometry();
    if geo.size.is_empty() {
        bbox_from_surface_tree(popup.wl_surface(), (0, 0))
    } else {
        geo
    }
}

/// How far `w`'s own client shadow reaches beyond its frame (the largest
/// offset), for culling.
pub fn reach(w: &Window) -> i32 {
    let Some(surface) = w.wl_surface() else {
        return 0;
    };
    with_states(&surface, |states| {
        states
            .data_map
            .get::<Mutex<Applied>>()
            .and_then(|a| a.lock().unwrap().shadow.as_ref().map(|t| t.offset))
            .map_or(0, |o| o.into_iter().max().unwrap_or(0).max(0))
    })
}

/// A window's surfaces as `windows()` draws them: its popups, top first,
/// each above its client shadow; then the toplevel's own surfaces (for the
/// rounded corners in `render.rs`). Equal to Smithay's
/// `AsRenderElements for Window` plus the popup shadows.
pub fn window_elements(
    renderer: &mut GlesRenderer,
    w: &Window,
    location: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> (
    Vec<CaelumElement<GlesRenderer>>,
    Vec<WaylandSurfaceRenderElement<GlesRenderer>>,
) {
    use smithay::backend::renderer::element::AsRenderElements;
    let WindowSurface::Wayland(toplevel) = w.underlying_surface() else {
        return (
            Vec::new(),
            w.render_elements(renderer, location, scale, alpha),
        );
    };
    let surface = toplevel.wl_surface();
    let mut popups = Vec::new();
    for (popup, popup_offset) in PopupManager::popups_for_surface(surface) {
        let offset = (w.geometry().loc + popup_offset - popup.geometry().loc)
            .to_physical_precise_round(scale);
        let pgeo = popup_geometry(&popup);
        let at = location + offset;
        popups.extend(
            render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                popup.wl_surface(),
                at,
                scale,
                alpha,
                Kind::Unspecified,
            )
            .into_iter()
            .map(CaelumElement::from),
        );
        let origin = at.to_f64() + pgeo.loc.to_f64().to_physical(scale);
        popups.extend(surface_shadow(
            renderer,
            popup.wl_surface(),
            origin,
            pgeo.size,
            scale,
            alpha,
        ));
    }
    let own = render_elements_from_surface_tree(
        renderer,
        surface,
        location,
        scale,
        alpha,
        Kind::Unspecified,
    );
    (popups, own)
}

/// The client shadow of a toplevel Caelum does not decorate, drawn under
/// it; nothing when maximized or fullscreen (KWin's
/// `wantsShadowToBeRendered`).
pub fn toplevel_shadow(
    renderer: &mut GlesRenderer,
    w: &Window,
    location: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let data = WmData::get(w);
    if data.fullscreen.get() || data.layout.get() == Layout::Maximized {
        return Vec::new();
    }
    let Some(surface) = w.wl_surface() else {
        return Vec::new();
    };
    let geo = w.geometry();
    let origin = location.to_f64() + geo.loc.to_f64().to_physical(scale);
    surface_shadow(renderer, &surface, origin, geo.size, scale, alpha)
}

/// The client shadow of a layer surface's popup whose surface is at `at`,
/// to be drawn right under the popup.
pub fn layer_popup_shadow(
    renderer: &mut GlesRenderer,
    popup: &PopupKind,
    at: Point<i32, Physical>,
    scale: Scale<f64>,
) -> Vec<CaelumElement<GlesRenderer>> {
    popup_shadow(renderer, popup, at, scale, 1.0)
}

/// The client shadow of a popup whose surface is at `at`, with `alpha`.
pub fn popup_shadow(
    renderer: &mut GlesRenderer,
    popup: &PopupKind,
    at: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let pgeo = popup_geometry(popup);
    let origin = at.to_f64() + pgeo.loc.to_f64().to_physical(scale);
    surface_shadow(
        renderer,
        popup.wl_surface(),
        origin,
        pgeo.size,
        scale,
        alpha,
    )
}

/// A client shadow kept for a closing window's or popup's ghost
/// (`wm::fx::Snapshot`): its tiles, and the frame they surround (global
/// logical) when the ghost was taken.
#[derive(Debug, Clone)]
pub struct Kept {
    tiles: Tiles,
    pub frame: Rectangle<f64, Logical>,
}

fn kept_of(surface: &WlSurface, frame: Rectangle<f64, Logical>) -> Option<Kept> {
    let tiles = with_states(surface, |states| {
        states
            .data_map
            .get::<Mutex<Applied>>()
            .and_then(|a| a.lock().unwrap().shadow.clone())
    })?;
    Some(Kept { tiles, frame })
}

/// The shadow `w` (window geometry at `geo`, global logical) shows now, for
/// its ghost: none where [`toplevel_shadow`] draws none, or when Caelum
/// draws a decoration (the decoration's shadow is the one then).
pub fn kept(
    config: &caelum_config::Config,
    w: &Window,
    geo: Rectangle<i32, Logical>,
) -> Option<Kept> {
    let data = WmData::get(w);
    if data.fullscreen.get()
        || data.layout.get() == Layout::Maximized
        || crate::shell::decoration::decorated(config, w)
    {
        return None;
    }
    let surface = w.wl_surface()?;
    kept_of(&surface, geo.to_f64())
}

/// The shadow a popup (its surface's origin at `origin`, global logical)
/// shows now, for its ghost.
pub fn kept_popup(popup: &PopupKind, origin: Point<f64, Logical>) -> Option<Kept> {
    let pgeo = popup_geometry(popup);
    let frame = Rectangle::new(origin + pgeo.loc.to_f64(), pgeo.size.to_f64());
    kept_of(popup.wl_surface(), frame)
}

/// A kept shadow drawn around its frame with the top-left at `at`
/// (physical, output-relative).
pub fn kept_elements(
    renderer: &mut GlesRenderer,
    kept: &Kept,
    at: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let size = kept.frame.size.to_i32_round();
    tile_elements(renderer, &kept.tiles, at.to_f64(), size, scale, alpha)
}

impl GlobalDispatch<OrgKdeKwinShadowManager, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<OrgKdeKwinShadowManager>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<OrgKdeKwinShadowManager, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &OrgKdeKwinShadowManager,
        request: org_kde_kwin_shadow_manager::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use org_kde_kwin_shadow_manager::Request;
        match request {
            Request::Create { id, surface } => {
                let shadow = data_init.init(id, ShadowObject::default());
                set_pending(&surface, Some(shadow));
            }
            Request::Unset { surface } => set_pending(&surface, None),
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<OrgKdeKwinShadow, ShadowObject> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &OrgKdeKwinShadow,
        request: org_kde_kwin_shadow::Request,
        data: &ShadowObject,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use org_kde_kwin_shadow::Request;
        let mut obj = data.0.lock().unwrap();
        let mut attach = |i: usize, buffer: WlBuffer| obj.pending[i] = Some(buffer);
        match request {
            Request::AttachTop { buffer } => attach(TOP, buffer),
            Request::AttachTopRight { buffer } => attach(TOP_RIGHT, buffer),
            Request::AttachRight { buffer } => attach(RIGHT, buffer),
            Request::AttachBottomRight { buffer } => attach(BOTTOM_RIGHT, buffer),
            Request::AttachBottom { buffer } => attach(BOTTOM, buffer),
            Request::AttachBottomLeft { buffer } => attach(BOTTOM_LEFT, buffer),
            Request::AttachLeft { buffer } => attach(LEFT, buffer),
            Request::AttachTopLeft { buffer } => attach(TOP_LEFT, buffer),
            Request::SetLeftOffset { offset } => {
                obj.pending_offset.get_or_insert_default()[0] = offset
            }
            Request::SetTopOffset { offset } => {
                obj.pending_offset.get_or_insert_default()[1] = offset
            }
            Request::SetRightOffset { offset } => {
                obj.pending_offset.get_or_insert_default()[2] = offset
            }
            Request::SetBottomOffset { offset } => {
                obj.pending_offset.get_or_insert_default()[3] = offset
            }
            Request::Commit => {
                let obj = &mut *obj;
                for (cur, pending) in obj.current.iter_mut().zip(obj.pending.iter_mut()) {
                    if let Some(b) = pending.take() {
                        *cur = Some(b);
                    }
                }
                if let Some(o) = obj.pending_offset.take() {
                    obj.offset = o;
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Breeze's menu shadow at its default size: corners 25×25, edges
    /// 1 px along the frame, offsets 12/8/12/16 (made up, but shaped
    /// like Breeze's: larger at the bottom).
    fn breeze() -> ([Size<i32, Logical>; 8], [i32; 4]) {
        let c = Size::from((25, 25));
        let mut s = [c; 8];
        s[TOP] = Size::from((1, 25));
        s[BOTTOM] = Size::from((1, 25));
        s[LEFT] = Size::from((25, 1));
        s[RIGHT] = Size::from((25, 1));
        (s, [12, 8, 12, 16])
    }

    fn overlaps(a: &R, b: &R) -> bool {
        a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
    }

    #[test]
    fn eight_quads_in_the_ring_without_overlap() {
        let (s, o) = breeze();
        let q = quads(Size::from((200, 120)), &s, o);
        assert_eq!(q.len(), 8);
        let outer = R {
            x0: -12,
            y0: -8,
            x1: 212,
            y1: 136,
        };
        for (i, a) in q.iter().enumerate() {
            assert!(a.dst.x0 >= outer.x0 && a.dst.x1 <= outer.x1);
            assert!(a.dst.y0 >= outer.y0 && a.dst.y1 <= outer.y1);
            for b in &q[i + 1..] {
                assert!(!overlaps(&a.dst, &b.dst), "{a:?} {b:?}");
            }
        }
        // The top edge spans between the corners, stretched from 1 px.
        let top = q.iter().find(|q| q.tile == TOP).unwrap();
        assert_eq!((top.dst.x0, top.dst.x1), (-12 + 25, 212 - 25));
        assert_eq!(top.src, R::new(0, 0, 1, 25));
    }

    #[test]
    fn small_window_splits_corners_at_the_midpoint() {
        let (s, o) = breeze();
        // 20 wide: the outer rect is 44 wide, corners 25 each overlap by 6.
        let q = quads(Size::from((20, 100)), &s, o);
        let tl = q.iter().find(|q| q.tile == TOP_LEFT).unwrap();
        let tr = q.iter().find(|q| q.tile == TOP_RIGHT).unwrap();
        assert_eq!(tl.dst.x1, tr.dst.x0);
        assert_eq!(tl.dst.x1, -12 + 22);
        // The right corner keeps its outer (right) part.
        assert_eq!(tr.src.x0, 25 - tr.dst.w());
        // No top edge between them.
        assert!(q.iter().all(|q| q.tile != TOP));
        for (i, a) in q.iter().enumerate() {
            for b in &q[i + 1..] {
                assert!(!overlaps(&a.dst, &b.dst), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn odd_overlap_still_meets() {
        let (mut a1, mut b0) = (25, 18);
        distribute(&mut a1, &mut b0, 0, 43);
        assert_eq!(a1, b0);
        assert_eq!(a1, 21);
    }

    #[test]
    fn tiny_windows_have_no_shadow() {
        let (s, o) = breeze();
        assert!(quads(Size::from((4, 100)), &s, o).is_empty());
        assert!(quads(Size::from((100, 4)), &s, o).is_empty());
    }
}
