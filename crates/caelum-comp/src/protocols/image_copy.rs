//! ext-image-capture-source-v1 (output and foreign-toplevel sources) and
//! ext-image-copy-capture-v1, on the capture engine (`capture.rs`).
//!
//! A session's first frame is served at once and whole. Later frames wait
//! for the next repaint that changes the source, then copy the client's
//! `damage_buffer` regions plus what changed since the session's previous
//! frame (S1/S3), and report the latter as `damage`. Cursor sessions
//! (`create_pointer_cursor_session`) are refused: their capture session is
//! stopped at once, and clients then draw without a separate cursor.

use std::sync::Mutex;

use smithay::backend::allocator::Fourcc;
use smithay::output::Output;
use smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::{
    ext_foreign_toplevel_image_capture_source_manager_v1::{
        self, ExtForeignToplevelImageCaptureSourceManagerV1,
    },
    ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
    ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
};
use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::Transform as WlTransform;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{Physical, Rectangle, Size};

use super::capture::{Done, Dst, Rect, SourceKey, buffer_fits};
use super::screencopy::time_words;
use crate::state::State;

/// An image capture source: what it shows (`None`: nothing, e.g. an
/// output that is gone).
#[derive(Debug)]
pub struct SourceData(Option<SourceKey>);

#[derive(Debug)]
pub struct SessionData(u64);

#[derive(Debug, Default)]
struct FrameInner {
    buffer: Option<WlBuffer>,
    damage: Vec<Rect>,
    captured: bool,
}

#[derive(Debug)]
pub struct FrameData {
    session: u64,
    inner: Mutex<FrameInner>,
}

#[derive(Debug)]
struct Request {
    frame: ExtImageCopyCaptureFrameV1,
    buffer: WlBuffer,
    client_damage: Vec<Rect>,
}

#[derive(Debug)]
struct Session {
    id: u64,
    resource: ExtImageCopyCaptureSessionV1,
    key: SourceKey,
    cursor: bool,
    size: Size<i32, Physical>,
    /// What changed since this session's last frame.
    damage: Vec<Rect>,
    /// No frame served yet: the next is whole and immediate.
    fresh: bool,
    /// A frame object exists (only one at a time).
    has_frame: bool,
    request: Option<Request>,
}

/// A copy on its way.
pub struct Finish {
    frame: ExtImageCopyCaptureFrameV1,
    damage: Vec<Rect>,
}

#[derive(Debug, Default)]
pub struct ImageCopy {
    sessions: Vec<Session>,
    next: u64,
}

impl ImageCopy {
    pub fn new(dh: &DisplayHandle) -> ImageCopy {
        dh.create_global::<State, ExtImageCopyCaptureManagerV1, _>(1, ());
        dh.create_global::<State, ExtOutputImageCaptureSourceManagerV1, _>(1, ());
        dh.create_global::<State, ExtForeignToplevelImageCaptureSourceManagerV1, _>(1, ());
        ImageCopy::default()
    }
}

fn mods_bytes(mods: &[u64]) -> Vec<u8> {
    mods.iter().flat_map(|m| m.to_ne_bytes()).collect()
}

impl State {
    /// Sends a session's buffer constraints.
    fn image_copy_constraints(
        &mut self,
        resource: &ExtImageCopyCaptureSessionV1,
        size: Size<i32, Physical>,
    ) {
        resource.buffer_size(size.w as u32, size.h as u32);
        resource.shm_format(wl_shm::Format::Argb8888);
        resource.shm_format(wl_shm::Format::Xrgb8888);
        if let Some(dev) = self.render_device() {
            let xrgb = self.render_modifiers(Fourcc::Xrgb8888);
            let argb = self.render_modifiers(Fourcc::Argb8888);
            if !xrgb.is_empty() || !argb.is_empty() {
                resource.dmabuf_device(dev.to_ne_bytes().to_vec());
                if !xrgb.is_empty() {
                    resource.dmabuf_format(Fourcc::Xrgb8888 as u32, mods_bytes(&xrgb));
                }
                if !argb.is_empty() {
                    resource.dmabuf_format(Fourcc::Argb8888 as u32, mods_bytes(&argb));
                }
            }
        }
        resource.done();
    }

    fn image_copy_session(&mut self, id: u64) -> Option<&mut Session> {
        self.protocols
            .image_copy
            .sessions
            .iter_mut()
            .find(|s| s.id == id)
    }

    fn image_copy_capture(&mut self, frame: &ExtImageCopyCaptureFrameV1) {
        let Some(data) = frame.data::<FrameData>() else {
            return;
        };
        let (buffer, client_damage) = {
            let Ok(mut inner) = data.inner.lock() else {
                return;
            };
            if inner.captured {
                frame.post_error(
                    ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                    "already captured",
                );
                return;
            }
            let Some(buffer) = inner.buffer.clone() else {
                frame.post_error(
                    ext_image_copy_capture_frame_v1::Error::NoBuffer,
                    "no buffer attached",
                );
                return;
            };
            inner.captured = true;
            (buffer, std::mem::take(&mut inner.damage))
        };
        let Some(session) = self.image_copy_session(data.session) else {
            frame.failed(FailureReason::Stopped);
            return;
        };
        if !buffer_fits(&buffer, session.size) {
            frame.failed(FailureReason::BufferConstraints);
            return;
        }
        session.request = Some(Request {
            frame: frame.clone(),
            buffer,
            client_damage,
        });
    }

    pub fn image_copy_waiting(&self) -> bool {
        self.protocols
            .image_copy
            .sessions
            .iter()
            .any(|s| s.request.is_some())
    }

    pub fn image_copy_wanted(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for s in &self.protocols.image_copy.sessions {
            if s.request.is_some() && !keys.iter().any(|(k, c)| k == &s.key && *c == s.cursor) {
                keys.push((s.key.clone(), s.cursor));
            }
        }
    }

    pub fn image_copy_immediate(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for s in &self.protocols.image_copy.sessions {
            if s.request.is_some()
                && s.fresh
                && !keys.iter().any(|(k, c)| k == &s.key && *c == s.cursor)
            {
                keys.push((s.key.clone(), s.cursor));
            }
        }
    }

    pub fn image_copy_users(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for s in &self.protocols.image_copy.sessions {
            if !keys.iter().any(|(k, c)| k == &s.key && *c == s.cursor) {
                keys.push((s.key.clone(), s.cursor));
            }
        }
    }

    pub fn image_copy_damage(&mut self, key: &SourceKey, cursor: bool, damage: &[Rect]) {
        for s in &mut self.protocols.image_copy.sessions {
            if &s.key == key && s.cursor == cursor {
                s.damage.extend_from_slice(damage);
            }
        }
    }

    pub fn image_copy_resized(&mut self, key: &SourceKey, cursor: bool, size: Size<i32, Physical>) {
        let mut changed = Vec::new();
        for s in &mut self.protocols.image_copy.sessions {
            if &s.key == key && s.cursor == cursor && s.size != size {
                s.size = size;
                s.fresh = true;
                s.damage.clear();
                if let Some(r) = s.request.take() {
                    r.frame.failed(FailureReason::BufferConstraints);
                }
                changed.push(s.resource.clone());
            }
        }
        for r in changed {
            self.image_copy_constraints(&r, size);
        }
    }

    pub fn image_copy_serve(&mut self, key: &SourceKey, cursor: bool, mirror: usize) {
        let mut jobs = Vec::new();
        for s in &mut self.protocols.image_copy.sessions {
            if &s.key != key || s.cursor != cursor || s.request.is_none() {
                continue;
            }
            let full = Rectangle::from_size(s.size);
            let reported = if s.fresh {
                vec![full]
            } else if s.damage.is_empty() {
                continue;
            } else {
                std::mem::take(&mut s.damage)
            };
            s.fresh = false;
            s.damage.clear();
            let Some(r) = s.request.take() else { continue };
            let mut rects = reported.clone();
            rects.extend(r.client_damage.iter().filter_map(|d| d.intersection(full)));
            jobs.push((r, rects, reported));
        }
        for (r, rects, reported) in jobs {
            let finish = Finish {
                frame: r.frame,
                damage: reported,
            };
            self.mirror_copy(
                mirror,
                (0, 0).into(),
                rects,
                Dst::Buffer(r.buffer),
                Done::Ext(finish),
            );
        }
    }

    pub fn image_copy_source_gone(&mut self, key: &SourceKey) {
        for s in &mut self.protocols.image_copy.sessions {
            if &s.key == key {
                if let Some(r) = s.request.take() {
                    r.frame.failed(FailureReason::Stopped);
                }
                s.resource.stopped();
            }
        }
        self.protocols.image_copy.sessions.retain(|s| &s.key != key);
    }

    pub fn image_copy_finish(&mut self, f: Finish, ok: bool) {
        if !f.frame.is_alive() {
            return;
        }
        if !ok {
            f.frame.failed(FailureReason::Unknown);
            return;
        }
        f.frame.transform(WlTransform::Normal);
        for r in &f.damage {
            f.frame.damage(r.loc.x, r.loc.y, r.size.w, r.size.h);
        }
        let (hi, lo, ns) = time_words(self.clock.now().into());
        f.frame.presentation_time(hi, lo, ns);
        f.frame.ready();
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_output_image_capture_source_manager_v1::Request::CreateSource {
            source,
            output,
        } = request
        {
            let key = Output::from_resource(&output).map(SourceKey::Output);
            data_init.init(source, SourceData(key));
        }
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
            source,
            toplevel_handle,
        } = request
        {
            let key = state
                .toplevel_id_for_ext(&toplevel_handle)
                .map(SourceKey::Window);
            data_init.init(source, SourceData(key));
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceData> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ExtImageCaptureSourceV1,
        _: ext_image_capture_source_v1::Request,
        _: &SourceData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use ext_image_copy_capture_manager_v1::Request as R;
        match request {
            R::CreateSession {
                session,
                source,
                options,
            } => {
                let cursor = match options {
                    WEnum::Value(o) => o.contains(Options::PaintCursors),
                    WEnum::Unknown(_) => {
                        manager.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            "unknown option",
                        );
                        return;
                    }
                };
                let id = state.protocols.image_copy.next;
                state.protocols.image_copy.next += 1;
                let resource = data_init.init(session, SessionData(id));
                let key = source.data::<SourceData>().and_then(|d| d.0.clone());
                let geometry = key.as_ref().and_then(|k| state.source_geometry(k));
                let (Some(key), Some((size, _))) = (key, geometry) else {
                    resource.stopped();
                    return;
                };
                state.image_copy_constraints(&resource, size);
                state.protocols.image_copy.sessions.push(Session {
                    id,
                    resource,
                    key,
                    cursor,
                    size,
                    damage: Vec::new(),
                    fresh: true,
                    has_frame: false,
                    request: None,
                });
            }
            R::CreatePointerCursorSession { session, .. } => {
                data_init.init(session, ());
            }
            R::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } =
            request
        {
            // Cursor sessions are not offered (see the module comment).
            data_init.init(session, SessionData(u64::MAX)).stopped();
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, SessionData> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &SessionData,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_image_copy_capture_session_v1::Request::CreateFrame { frame } = request {
            let session = state.image_copy_session(data.0);
            if session.as_ref().is_some_and(|s| s.has_frame) {
                resource.post_error(
                    ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                    "the previous frame still exists",
                );
                return;
            }
            if let Some(s) = session {
                s.has_frame = true;
            }
            data_init.init(
                frame,
                FrameData {
                    session: data.0,
                    inner: Mutex::default(),
                },
            );
        }
    }

    fn destroyed(
        state: &mut State,
        _: ClientId,
        _: &ExtImageCopyCaptureSessionV1,
        data: &SessionData,
    ) {
        state
            .protocols
            .image_copy
            .sessions
            .retain(|s| s.id != data.0);
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for State {
    fn request(
        state: &mut State,
        _: &Client,
        frame: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &FrameData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use ext_image_copy_capture_frame_v1::Request as R;
        match request {
            R::AttachBuffer { buffer } => {
                if let Ok(mut inner) = data.inner.lock() {
                    inner.buffer = Some(buffer);
                }
            }
            R::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    frame.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        "damage out of range",
                    );
                    return;
                }
                if let Ok(mut inner) = data.inner.lock() {
                    inner
                        .damage
                        .push(Rectangle::new((x, y).into(), (width, height).into()));
                }
            }
            R::Capture => state.image_copy_capture(frame),
            R::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _: ClientId,
        resource: &ExtImageCopyCaptureFrameV1,
        data: &FrameData,
    ) {
        if let Some(s) = state.image_copy_session(data.session) {
            s.has_frame = false;
            if s.request.as_ref().is_some_and(|r| &r.frame == resource) {
                s.request = None;
            }
        }
    }
}
