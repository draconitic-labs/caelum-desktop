//! The capture engine behind wlr-screencopy, ext-image-copy-capture and
//! screen casts.
//!
//! A *mirror* is an offscreen copy of one source (an output or a window's
//! contents), with or without the pointer, kept by its own damage tracker:
//! rendering it redraws only what changed since its last render and yields
//! exactly that damage. Every consumer of a mirror (a screencopy client, an
//! image-copy session, a cast) accumulates the damage of each render since
//! its own last copy, and a copy moves only what the consumer lacks
//! (client damage plus frame damage, S1/S3): a GPU blit into a DMA-BUF, or a
//! readback of the damaged rectangles into shared memory.
//!
//! Mirrors render lazily: only when a consumer waits for a frame (a pending
//! copy, a streaming cast), at the repaint of an output the source is on.
//! A still screen costs nothing (P6). GPU work is never waited for on the
//! event loop: each copy ends with a fence whose sync_file is polled by
//! calloop, and the consumer is answered when it signals.

use std::cell::RefCell;
use std::rc::Rc;

use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::{Buffer, Fourcc};
use smithay::backend::drm::Framebuffer;
use smithay::backend::drm::compositor::RenderFrameResult;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{
    AsRenderElements, Element, Id, RenderElementPresentationState, RenderElementState,
};
use smithay::backend::renderer::gles::{GlesMapping, GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, Blit, BlitFrame, Color32F, ExportMem, Frame, Offscreen, Renderer, TextureFilter,
};
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::utils::{Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::shm::with_buffer_contents_mut;

use crate::color::Managed;
use crate::render::{CaelumElement, clear_color, output_elements};
use crate::state::State;

/// A rectangle in a mirror's physical pixels.
pub type Rect = Rectangle<i32, Physical>;

/// What a mirror shows.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceKey {
    Output(Output),
    /// A window's contents (its surface tree at its window geometry), by id.
    Window(u64),
}

/// One source rendered offscreen (see the module comment).
pub struct Mirror {
    pub key: SourceKey,
    pub cursor: bool,
    texture: GlesTexture,
    tracker: OutputDamageTracker,
    pub size: Size<i32, Physical>,
    scale: f64,
    /// Never rendered: the next render is whole.
    fresh: bool,
    /// Filled from the composed frame since its consumers last heard: the
    /// damage, which the next [`State::mirror_render`] reports instead of
    /// rendering.
    filled: Option<Vec<Rect>>,
}

impl Mirror {
    pub fn texture_mut(&mut self) -> &mut GlesTexture {
        &mut self.texture
    }

    /// Records a fill from the composed frame. A failed one leaves pixels
    /// the tracker believes current, so the next render is whole.
    fn note_fill(&mut self, damage: Vec<Rect>, ok: bool) {
        if ok {
            self.fresh = false;
            self.filled.get_or_insert_with(Vec::new).extend(damage);
        } else {
            self.fresh = true;
            self.filled = None;
        }
    }
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirror")
            .field("key", &self.key)
            .field("cursor", &self.cursor)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Where a copy goes.
pub enum Dst {
    /// A client's `wl_buffer` (shared memory or DMA-BUF).
    Buffer(WlBuffer),
    /// A cast's DMA-BUF.
    Dmabuf(Dmabuf),
    /// A cast's shared memory (`stride` bytes per row).
    Memory(Rc<RefCell<caelum_screencast::Shm>>, u32),
}

/// What to do once a copy is on the GPU's far side.
pub enum Done {
    Wlr(super::screencopy::Finish),
    Ext(super::image_copy::Finish),
    Cast(super::cast::Finish),
}

/// Shared memory to fill from a readback once the GPU is done.
enum ShmDst {
    Buffer(WlBuffer),
    Memory(Rc<RefCell<caelum_screencast::Shm>>, u32),
}

struct Readback {
    mapping: GlesMapping,
    bbox: Rect,
    rects: Vec<Rect>,
    origin: Point<i32, Physical>,
    dst: ShmDst,
}

/// A copy waiting for its fence.
struct Pending {
    readback: Option<Readback>,
    done: Done,
}

#[derive(Debug, Default)]
pub struct Capture {
    pub mirrors: Vec<Mirror>,
}

impl Capture {
    /// Every mirror renders in full next time (colour management changed
    /// how content is drawn without damaging it).
    pub fn redraw_all(&mut self) {
        for m in &mut self.mirrors {
            m.fresh = true;
        }
    }
}

/// The union's bounding box of `rects` (empty for none).
pub fn bbox(rects: &[Rect]) -> Option<Rect> {
    let mut it = rects.iter();
    let first = *it.next()?;
    Some(it.fold(first, |a, b| a.merge(*b)))
}

/// `rects` clipped to `area` and moved so `area`'s corner is the origin.
pub fn clip_to(rects: &[Rect], area: Rect) -> Vec<Rect> {
    rects
        .iter()
        .filter_map(|r| r.intersection(area))
        .map(|r| Rectangle::new(r.loc - area.loc, r.size))
        .collect()
}

/// Whether a client buffer is DMA-BUF or shared memory of `size` that the
/// engine can write: ARGB/XRGB8888 with room for the rows.
pub fn buffer_fits(buffer: &WlBuffer, size: Size<i32, Physical>) -> bool {
    if let Ok(d) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
        let s = d.size();
        return s.w == size.w && s.h == size.h;
    }
    smithay::wayland::shm::with_buffer_contents(buffer, |_, len, data| {
        matches!(
            data.format,
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
        ) && data.width == size.w
            && data.height == size.h
            && data.stride >= size.w * 4
            && data.offset >= 0
            && (data.offset as usize) + (data.stride as usize) * (size.h as usize) <= len
    })
    .unwrap_or(false)
}

impl State {
    /// A window by id, mapped or not (a minimized window is still a source).
    pub fn capture_window(&self, id: u64) -> Option<Window> {
        self.all_windows()
            .find(|w| crate::shell::window_id(w) == id)
            .cloned()
    }

    /// The physical size and scale a source renders at now, or `None` when
    /// it is gone.
    pub fn source_geometry(&self, key: &SourceKey) -> Option<(Size<i32, Physical>, f64)> {
        match key {
            SourceKey::Output(o) => {
                let geo = self.space.output_geometry(o)?;
                let scale = o.current_scale().fractional_scale();
                Some((geo.size.to_f64().to_physical(scale).to_i32_round(), scale))
            }
            SourceKey::Window(id) => {
                let w = self.capture_window(*id)?;
                let scale = self
                    .space
                    .outputs_for_element(&w)
                    .first()
                    .map_or(1.0, |o| o.current_scale().fractional_scale());
                let size = w.geometry().size.to_f64().to_physical(scale).to_i32_round();
                (size.w > 0 && size.h > 0).then_some((size, scale))
            }
        }
    }

    /// Whether `output`'s repaint can change what `key` shows.
    pub fn source_on_output(&self, key: &SourceKey, output: &Output) -> bool {
        match key {
            SourceKey::Output(o) => o == output,
            SourceKey::Window(id) => self
                .capture_window(*id)
                .is_some_and(|w| self.space.outputs_for_element(&w).contains(output)),
        }
    }

    /// The mirror for `key` with or without the pointer, made if missing.
    pub fn mirror_index(&mut self, key: &SourceKey, cursor: bool) -> Result<usize, String> {
        let mirrors = &self.protocols.capture.mirrors;
        if let Some(i) = mirrors
            .iter()
            .position(|m| &m.key == key && m.cursor == cursor)
        {
            return Ok(i);
        }
        let (size, scale) = self.source_geometry(key).ok_or("the source is gone")?;
        let mirror = new_mirror(self.backend.renderer(), key.clone(), cursor, size, scale)?;
        self.protocols.capture.mirrors.push(mirror);
        Ok(self.protocols.capture.mirrors.len() - 1)
    }

    /// Renders mirror `i`: the damage since its last render (all of it when
    /// fresh or resized), and whether it was resized. While the session is
    /// locked a window shows nothing new (an output shows the lock screen).
    pub fn mirror_render(&mut self, i: usize) -> Result<(Vec<Rect>, bool), String> {
        let key = self.protocols.capture.mirrors[i].key.clone();
        if matches!(key, SourceKey::Window(_)) && self.is_locked() {
            return Ok((Vec::new(), false));
        }
        let (size, scale) = self.source_geometry(&key).ok_or("the source is gone")?;
        let mut resized = false;
        {
            let m = &self.protocols.capture.mirrors[i];
            if m.size != size || m.scale != scale {
                let cursor = m.cursor;
                let fresh = new_mirror(self.backend.renderer(), key.clone(), cursor, size, scale)?;
                self.protocols.capture.mirrors[i] = fresh;
                resized = true;
            }
        }
        if let Some(damage) = self.protocols.capture.mirrors[i].filled.take() {
            return Ok((damage, resized));
        }
        let clear = match key {
            SourceKey::Output(_) => clear_color(&self.config),
            SourceKey::Window(_) => Color32F::TRANSPARENT,
        };
        let window = match &key {
            SourceKey::Window(id) => self.capture_window(*id),
            SourceKey::Output(_) => None,
        };
        // The mirror leaves the list while the scene borrows the state.
        let mut m = self.protocols.capture.mirrors.swap_remove(i);
        let result = {
            let mut parts = self.scene_parts();
            parts.scene.capture = true;
            let renderer = parts.backend.renderer();
            let elements: Vec<CaelumElement<GlesRenderer>> = match (&key, &window) {
                (SourceKey::Output(o), _) => {
                    output_elements(renderer, &parts.scene, parts.cursor, o, m.cursor)
                }
                (SourceKey::Window(_), Some(w)) => window_elements(renderer, w, scale),
                (SourceKey::Window(_), None) => Vec::new(),
            };
            // Captures are sRGB: described surfaces are converted to it.
            let elements = match &key {
                SourceKey::Output(o) => {
                    crate::protocols::blur::manage(renderer, &parts.scene, o, None, elements, clear)
                }
                SourceKey::Window(_) => {
                    parts.scene.protocols.color.manage(renderer, None, elements)
                }
            };
            let age = if m.fresh { 0 } else { 1 };
            match renderer.bind(&mut m.texture) {
                Ok(mut fb) => m
                    .tracker
                    .render_output(renderer, &mut fb, age, &elements, clear)
                    .map(|r| r.damage.cloned().unwrap_or_default())
                    .map_err(|e| format!("capture render: {e:?}")),
                Err(e) => Err(format!("binding the capture buffer: {e}")),
            }
        };
        if result.is_ok() {
            m.fresh = false;
        }
        // Back in its place.
        self.protocols.capture.mirrors.push(m);
        let last = self.protocols.capture.mirrors.len() - 1;
        self.protocols.capture.mirrors.swap(i, last);
        result.map(|d| (d, resized))
    }

    /// Copies `rects` (mirror pixels) of mirror `i` into `dst`, each to its
    /// place minus `origin`, then runs `done` once the GPU has finished.
    pub fn mirror_copy(
        &mut self,
        i: usize,
        origin: Point<i32, Physical>,
        rects: Vec<Rect>,
        dst: Dst,
        done: Done,
    ) {
        match self.mirror_copy_inner(i, origin, rects, dst) {
            Ok((sync, readback)) => self.await_gpu(sync, Pending { readback, done }),
            Err(e) => {
                tracing::debug!("capture copy: {e}");
                self.capture_finish(done, false);
            }
        }
    }

    fn mirror_copy_inner(
        &mut self,
        i: usize,
        origin: Point<i32, Physical>,
        rects: Vec<Rect>,
        dst: Dst,
    ) -> Result<(SyncPoint, Option<Readback>), String> {
        let renderer = self.backend.renderer();
        let m = &mut self.protocols.capture.mirrors[i];
        let full = Rectangle::from_size(m.size);
        let rects: Vec<Rect> = rects.iter().filter_map(|r| r.intersection(full)).collect();
        let dmabuf = match &dst {
            Dst::Dmabuf(d) => Some(d.clone()),
            Dst::Buffer(b) => smithay::wayland::dmabuf::get_dmabuf(b).ok().cloned(),
            Dst::Memory(..) => None,
        };
        let mut src = renderer
            .bind(&mut m.texture)
            .map_err(|e| format!("binding the mirror: {e}"))?;
        if let Some(mut dmabuf) = dmabuf {
            let size = dmabuf.size();
            let size = Size::<i32, Physical>::from((size.w, size.h));
            let mut fb = renderer
                .bind(&mut dmabuf)
                .map_err(|e| format!("binding the target: {e}"))?;
            let mut frame = renderer
                .render(&mut fb, size, Transform::Normal)
                .map_err(|e| format!("target frame: {e}"))?;
            for r in &rects {
                let to = Rectangle::new(r.loc - origin, r.size);
                frame
                    .blit_from(&src, *r, to, TextureFilter::Nearest)
                    .map_err(|e| format!("blit: {e}"))?;
            }
            let sync = frame
                .finish()
                .map_err(|e| format!("finishing the copy: {e}"))?;
            return Ok((sync, None));
        }
        let shm = match dst {
            Dst::Buffer(b) => ShmDst::Buffer(b),
            Dst::Memory(mem, stride) => ShmDst::Memory(mem, stride),
            Dst::Dmabuf(_) => unreachable!("handled above"),
        };
        let Some(bbox) = bbox(&rects) else {
            // Nothing to move: done at once.
            return Ok((SyncPoint::signaled(), None));
        };
        let region = Rectangle::new(
            (bbox.loc.x, bbox.loc.y).into(),
            (bbox.size.w, bbox.size.h).into(),
        );
        let mapping = renderer
            .copy_framebuffer(&src, region, Fourcc::Argb8888)
            .map_err(|e| format!("readback: {e}"))?;
        // A fence after the readback: an empty frame on the mirror.
        let m_size = m.size;
        let sync = renderer
            .render(&mut src, m_size, Transform::Normal)
            .and_then(|f| f.finish())
            .map_err(|e| format!("readback fence: {e}"))?;
        Ok((
            sync,
            Some(Readback {
                mapping,
                bbox,
                rects,
                origin,
                dst: shm,
            }),
        ))
    }

    /// Calls `capture_complete` when `sync` signals: through its sync_file
    /// in the event loop, or (no fence to export) right away after waiting.
    fn await_gpu(&mut self, sync: SyncPoint, pending: Pending) {
        let slot = Rc::new(RefCell::new(Some(pending)));
        if let Some(fd) = sync.export() {
            let theirs = slot.clone();
            let res = self.loop_handle.insert_source(
                Generic::new(fd, Interest::READ, Mode::OneShot),
                move |_, _, state| {
                    if let Some(p) = theirs.borrow_mut().take() {
                        state.capture_complete(p);
                    }
                    Ok(PostAction::Remove)
                },
            );
            match res {
                Ok(_) => return,
                Err(e) => tracing::debug!("capture fence source: {e}"),
            }
        }
        let _ = sync.wait();
        let pending = slot.borrow_mut().take();
        if let Some(p) = pending {
            self.capture_complete(p);
        }
    }

    fn capture_complete(&mut self, p: Pending) {
        let mut ok = true;
        if let Some(rb) = p.readback {
            ok = self
                .write_readback(rb)
                .inspect_err(|e| tracing::debug!("capture readback: {e}"))
                .is_ok();
        }
        self.capture_finish(p.done, ok);
    }

    fn write_readback(&mut self, rb: Readback) -> Result<(), String> {
        let renderer = self.backend.renderer();
        let bytes = renderer
            .map_texture(&rb.mapping)
            .map_err(|e| format!("mapping: {e}"))?;
        let src_stride = rb.bbox.size.w as usize * 4;
        let write = |dst: &mut [u8], base: usize, stride: usize| {
            for r in &rb.rects {
                let row_bytes = r.size.w as usize * 4;
                let dx = (r.loc.x - rb.origin.x) as usize;
                for row in 0..r.size.h as usize {
                    let sy = (r.loc.y - rb.bbox.loc.y) as usize + row;
                    let sx = (r.loc.x - rb.bbox.loc.x) as usize;
                    let s = sy * src_stride + sx * 4;
                    let dy = (r.loc.y - rb.origin.y) as usize + row;
                    let d = base + dy * stride + dx * 4;
                    if s + row_bytes <= bytes.len() && d + row_bytes <= dst.len() {
                        dst[d..d + row_bytes].copy_from_slice(&bytes[s..s + row_bytes]);
                    }
                }
            }
        };
        match rb.dst {
            ShmDst::Buffer(buffer) => with_buffer_contents_mut(&buffer, |ptr, len, data| {
                // SAFETY: Smithay maps the pool for `len` bytes for the
                // duration of this closure.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
                write(dst, data.offset as usize, data.stride as usize);
            })
            .map_err(|e| format!("client buffer: {e:?}")),
            ShmDst::Memory(mem, stride) => {
                let mut mem = mem.borrow_mut();
                write(mem.bytes(), 0, stride as usize);
                Ok(())
            }
        }
    }

    fn capture_finish(&mut self, done: Done, ok: bool) {
        match done {
            Done::Wlr(f) => self.screencopy_finish(f, ok),
            Done::Ext(f) => self.image_copy_finish(f, ok),
            Done::Cast(f) => self.cast_finish(f, ok),
        }
    }

    /// Hook (before an output's repaint): takes out the mirrors that frame
    /// may fill from its composed buffer: `output`'s mirrors some consumer waits on at this repaint,
    /// while the output's transform is normal, it shows sRGB, has no
    /// overscan (captures leave out its border, `overscan.rs`) and no
    /// window hidden from captures is shown. The
    /// backend fills them with [`fill_from_buffer`] or [`fill_from_frame`]
    /// and gives them back with [`State::capture_composed_return`] before
    /// [`State::capture_frame_rendered`], which reports their damage.
    pub fn capture_composed_take(&mut self, output: &Output) -> Vec<Mirror> {
        // The displayed frame shows windows hidden from captures.
        if self.protocols.capture.mirrors.is_empty()
            || output.current_transform() != Transform::Normal
            || !self.protocols.color.output_is_srgb(output)
            || self.config.output(&output.name()).is_some_and(|c| c.overscan > 0)
            || self
                .space
                .elements()
                .any(|w| crate::wm::WmData::get(w).exclude_from_capture.get())
        {
            return Vec::new();
        }
        let key = SourceKey::Output(output.clone());
        let Some((size, scale)) = self.source_geometry(&key) else {
            return Vec::new();
        };
        let wanted = self.capture_wanted();
        let mirrors = &mut self.protocols.capture.mirrors;
        let mut taken = Vec::new();
        let mut i = 0;
        while i < mirrors.len() {
            let m = &mirrors[i];
            if m.key == key
                && m.size == size
                && m.scale == scale
                && wanted.contains(&(key.clone(), m.cursor))
            {
                taken.push(mirrors.swap_remove(i));
            } else {
                i += 1;
            }
        }
        taken
    }

    /// Gives back what [`State::capture_composed_take`] took.
    pub fn capture_composed_return(&mut self, mut mirrors: Vec<Mirror>) {
        self.protocols.capture.mirrors.append(&mut mirrors);
    }

    /// Hook (after an output's repaint): every consumer waiting on a source
    /// shown there gets its frame.
    pub fn capture_frame_rendered(&mut self, output: &Output) {
        if self.protocols.capture.mirrors.is_empty() && !self.capture_anyone_waits() {
            return;
        }
        let keys: Vec<(SourceKey, bool)> = self.capture_wanted();
        for (key, cursor) in keys {
            if self.source_on_output(&key, output) {
                self.capture_update(&key, cursor);
            }
        }
        self.capture_drop_unused();
    }

    /// Hook (after dispatch): consumers that want a frame now (a plain
    /// screencopy, an image-copy session's first frame).
    pub fn capture_after_dispatch(&mut self) {
        if !self.capture_anyone_waits() {
            return;
        }
        let keys = self.capture_immediate();
        for (key, cursor) in keys {
            self.capture_update(&key, cursor);
        }
        self.capture_drop_unused();
    }

    fn capture_anyone_waits(&self) -> bool {
        self.screencopy_waiting() || self.image_copy_waiting() || self.cast_waiting()
    }

    /// Sources some consumer waits on at the next repaint.
    fn capture_wanted(&self) -> Vec<(SourceKey, bool)> {
        let mut keys = Vec::new();
        self.screencopy_wanted(&mut keys);
        self.image_copy_wanted(&mut keys);
        self.cast_wanted(&mut keys);
        keys.dedup();
        keys
    }

    /// Sources some consumer wants right now.
    fn capture_immediate(&self) -> Vec<(SourceKey, bool)> {
        let mut keys = Vec::new();
        self.screencopy_immediate(&mut keys);
        self.image_copy_immediate(&mut keys);
        keys.dedup();
        keys
    }

    /// Renders the mirror of (`key`, `cursor`), spreads its damage to the
    /// consumers and serves those that can be served.
    pub fn capture_update(&mut self, key: &SourceKey, cursor: bool) {
        let i = match self.mirror_index(key, cursor) {
            Ok(i) => i,
            Err(_) => return self.capture_source_gone(key),
        };
        match self.mirror_render(i) {
            Ok((damage, resized)) => {
                let size = self.protocols.capture.mirrors[i].size;
                if resized {
                    self.image_copy_resized(key, cursor, size);
                    self.cast_resized(key, cursor, size);
                }
                self.screencopy_damage(key, cursor, &damage);
                self.image_copy_damage(key, cursor, &damage);
                self.cast_damage(key, cursor, &damage);
                self.screencopy_serve(key, cursor, i);
                self.image_copy_serve(key, cursor, i);
                self.cast_serve(key, cursor, i);
            }
            Err(e) => {
                tracing::debug!("capture: {e}");
                if self.source_geometry(key).is_none() {
                    self.capture_source_gone(key);
                }
            }
        }
    }

    /// A source disappeared (output unplugged, window closed).
    pub fn capture_source_gone(&mut self, key: &SourceKey) {
        self.screencopy_source_gone(key);
        self.image_copy_source_gone(key);
        self.cast_source_gone(key);
        self.protocols.capture.mirrors.retain(|m| &m.key != key);
    }

    /// Drops mirrors no consumer uses.
    pub fn capture_drop_unused(&mut self) {
        let mut used = Vec::new();
        self.screencopy_wanted(&mut used);
        self.screencopy_users(&mut used);
        self.image_copy_users(&mut used);
        self.cast_wanted(&mut used);
        self.protocols
            .capture
            .mirrors
            .retain(|m| used.iter().any(|(k, c)| k == &m.key && *c == m.cursor));
    }

    /// Writes mirror `i` as a PNG (one-shot screenshots: a blocking readback).
    pub fn mirror_png(&mut self, i: usize, path: &std::path::Path) -> Result<(), String> {
        let renderer = self.backend.renderer();
        let m = &mut self.protocols.capture.mirrors[i];
        let size = m.size;
        let fb = renderer
            .bind(&mut m.texture)
            .map_err(|e| format!("binding the mirror: {e}"))?;
        let region = Rectangle::from_size((size.w, size.h).into());
        let mapping = renderer
            .copy_framebuffer(&fb, region, Fourcc::Abgr8888)
            .map_err(|e| format!("readback: {e}"))?;
        drop(fb);
        let rgba = renderer
            .map_texture(&mapping)
            .map_err(|e| format!("mapping: {e}"))?;
        crate::render::write_png(path, size.w as u32, size.h as u32, rgba)
    }

    /// The renderer's DMA-BUF render formats for `fourcc` (modifiers).
    pub fn render_modifiers(&mut self, fourcc: Fourcc) -> Vec<u64> {
        self.backend
            .renderer()
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .filter(|f| f.code == fourcc)
            .map(|f| u64::from(f.modifier))
            .collect()
    }

    /// The render node's device number, for clients that allocate DMA-BUFs.
    pub fn render_device(&mut self) -> Option<u64> {
        let display = self.backend.renderer().egl_context().display().clone();
        let device = smithay::backend::egl::EGLDevice::device_for_display(&display).ok()?;
        let node = device.try_get_render_node().ok()??;
        Some(node.dev_id())
    }
}

fn new_mirror(
    renderer: &mut GlesRenderer,
    key: SourceKey,
    cursor: bool,
    size: Size<i32, Physical>,
    scale: f64,
) -> Result<Mirror, String> {
    let texture: GlesTexture = renderer
        .create_buffer(
            Fourcc::Abgr8888,
            size.to_logical(1).to_buffer(1, Transform::Normal),
        )
        .map_err(|e| format!("capture buffer: {e}"))?;
    Ok(Mirror {
        key,
        cursor,
        texture,
        tracker: OutputDamageTracker::new(size, scale, Transform::Normal),
        size,
        scale,
        fresh: true,
        filled: None,
    })
}

/// A window's surface tree with its window geometry at the origin.
fn window_elements(
    renderer: &mut GlesRenderer,
    w: &Window,
    scale: f64,
) -> Vec<CaelumElement<GlesRenderer>> {
    let loc = Point::<i32, smithay::utils::Logical>::default().to_f64() - w.geometry().loc.to_f64();
    let loc = loc.to_physical_precise_round(scale);
    AsRenderElements::<GlesRenderer>::render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
        w,
        renderer,
        loc,
        Scale::from(scale),
        1.0,
    )
    .into_iter()
    .map(CaelumElement::from)
    .collect()
}

/// Fills `mirrors` from a frame composed into `buffer` from `elements`, of
/// which the first `extras` are there only for captures with the pointer
/// (`output_elements_counted`). A mirror without the pointer takes the
/// frame only if it has none of them: on a buffer without planes they are
/// drawn into it. Each fill copies the damage its mirror's tracker finds
/// since that mirror's last fill or render.
pub fn fill_from_buffer<E: Element>(
    renderer: &mut GlesRenderer,
    buffer: &mut Dmabuf,
    elements: &[E],
    extras: usize,
    mirrors: &mut [Mirror],
) {
    if mirrors.is_empty() {
        return;
    }
    let size = buffer.size();
    let src = match renderer.bind(buffer) {
        Ok(fb) => fb,
        Err(e) => return tracing::debug!("capture: binding the composed frame: {e}"),
    };
    for m in mirrors.iter_mut() {
        if (!m.cursor && extras > 0) || (m.size.w, m.size.h) != (size.w, size.h) {
            continue;
        }
        let age = if m.fresh { 0 } else { 1 };
        let Ok((damage, _)) = m.tracker.damage_output(age, elements) else {
            continue;
        };
        let damage = damage.cloned().unwrap_or_default();
        let ok = match renderer.bind(&mut m.texture) {
            Ok(mut dst) => damage
                .iter()
                .try_for_each(|r| renderer.blit(&src, &mut dst, *r, *r, TextureFilter::Nearest)),
            Err(e) => Err(e),
        };
        match &ok {
            Ok(()) => tracing::trace!(
                cursor = m.cursor,
                rects = damage.len(),
                "capture: filled from the composed frame"
            ),
            Err(e) => tracing::debug!("capture: filling from the composed frame: {e}"),
        }
        m.note_fill(damage, ok.is_ok());
    }
}

/// Fills `mirrors` from a DRM frame composed from `elements` (their first
/// `extras` as for [`fill_from_buffer`]). The frame's planes are drawn over
/// its primary buffer; a mirror without the pointer leaves those elements
/// out, which is exact only if none of them was drawn into the primary
/// buffer.
pub fn fill_from_frame<B, F>(
    renderer: &mut GlesRenderer,
    frame: &RenderFrameResult<'_, B, F, Managed>,
    elements: &[Managed],
    extras: usize,
    scale: f64,
    mirrors: &mut [Mirror],
) where
    B: Buffer + AsDmabuf,
    <B as AsDmabuf>::Error: std::fmt::Debug,
    F: Framebuffer,
{
    if mirrors.is_empty() {
        return;
    }
    let pointer: Vec<Id> = elements[..extras].iter().map(|e| e.id().clone()).collect();
    let apart = pointer.iter().all(|id| {
        !matches!(
            frame.states.element_render_state(id.clone()),
            Some(RenderElementState {
                presentation_state: RenderElementPresentationState::Rendering { .. },
                ..
            })
        )
    });
    for m in mirrors.iter_mut() {
        let filter: &[Id] = match (m.cursor, apart) {
            (true, _) => &[],
            (false, true) => &pointer,
            (false, false) => continue,
        };
        let age = if m.fresh { 0 } else { 1 };
        let Ok((damage, _)) = frame.damage_from_age(&mut m.tracker, age, filter.iter().cloned())
        else {
            continue;
        };
        let damage = damage.cloned().unwrap_or_default();
        let ok = match renderer.bind(&mut m.texture) {
            Ok(mut dst) => frame
                .blit_frame_result(
                    m.size,
                    Transform::Normal,
                    scale,
                    renderer,
                    &mut dst,
                    damage.iter().copied(),
                    filter.iter().cloned(),
                )
                .map(|_| ())
                .map_err(|e| format!("{e:?}")),
            Err(e) => Err(e.to_string()),
        };
        match &ok {
            Ok(()) => tracing::trace!(
                cursor = m.cursor,
                rects = damage.len(),
                "capture: filled from the composed frame"
            ),
            Err(e) => tracing::debug!("capture: filling from the composed frame: {e}"),
        }
        m.note_fill(damage, ok.is_ok());
    }
}
