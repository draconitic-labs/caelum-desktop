//! wlr-screencopy-unstable-v1, version 3 (grim, wf-recorder, older
//! portals), on the capture engine (`capture.rs`).
//!
//! `copy` is served after the dispatch that asked for it; `copy_with_damage`
//! waits for the next repaint that changes the region (the first one per
//! manager, output and cursor choice is served at once), and reports what
//! changed since that manager's previous copy. Frames are upright
//! (no `y_invert`), in the output's logical orientation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use smithay::backend::allocator::Fourcc;
use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::{
    self, ZwlrScreencopyManagerV1,
};
use smithay::reexports::wayland_server::backend::{ClientId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Point, Rectangle, Size};

use super::capture::{Done, Dst, Rect, SourceKey, buffer_fits, clip_to};
use crate::state::State;

/// What a frame captures.
#[derive(Debug)]
pub struct FrameData {
    manager: ObjectId,
    output: Option<Output>,
    cursor: bool,
    /// The region in the output's physical pixels.
    region: Rect,
    used: AtomicBool,
}

/// A frame with a buffer, waiting to be served.
#[derive(Debug)]
struct Waiting {
    frame: ZwlrScreencopyFrameV1,
    buffer: WlBuffer,
    with_damage: bool,
}

/// What changed for one manager since its last `copy_with_damage`.
#[derive(Debug)]
struct User {
    manager: ObjectId,
    output: Output,
    cursor: bool,
    damage: Vec<Rect>,
}

/// A copy on its way.
pub struct Finish {
    frame: ZwlrScreencopyFrameV1,
    /// Region-relative damage to report (`copy_with_damage` only).
    damage: Option<Vec<Rect>>,
}

#[derive(Debug, Default)]
pub struct Screencopy {
    waiting: Vec<Waiting>,
    users: Vec<User>,
}

impl Screencopy {
    pub fn new(dh: &DisplayHandle) -> Screencopy {
        dh.create_global::<State, ZwlrScreencopyManagerV1, _>(3, ());
        Screencopy::default()
    }
}

fn frame_data(frame: &ZwlrScreencopyFrameV1) -> Option<&FrameData> {
    frame.data::<FrameData>()
}

/// Splits a monotonic time into the protocol's three words.
pub fn time_words(t: Duration) -> (u32, u32, u32) {
    let secs = t.as_secs();
    ((secs >> 32) as u32, secs as u32, t.subsec_nanos())
}

impl State {
    fn screencopy_new_frame(
        &mut self,
        manager: &ZwlrScreencopyManagerV1,
        frame: New<ZwlrScreencopyFrameV1>,
        data_init: &mut DataInit<'_, State>,
        cursor: bool,
        output: Option<Output>,
        logical: Option<Rectangle<i32, Logical>>,
    ) {
        let region = output.as_ref().and_then(|o| {
            let (size, scale) = self.source_geometry(&SourceKey::Output(o.clone()))?;
            let full = Rectangle::from_size(size);
            match logical {
                None => Some(full),
                Some(r) => r
                    .to_f64()
                    .to_physical(scale)
                    .to_i32_round()
                    .intersection(full),
            }
        });
        let data = FrameData {
            manager: manager.id(),
            output: output.clone(),
            cursor,
            region: region.unwrap_or_default(),
            used: AtomicBool::new(false),
        };
        let frame = data_init.init(frame, data);
        let Some(region) = region.filter(|r| !r.is_empty()) else {
            frame.failed();
            return;
        };
        let (w, h) = (region.size.w as u32, region.size.h as u32);
        frame.buffer(wl_shm::Format::Xrgb8888, w, h, w * 4);
        if frame.version() >= 3 {
            if !self.render_modifiers(Fourcc::Xrgb8888).is_empty() {
                frame.linux_dmabuf(Fourcc::Xrgb8888 as u32, w, h);
            }
            frame.buffer_done();
        }
    }

    fn screencopy_copy(
        &mut self,
        frame: &ZwlrScreencopyFrameV1,
        buffer: WlBuffer,
        with_damage: bool,
    ) {
        let Some(data) = frame_data(frame) else {
            return;
        };
        if data.used.swap(true, Ordering::Relaxed) {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                "frame already used",
            );
            return;
        }
        if data.output.is_none() || data.region.is_empty() {
            frame.failed();
            return;
        }
        if !buffer_fits(&buffer, data.region.size) {
            frame.post_error(
                zwlr_screencopy_frame_v1::Error::InvalidBuffer,
                "wrong buffer size or format",
            );
            return;
        }
        self.protocols.screencopy.waiting.push(Waiting {
            frame: frame.clone(),
            buffer,
            with_damage,
        });
    }

    fn user_index(&self, manager: &ObjectId, output: &Output, cursor: bool) -> Option<usize> {
        self.protocols
            .screencopy
            .users
            .iter()
            .position(|u| &u.manager == manager && &u.output == output && u.cursor == cursor)
    }

    pub fn screencopy_waiting(&self) -> bool {
        !self.protocols.screencopy.waiting.is_empty()
    }

    /// Sources a waiting frame needs at a repaint.
    pub fn screencopy_wanted(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for w in &self.protocols.screencopy.waiting {
            if let Some(d) = frame_data(&w.frame)
                && let Some(o) = &d.output
            {
                push_key(keys, SourceKey::Output(o.clone()), d.cursor);
            }
        }
    }

    /// Sources a waiting frame needs now: plain copies, and a manager's
    /// first damage copy.
    pub fn screencopy_immediate(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for w in &self.protocols.screencopy.waiting {
            let Some(d) = frame_data(&w.frame) else {
                continue;
            };
            let Some(o) = &d.output else { continue };
            if !w.with_damage || self.user_index(&d.manager, o, d.cursor).is_none() {
                push_key(keys, SourceKey::Output(o.clone()), d.cursor);
            }
        }
    }

    /// Mirrors kept for damage bookkeeping.
    pub fn screencopy_users(&self, keys: &mut Vec<(SourceKey, bool)>) {
        for u in &self.protocols.screencopy.users {
            push_key(keys, SourceKey::Output(u.output.clone()), u.cursor);
        }
    }

    pub fn screencopy_damage(&mut self, key: &SourceKey, cursor: bool, damage: &[Rect]) {
        let SourceKey::Output(o) = key else { return };
        for u in &mut self.protocols.screencopy.users {
            if &u.output == o && u.cursor == cursor {
                u.damage.extend_from_slice(damage);
            }
        }
    }

    pub fn screencopy_serve(&mut self, key: &SourceKey, cursor: bool, mirror: usize) {
        let SourceKey::Output(o) = key else { return };
        let mut i = 0;
        while i < self.protocols.screencopy.waiting.len() {
            let w = &self.protocols.screencopy.waiting[i];
            let Some(d) = frame_data(&w.frame) else {
                self.protocols.screencopy.waiting.remove(i);
                continue;
            };
            if d.output.as_ref() != Some(o) || d.cursor != cursor {
                i += 1;
                continue;
            }
            let region = d.region;
            let report = if w.with_damage {
                match self.user_index(&d.manager, o, cursor) {
                    None => {
                        let manager = d.manager.clone();
                        self.protocols.screencopy.users.push(User {
                            manager,
                            output: o.clone(),
                            cursor,
                            damage: Vec::new(),
                        });
                        Some(vec![Rectangle::from_size(region.size)])
                    }
                    Some(u) => {
                        let user = &mut self.protocols.screencopy.users[u];
                        let changed = clip_to(&user.damage, region);
                        if changed.is_empty() {
                            i += 1;
                            continue;
                        }
                        user.damage.clear();
                        Some(changed)
                    }
                }
            } else {
                None
            };
            let w = self.protocols.screencopy.waiting.remove(i);
            let finish = Finish {
                frame: w.frame,
                damage: report,
            };
            self.mirror_copy(
                mirror,
                region.loc,
                vec![region],
                Dst::Buffer(w.buffer),
                Done::Wlr(finish),
            );
        }
    }

    pub fn screencopy_source_gone(&mut self, key: &SourceKey) {
        let SourceKey::Output(o) = key else { return };
        let sc = &mut self.protocols.screencopy;
        sc.users.retain(|u| &u.output != o);
        sc.waiting.retain(|w| {
            let mine = frame_data(&w.frame).is_some_and(|d| d.output.as_ref() == Some(o));
            if mine {
                w.frame.failed();
            }
            !mine
        });
    }

    pub fn screencopy_finish(&mut self, f: Finish, ok: bool) {
        if !f.frame.is_alive() {
            return;
        }
        if !ok {
            f.frame.failed();
            return;
        }
        f.frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
        if let Some(damage) = f.damage
            && f.frame.version() >= 2
        {
            for r in damage {
                f.frame.damage(
                    r.loc.x as u32,
                    r.loc.y as u32,
                    r.size.w as u32,
                    r.size.h as u32,
                );
            }
        }
        let (hi, lo, ns) = time_words(self.clock.now().into());
        f.frame.ready(hi, lo, ns);
    }
}

fn push_key(keys: &mut Vec<(SourceKey, bool)>, key: SourceKey, cursor: bool) {
    if !keys.iter().any(|(k, c)| k == &key && *c == cursor) {
        keys.push((key, cursor));
    }
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn bind(
        _state: &mut State,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _data: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _client: &Client,
        manager: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_screencopy_manager_v1::Request as R;
        match request {
            R::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                let output = Output::from_resource(&output);
                state.screencopy_new_frame(
                    manager,
                    frame,
                    data_init,
                    overlay_cursor != 0,
                    output,
                    None,
                );
            }
            R::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let output = Output::from_resource(&output);
                let r = Rectangle::new(
                    Point::from((x, y)),
                    Size::from((width.max(0), height.max(0))),
                );
                state.screencopy_new_frame(
                    manager,
                    frame,
                    data_init,
                    overlay_cursor != 0,
                    output,
                    Some(r),
                );
            }
            R::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _client: ClientId,
        resource: &ZwlrScreencopyManagerV1,
        _data: &(),
    ) {
        let id = resource.id();
        state.protocols.screencopy.users.retain(|u| u.manager != id);
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, FrameData> for State {
    fn request(
        state: &mut State,
        _client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        _data: &FrameData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_screencopy_frame_v1::Request as R;
        match request {
            R::Copy { buffer } => state.screencopy_copy(frame, buffer, false),
            R::CopyWithDamage { buffer } => state.screencopy_copy(frame, buffer, true),
            R::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _client: ClientId,
        resource: &ZwlrScreencopyFrameV1,
        _data: &FrameData,
    ) {
        state
            .protocols
            .screencopy
            .waiting
            .retain(|w| &w.frame != resource);
    }
}
