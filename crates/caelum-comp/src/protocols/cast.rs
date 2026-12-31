//! Screen casts for the portal: `Request::StartScreencast` and
//! `StopScreencast` over IPC, PipeWire streams through `caelum-screencast`, frames from the capture
//! engine (`capture.rs`), and `Request::ScreenshotSource`.
//!
//! The library connects to PipeWire on the first cast and is dropped with
//! the last. Its fd sits in the event loop; a timer waits for its
//! `next_deadline` only while it has one. After a repaint of a streaming
//! cast's source the mirror's damage goes to the library, and a due frame
//! gets only its `repair` rectangles: a blit into its DMA-BUF (GBM on the
//! render node) or a readback into its shared memory, queued when the GPU
//! fence signals. Area casts crop an output's mirror.
//!
//! A cast belongs to an IPC connection (the portal) or to a
//! `zkde_screencast_stream_unstable_v1` object (Spectacle,
//! `kde_screencast.rs`); it ends with its owner. `CursorMode::Metadata`
//! casts use the cursorless mirror and send the pointer in
//! `SPA_META_Cursor` (`pointer_meta.rs`): a pointer move makes a
//! cursor-only frame due and copies no pixels.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use caelum_ipc::{CastSource, CursorMode, Event};
use caelum_screencast::{CastEvent, Casts, Format, StreamId, StreamSpec, Target};
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Buffer, Fourcc, Modifier};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, Mode, PostAction, RegistrationToken};
use smithay::utils::{DeviceFd, Logical, Rectangle};

use super::capture::{Done, Dst, Rect, SourceKey, clip_to};
use super::kde_screencast::proto::zkde_screencast_stream_unstable_v1::ZkdeScreencastStreamUnstableV1;
use super::pointer_meta::{ImageKey, PointerAt};
use crate::state::State;

/// How long after a frame that could not be drawn a stream asks again.
const RETRY: Duration = Duration::from_millis(4);

/// A metadata cast's pointer.
#[derive(Debug, Default)]
struct Meta {
    /// The pointer as the last frame made due showed it.
    seen: Option<PointerAt>,
    /// The image the consumer was sent.
    image: Option<ImageKey>,
    /// Frames that still carry the image. PipeWire drops the first frame
    /// queued after a stream starts streaming (the library's `whole`), so
    /// the image goes with the first two; after a change, with one.
    resend: u8,
}

/// Who asked for a cast, and is told when it starts and ends.
#[derive(Clone, Debug, PartialEq)]
pub enum Owner {
    /// An IPC connection (the portal): `ScreencastStarted`/`Stopped`.
    Ipc(u64),
    /// A KDE screen-cast stream: `created`, `closed`.
    Kde(ZkdeScreencastStreamUnstableV1),
}

/// GBM on the render node, for the library's DMA-BUFs.
pub struct GbmAlloc(Option<GbmAllocator<DeviceFd>>);

impl caelum_screencast::Allocator for GbmAlloc {
    type Buffer = Dmabuf;

    fn allocate(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Option<caelum_screencast::Dmabuf<Dmabuf>> {
        let alloc = self.0.as_mut()?;
        let fourcc = Fourcc::try_from(fourcc).ok()?;
        let mods: Vec<Modifier> = modifiers.iter().map(|&m| Modifier::from(m)).collect();
        let bo = alloc
            .create_buffer_with_flags(width, height, fourcc, &mods, GbmBufferFlags::RENDERING)
            .ok()?;
        let dmabuf = bo.export().ok()?;
        let planes = dmabuf
            .handles()
            .zip(dmabuf.offsets())
            .zip(dmabuf.strides())
            .map(|((fd, offset), stride)| {
                Some(caelum_screencast::Plane {
                    fd: fd.try_clone_to_owned().ok()?,
                    offset,
                    stride,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let modifier = u64::from(dmabuf.format().modifier);
        Some(caelum_screencast::Dmabuf {
            buffer: dmabuf,
            modifier,
            planes,
        })
    }
}

/// The library's fd, borrowed for the event loop (the library owns it and
/// outlives the source: the source is removed before the library drops).
struct LibFd(i32);

impl AsFd for LibFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: see the type's comment.
        unsafe { BorrowedFd::borrow_raw(self.0) }
    }
}

#[derive(Debug)]
struct Cast {
    stream: StreamId,
    owner: Owner,
    key: SourceKey,
    /// The pointer drawn into the frames (the mirror with the pointer).
    cursor: bool,
    /// The pointer sent as metadata (`CursorMode::Metadata`).
    meta: Option<Meta>,
    /// The cast's rectangle in its mirror's pixels.
    crop: Rect,
    logical: caelum_ipc::Rect,
    streaming: bool,
}

/// A cast frame on its way.
pub struct Finish {
    frame: caelum_screencast::Frame<Dmabuf>,
}

#[derive(Default)]
pub struct CastState {
    lib: Option<Casts<GbmAlloc>>,
    source: Option<RegistrationToken>,
    timer: Option<(RegistrationToken, Instant)>,
    casts: Vec<Cast>,
}

impl std::fmt::Debug for CastState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CastState")
            .field("casts", &self.casts)
            .finish_non_exhaustive()
    }
}

fn to_lib(r: &Rect) -> caelum_screencast::Rect {
    caelum_screencast::Rect::new(r.loc.x, r.loc.y, r.size.w, r.size.h)
}

impl State {
    /// GBM on the render node the renderer uses (no DRM master: a plain fd).
    fn gbm_alloc(&mut self) -> GbmAlloc {
        let display = self.backend.renderer().egl_context().display().clone();
        let open = || -> Option<GbmAllocator<DeviceFd>> {
            let node = smithay::backend::egl::EGLDevice::device_for_display(&display)
                .ok()?
                .try_get_render_node()
                .ok()??;
            let path = node.dev_path()?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .ok()?;
            let gbm = GbmDevice::new(DeviceFd::from(OwnedFd::from(file))).ok()?;
            Some(GbmAllocator::new(gbm, GbmBufferFlags::RENDERING))
        };
        GbmAlloc(open())
    }

    /// `Request::StartScreencast` and the KDE stream requests: the owner
    /// is told once PipeWire has the node.
    pub fn cast_start(
        &mut self,
        owner: Owner,
        source: CastSource,
        cursor: CursorMode,
    ) -> Result<(), String> {
        let (key, crop, logical) = self.cast_target(&source)?;
        let refresh = match &key {
            SourceKey::Output(o) => Some(o.clone()),
            SourceKey::Window(id) => self
                .capture_window(*id)
                .and_then(|w| self.space.outputs_for_element(&w).first().cloned()),
        }
        .and_then(|o| o.current_mode())
        .map_or(60, |m| (m.refresh.max(1) as u32).div_ceil(1000));
        let mut formats = Vec::new();
        let gbm = self.protocols.cast.lib.is_some() || self.gbm_alloc().0.is_some();
        for fourcc in [Fourcc::Xrgb8888, Fourcc::Argb8888] {
            let modifiers = if gbm {
                self.render_modifiers(fourcc)
            } else {
                Vec::new()
            };
            formats.push(Format {
                fourcc: fourcc as u32,
                modifiers,
            });
        }
        let spec = StreamSpec {
            name: match &source {
                CastSource::Output { name } => format!("caelum-output-{name}"),
                CastSource::Window { id } => format!("caelum-window-{id}"),
                CastSource::Area { .. } => "caelum-area".into(),
            },
            width: crop.size.w as u32,
            height: crop.size.h as u32,
            max_fps: refresh,
            formats,
            cursor_metadata: cursor == CursorMode::Metadata,
        };
        if self.protocols.cast.lib.is_none() {
            let alloc = self.gbm_alloc();
            let lib = Casts::new(alloc).map_err(|e| format!("PipeWire: {e}"))?;
            let fd = LibFd(lib.fd());
            let token = self
                .loop_handle
                .insert_source(
                    Generic::new(fd, Interest::READ, Mode::Level),
                    |_, _, state| {
                        state.cast_dispatch();
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| format!("PipeWire source: {e}"))?;
            self.protocols.cast.lib = Some(lib);
            self.protocols.cast.source = Some(token);
        }
        let lib = self.protocols.cast.lib.as_mut().ok_or("no PipeWire")?;
        let stream = lib
            .start(spec)
            .map_err(|e| format!("starting the stream: {e}"))?;
        self.protocols.cast.casts.push(Cast {
            stream,
            owner,
            key,
            cursor: cursor == CursorMode::Embedded,
            meta: (cursor == CursorMode::Metadata).then(Meta::default),
            crop,
            logical,
            streaming: false,
        });
        Ok(())
    }

    /// The mirror, crop and global rectangle of a cast source.
    fn cast_target(
        &self,
        source: &CastSource,
    ) -> Result<(SourceKey, Rect, caelum_ipc::Rect), String> {
        match source {
            CastSource::Output { name } => {
                let o = self
                    .space
                    .outputs()
                    .find(|o| &o.name() == name)
                    .cloned()
                    .ok_or_else(|| format!("no output {name}"))?;
                let geo = self.space.output_geometry(&o).ok_or("output not mapped")?;
                let key = SourceKey::Output(o);
                let (size, _) = self.source_geometry(&key).ok_or("output not mapped")?;
                let logical = caelum_ipc::Rect {
                    x: geo.loc.x,
                    y: geo.loc.y,
                    w: geo.size.w,
                    h: geo.size.h,
                };
                Ok((key, Rectangle::from_size(size), logical))
            }
            CastSource::Window { id } => {
                let key = SourceKey::Window(*id);
                let (size, scale) = self.source_geometry(&key).ok_or("no such window")?;
                let l = size.to_f64().to_logical(scale).to_i32_round::<i32>();
                let logical = caelum_ipc::Rect {
                    x: 0,
                    y: 0,
                    w: l.w,
                    h: l.h,
                };
                Ok((key, Rectangle::from_size(size), logical))
            }
            CastSource::Area { rect } => {
                let area: Rectangle<i32, Logical> =
                    Rectangle::new((rect.x, rect.y).into(), (rect.w, rect.h).into());
                let center = area.to_f64().loc + area.to_f64().size.downscale(2.0);
                let o = self.output_at(center).ok_or("the area is on no output")?;
                let geo = self.space.output_geometry(&o).ok_or("output not mapped")?;
                let scale = o.current_scale().fractional_scale();
                let local = Rectangle::new(area.loc - geo.loc, area.size)
                    .intersection(Rectangle::from_size(geo.size))
                    .ok_or("the area is off its output")?;
                let crop = local.to_f64().to_physical(scale).to_i32_round();
                Ok((SourceKey::Output(o), crop, *rect))
            }
        }
    }

    /// `Request::StopScreencast`.
    pub fn cast_stop_request(&mut self, client: u64, stream: u64) -> Result<(), String> {
        let id = StreamId(stream);
        let Some(owner) = self
            .protocols
            .cast
            .casts
            .iter()
            .find(|c| c.stream == id)
            .map(|c| c.owner.clone())
        else {
            return Err(format!("no screencast {stream}"));
        };
        self.cast_end(id);
        if let Owner::Kde(s) = owner {
            s.closed();
        }
        self.ipc_send_to(client, &Event::ScreencastStopped { stream });
        Ok(())
    }

    /// Ends a cast without telling anyone.
    fn cast_end(&mut self, id: StreamId) {
        self.protocols.cast.casts.retain(|c| c.stream != id);
        if let Some(lib) = self.protocols.cast.lib.as_mut() {
            lib.stop(id);
        }
        self.cast_release();
    }

    /// Drops the library (and its event sources) once no cast is left.
    fn cast_release(&mut self) {
        let c = &mut self.protocols.cast;
        if !c.casts.is_empty() || c.lib.as_ref().is_some_and(|l| !l.is_empty()) {
            return;
        }
        if let Some(t) = c.source.take() {
            self.loop_handle.remove(t);
        }
        // The timer finds no library when it fires, and goes.
        self.protocols.cast.lib = None;
    }

    /// Hook (an IPC connection closed): its casts end, silently.
    pub fn cast_client_gone(&mut self, client: u64) {
        self.cast_owner_gone(&Owner::Ipc(client));
    }

    /// The owner left (IPC connection closed, KDE stream closed or
    /// destroyed): its casts end, silently.
    pub fn cast_owner_gone(&mut self, owner: &Owner) {
        let ids: Vec<StreamId> = self
            .protocols
            .cast
            .casts
            .iter()
            .filter(|c| &c.owner == owner)
            .map(|c| c.stream)
            .collect();
        for id in ids {
            self.cast_end(id);
        }
    }

    /// Tells `owner` that cast `id` ended.
    fn cast_notify_stopped(&mut self, owner: &Owner, id: StreamId) {
        match owner {
            Owner::Ipc(client) => {
                self.ipc_send_to(*client, &Event::ScreencastStopped { stream: id.0 });
            }
            Owner::Kde(s) => s.closed(),
        }
    }

    fn cast_dispatch(&mut self) {
        let Some(lib) = self.protocols.cast.lib.as_mut() else {
            return;
        };
        lib.dispatch();
        let events = lib.events();
        let mut kick = Vec::new();
        for e in events {
            match e {
                CastEvent::Ready {
                    stream,
                    node_id,
                    serial,
                } => {
                    if let Some(c) = self
                        .protocols
                        .cast
                        .casts
                        .iter()
                        .find(|c| c.stream == stream)
                    {
                        match c.owner.clone() {
                            Owner::Ipc(client) => {
                                let logical = c.logical;
                                self.ipc_send_to(
                                    client,
                                    &Event::ScreencastStarted {
                                        stream: stream.0,
                                        node_id,
                                        serial,
                                        logical,
                                    },
                                );
                            }
                            Owner::Kde(s) => super::kde_screencast::send_ready(&s, node_id, serial),
                        }
                    }
                }
                CastEvent::Streaming { stream, format } => {
                    tracing::info!(stream = stream.0, ?format, "screencast streaming");
                    if let Some(c) = self
                        .protocols
                        .cast
                        .casts
                        .iter_mut()
                        .find(|c| c.stream == stream)
                    {
                        c.streaming = true;
                        if let Some(m) = c.meta.as_mut() {
                            *m = Meta {
                                resend: 2,
                                ..Meta::default()
                            };
                        }
                        kick.push((c.key.clone(), c.cursor));
                    }
                }
                CastEvent::Paused { stream } => {
                    if let Some(c) = self
                        .protocols
                        .cast
                        .casts
                        .iter_mut()
                        .find(|c| c.stream == stream)
                    {
                        c.streaming = false;
                    }
                }
                CastEvent::Closed { stream, error } => {
                    tracing::info!(stream = stream.0, "screencast closed: {error}");
                    let owner = self
                        .protocols
                        .cast
                        .casts
                        .iter()
                        .find(|c| c.stream == stream)
                        .map(|c| c.owner.clone());
                    self.cast_end(stream);
                    if let Some(owner) = owner {
                        self.cast_notify_stopped(&owner, stream);
                    }
                }
            }
        }
        // A consumer just connected: its first frame need not wait for a
        // repaint.
        for (key, cursor) in kick {
            self.capture_update(&key, cursor);
        }
        self.cast_arm_timer();
        self.ipc_flush();
    }

    pub fn cast_waiting(&self) -> bool {
        self.protocols.cast.casts.iter().any(|c| c.streaming)
    }

    pub fn cast_wanted(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for c in &self.protocols.cast.casts {
            if c.streaming && !keys.iter().any(|(k, cur)| k == &c.key && *cur == c.cursor) {
                keys.push((c.key.clone(), c.cursor));
            }
        }
    }

    pub fn cast_damage(&mut self, key: &SourceKey, cursor: bool, damage: &[Rect]) {
        // Metadata casts whose pointer changed get a cursor-only frame.
        let mut moved = Vec::new();
        if !cursor {
            let metas: Vec<(StreamId, Rect)> = self
                .protocols
                .cast
                .casts
                .iter()
                .filter(|c| &c.key == key && c.meta.is_some())
                .map(|c| (c.stream, c.crop))
                .collect();
            for (id, crop) in metas {
                let now = self.pointer_in_cast(key, crop);
                if let Some(c) = self
                    .protocols
                    .cast
                    .casts
                    .iter_mut()
                    .find(|c| c.stream == id)
                    && let Some(m) = c.meta.as_mut()
                    && m.seen != now
                {
                    m.seen = now;
                    moved.push(id);
                }
            }
        }
        let Some(lib) = self.protocols.cast.lib.as_mut() else {
            return;
        };
        for c in &self.protocols.cast.casts {
            if &c.key == key && c.cursor == cursor {
                let rects: Vec<_> = clip_to(damage, c.crop).iter().map(to_lib).collect();
                if !rects.is_empty() {
                    lib.damage(c.stream, &rects);
                } else if moved.contains(&c.stream) {
                    lib.damage(c.stream, &[]);
                }
            }
        }
    }

    pub fn cast_resized(
        &mut self,
        key: &SourceKey,
        cursor: bool,
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) {
        let Some(lib) = self.protocols.cast.lib.as_mut() else {
            return;
        };
        for c in &mut self.protocols.cast.casts {
            if &c.key == key && c.cursor == cursor {
                c.crop = match key {
                    SourceKey::Window(_) => Rectangle::from_size(size),
                    SourceKey::Output(_) => c
                        .crop
                        .intersection(Rectangle::from_size(size))
                        .unwrap_or_default(),
                };
                lib.resize(c.stream, c.crop.size.w as u32, c.crop.size.h as u32);
            }
        }
    }

    pub fn cast_serve(&mut self, key: &SourceKey, cursor: bool, mirror: usize) {
        let now = Instant::now();
        let mut jobs = Vec::new();
        {
            let Some(lib) = self.protocols.cast.lib.as_mut() else {
                return;
            };
            for c in &self.protocols.cast.casts {
                if &c.key != key || c.cursor != cursor || !c.streaming || !lib.due(c.stream, now) {
                    continue;
                }
                if let Some(frame) = lib.dequeue(c.stream, now) {
                    jobs.push((c.crop, frame));
                }
            }
        }
        for (crop, frame) in jobs {
            let rects: Vec<Rect> = frame
                .repair
                .iter()
                .map(|r| {
                    Rectangle::new(
                        (r.x + crop.loc.x, r.y + crop.loc.y).into(),
                        (r.w, r.h).into(),
                    )
                })
                .collect();
            let dst = match &frame.target {
                Target::Dmabuf(b) => Dst::Dmabuf((**b).clone()),
                Target::Shm { memory, stride } => Dst::Memory(memory.clone(), *stride),
            };
            self.mirror_copy(mirror, crop.loc, rects, dst, Done::Cast(Finish { frame }));
        }
        self.cast_arm_timer();
    }

    pub fn cast_finish(&mut self, f: Finish, ok: bool) {
        let mut frame = f.frame;
        if !ok {
            frame.corrupted = true;
        }
        let pointer = self.cast_pointer(frame.stream);
        if let Some(lib) = self.protocols.cast.lib.as_mut() {
            match &pointer {
                Some((p, bitmap)) => {
                    let cursor = p.as_ref().map(|p| caelum_screencast::Cursor {
                        x: p.x,
                        y: p.y,
                        hotspot_x: p.hotspot.0,
                        hotspot_y: p.hotspot.1,
                        bitmap: bitmap.as_ref().map(|b| caelum_screencast::Bitmap {
                            width: b.width,
                            height: b.height,
                            stride: b.width * 4,
                            pixels: &b.pixels,
                        }),
                    });
                    lib.queue(frame, cursor.as_ref());
                }
                None => lib.queue(frame, None),
            }
        }
        self.cast_arm_timer();
    }

    /// For a metadata cast: the pointer now, and its picture when the
    /// consumer may not have it yet. `None` for other casts.
    #[allow(clippy::type_complexity)]
    fn cast_pointer(
        &mut self,
        id: StreamId,
    ) -> Option<(Option<PointerAt>, Option<super::pointer_meta::Bitmap>)> {
        let c = self.protocols.cast.casts.iter().find(|c| c.stream == id)?;
        c.meta.as_ref()?;
        let (key, crop) = (c.key.clone(), c.crop);
        let now = self.pointer_in_cast(&key, crop);
        let c = self
            .protocols
            .cast
            .casts
            .iter_mut()
            .find(|c| c.stream == id)?;
        let m = c.meta.as_mut()?;
        let mut send = false;
        if let Some(p) = &now {
            if m.image.as_ref() != Some(&p.image) {
                m.image = Some(p.image.clone());
                m.resend = m.resend.max(1);
            }
            send = m.resend > 0;
            m.resend = m.resend.saturating_sub(1);
        }
        m.seen = now.clone();
        let bitmap = if send {
            let scale = self.source_geometry(&key).map_or(1.0, |(_, s)| s);
            self.pointer_bitmap(scale)
        } else {
            None
        };
        Some((now, bitmap))
    }

    pub fn cast_source_gone(&mut self, key: &SourceKey) {
        let gone: Vec<(StreamId, Owner)> = self
            .protocols
            .cast
            .casts
            .iter()
            .filter(|c| &c.key == key)
            .map(|c| (c.stream, c.owner.clone()))
            .collect();
        for (id, owner) in gone {
            self.cast_end(id);
            self.cast_notify_stopped(&owner, id);
        }
    }

    /// One timer for the library's next deadline. A deadline that moves
    /// later, or goes, leaves the timer alone: it fires, finds nothing due
    /// and is set again. So does one already due: its event may be waiting
    /// in this round of the loop, and removing the timer now would leave
    /// the event without a source.
    fn cast_arm_timer(&mut self) {
        let lib = self.protocols.cast.lib.as_ref();
        let Some(next) = lib.and_then(|l| l.next_deadline()) else {
            return;
        };
        if let Some((t, at)) = self.protocols.cast.timer {
            if at <= next || at <= Instant::now() {
                return;
            }
            self.loop_handle.remove(t);
            self.protocols.cast.timer = None;
        }
        self.cast_set_timer(next);
    }

    fn cast_set_timer(&mut self, at: Instant) {
        let token = self
            .loop_handle
            .insert_source(Timer::from_deadline(at), |_, _, state| {
                state.protocols.cast.timer = None;
                state.cast_tick();
                TimeoutAction::Drop
            });
        if let Ok(t) = token {
            self.protocols.cast.timer = Some((t, at));
        }
    }

    /// A deadline passed: serve the due streams from their mirrors.
    fn cast_tick(&mut self) {
        let now = Instant::now();
        let due: Vec<(SourceKey, bool)> = {
            let Some(lib) = self.protocols.cast.lib.as_ref() else {
                return;
            };
            let ids = lib.due_streams(now);
            let mut keys = Vec::new();
            for c in &self.protocols.cast.casts {
                if c.streaming
                    && ids.contains(&c.stream)
                    && !keys.iter().any(|(k, cur)| k == &c.key && *cur == c.cursor)
                {
                    keys.push((c.key.clone(), c.cursor));
                }
            }
            keys
        };
        for (key, cursor) in due {
            self.capture_update(&key, cursor);
        }
        let cast = &self.protocols.cast;
        let next = cast.lib.as_ref().and_then(|l| l.next_deadline());
        if cast.timer.is_none() && next.is_some_and(|d| d <= now) {
            // Due before this tick and still: its frame could not be drawn
            // (no GPU memory). Without a pause this would spin.
            self.cast_set_timer(now + RETRY);
        } else {
            self.cast_arm_timer();
        }
    }

    /// `Request::ScreenshotSource`: a PNG of any cast source.
    pub fn screenshot_source(
        &mut self,
        source: CastSource,
        path: &std::path::Path,
    ) -> Result<(), String> {
        match source {
            CastSource::Output { name } => {
                // Lit outputs, replicas too.
                let o = self
                    .outputs
                    .iter()
                    .map(|o| o.output.clone())
                    .find(|o| o.name() == name)
                    .ok_or_else(|| format!("no output {name}"))?;
                self.screenshot(&o, None, path)
            }
            CastSource::Area { rect } => {
                let area = Rectangle::new((rect.x, rect.y).into(), (rect.w, rect.h).into());
                let center = area.to_f64().loc + area.to_f64().size.downscale(2.0);
                let o = self.output_at(center).ok_or("the area is on no output")?;
                self.screenshot(&o, Some(area), path)
            }
            CastSource::Window { id } => {
                let key = SourceKey::Window(id);
                let i = self.mirror_index(&key, false)?;
                let result = self.mirror_render(i).and_then(|_| self.mirror_png(i, path));
                self.capture_drop_unused();
                result
            }
        }
    }
}
