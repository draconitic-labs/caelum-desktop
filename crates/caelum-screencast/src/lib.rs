//! The PipeWire producer behind Caelum's screen casts.
//!
//! The compositor owns a [`Casts`] while any cast runs and drives it from its
//! own event loop:
//!
//! 1. [`Casts::start`] a stream for a source; hand the node id from
//!    [`CastEvent::Ready`] to the portal.
//! 2. Poll [`Casts::fd`]; when readable, call [`Casts::dispatch`] and handle
//!    [`Casts::events`].
//! 3. Each time the source's pixels change, report the damage
//!    ([`Casts::damage`]). When [`Casts::due`] says a frame is wanted (or at
//!    [`Casts::next_deadline`]), [`Casts::dequeue`] a buffer, copy the
//!    [`Frame::repair`] rectangles of the composed frame into
//!    [`Frame::target`], and once the copy has finished on the GPU,
//!    [`Casts::queue`] it.
//!
//! No frame is produced while nothing changes, a buffer gets only the pixels
//! that changed since it was last written, and the formats offered are the
//! ones the compositor renders, so nothing is converted.

pub mod damage;
pub mod format;
pub mod pace;

pub use damage::Rect;
pub use format::{Format, Kind, Negotiated};

use damage::Journal;
use format::{MOD_INVALID, as_pod, buffer_params, enum_formats, parse_format, shm_stride};
use pace::Pacer;
use pipewire as pw;
use pw::spa::sys as s;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// The most rounds of PipeWire's loop in one [`Casts::dispatch`].
const DISPATCH_ROUNDS: usize = 64;

/// Allocates DMA-BUFs the compositor can render into: its GBM device on the
/// render node. The library never touches the GPU itself.
pub trait Allocator {
    /// The compositor's handle for one buffer (its import as a render target).
    type Buffer;
    /// A `width`×`height` buffer of `fourcc` with one of `modifiers`, or
    /// `None` when none of them can be allocated.
    fn allocate(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Option<Dmabuf<Self::Buffer>>;
}

/// An allocated DMA-BUF.
pub struct Dmabuf<B> {
    pub buffer: B,
    /// The modifier the allocator chose.
    pub modifier: u64,
    pub planes: Vec<Plane>,
}

pub struct Plane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// For a compositor (or a test) without DMA-BUF: every cast uses shared memory.
pub struct NoDmabuf;

impl Allocator for NoDmabuf {
    type Buffer = ();
    fn allocate(&mut self, _: u32, _: u32, _: u32, _: &[u64]) -> Option<Dmabuf<()>> {
        None
    }
}

/// What to cast.
#[derive(Clone, Debug)]
pub struct StreamSpec {
    /// The node's name, shown in PipeWire tools.
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// The most frames per second ever sent (the output's refresh rate).
    pub max_fps: u32,
    /// What the compositor can render into, best first.
    pub formats: Vec<Format>,
    /// Send the pointer as cursor metadata.
    pub cursor_metadata: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastEvent {
    /// The stream's node exists; consumers may connect to `node_id`.
    Ready {
        stream: StreamId,
        node_id: u32,
        serial: Option<u64>,
    },
    /// A consumer is connected and wants frames in this format.
    Streaming {
        stream: StreamId,
        format: Negotiated,
    },
    /// The consumer paused or went away; no frames are wanted.
    Paused { stream: StreamId },
    /// The stream failed and is gone; [`Casts::stop`] it.
    Closed { stream: StreamId, error: String },
}

/// The pointer, for cursor metadata. Positions are in the cast's pixels.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    /// The image, when it changed since the last frame (consumers keep the
    /// last one they got).
    pub bitmap: Option<Bitmap<'a>>,
}

/// Premultiplied ARGB8888 (bytes B, G, R, A).
pub struct Bitmap<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixels: &'a [u8],
}

/// Shared memory a frame is written into.
pub struct Shm {
    ptr: *mut u8,
    len: usize,
    fd: OwnedFd,
}

impl Shm {
    fn new(len: usize) -> io::Result<Shm> {
        // SAFETY: a NUL-terminated name; flags are valid.
        let raw = unsafe {
            libc::memfd_create(
                c"caelum-screencast".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new descriptor owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: plain syscalls on the descriptor just created.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: mapping `len` bytes of a file of that size.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Shm {
            ptr: ptr.cast(),
            len,
            fd,
        })
    }

    /// The buffer's bytes, `stride` bytes per row.
    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is `len` bytes and lives as long as `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `new` mapped.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// Where a frame's pixels go.
pub enum Target<B> {
    /// Blit the repair rectangles into this buffer.
    Dmabuf(Rc<B>),
    /// Copy (read back) the repair rectangles into this memory.
    Shm {
        memory: Rc<RefCell<Shm>>,
        stride: u32,
    },
}

/// A buffer taken from a stream, to fill and [`Casts::queue`]. Every frame
/// dequeued must be queued (a frame that could not be drawn is queued with
/// `corrupted` set).
pub struct Frame<B> {
    pub stream: StreamId,
    pub target: Target<B>,
    /// The rectangles to copy from the composed frame: what changed since
    /// this buffer was last written. Empty when it is already current
    /// (a cursor-only update).
    pub repair: Vec<Rect>,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    /// Nothing usable was drawn; consumers are told to skip this frame.
    pub corrupted: bool,
    slot: u64,
    /// The journal position the contents will be as of.
    seq: u64,
}

enum Mem<B> {
    Shm(Rc<RefCell<Shm>>),
    Dmabuf { buffer: Rc<B>, _fds: Vec<OwnedFd> },
}

struct Slot<B> {
    key: u64,
    pw: *mut pw::sys::pw_buffer,
    mem: Mem<B>,
    /// The journal position the contents are as of; `None`: never written.
    written: Option<u64>,
}

/// One stream's state, shared with its PipeWire callbacks.
struct Shared<A: Allocator> {
    id: StreamId,
    spec: StreamSpec,
    alloc: Rc<RefCell<A>>,
    events: Rc<RefCell<VecDeque<CastEvent>>>,
    negotiated: Option<Negotiated>,
    /// The format and modifier fixed by a test allocation.
    fixed: Option<(u32, u64)>,
    slots: Vec<Slot<A::Buffer>>,
    next_key: u64,
    journal: Journal,
    pacer: Pacer,
    streaming: bool,
    announced: bool,
    /// The journal position of the last frame sent.
    sent_seq: Option<u64>,
    header_seq: u64,
    /// Whole frames still to send after the consumer (re)started. PipeWire
    /// does not deliver the first frame queued after a stream starts
    /// streaming (observed with 1.6.12 and an async consumer), so the first
    /// frame is followed by a second whole one even if nothing changes;
    /// otherwise a still screen would leave the consumer with nothing.
    whole: u8,
}

impl<A: Allocator> Shared<A> {
    fn push(&self, e: CastEvent) {
        self.events.borrow_mut().push_back(e);
    }

    fn formats(&self) -> Vec<Vec<u8>> {
        enum_formats(
            &self.spec.formats,
            self.spec.width,
            self.spec.height,
            self.spec.max_fps,
            self.fixed,
        )
    }

    /// A consumer settled on a format: returns the params to announce.
    fn format_changed(&mut self, n: Negotiated) -> Vec<Vec<u8>> {
        match &n.kind {
            Kind::Fixate(mods) => {
                // PipeWire's procedure: test-allocate with every offered
                // modifier, then offer the one the allocator chose.
                let usable: Vec<u64> = mods.iter().copied().filter(|m| *m != MOD_INVALID).collect();
                let usable = if usable.is_empty() {
                    mods.clone()
                } else {
                    usable
                };
                let chosen = self
                    .alloc
                    .borrow_mut()
                    .allocate(n.width, n.height, n.fourcc, &usable)
                    .map(|d| d.modifier);
                match chosen {
                    Some(m) => self.fixed = Some((n.fourcc, m)),
                    None => {
                        // This format cannot be allocated: stop offering it as DMA-BUF.
                        for f in self
                            .spec
                            .formats
                            .iter_mut()
                            .filter(|f| f.fourcc == n.fourcc)
                        {
                            f.modifiers.clear();
                        }
                        self.fixed = None;
                    }
                }
                self.negotiated = None;
                self.formats()
            }
            Kind::Dmabuf(m) => {
                let planes = self
                    .alloc
                    .borrow_mut()
                    .allocate(n.width, n.height, n.fourcc, &[*m])
                    .map(|d| d.planes.len() as u32);
                match planes {
                    Some(planes) => {
                        let p = buffer_params(&n, planes, self.spec.cursor_metadata);
                        self.accept(n);
                        p
                    }
                    None => {
                        for f in self
                            .spec
                            .formats
                            .iter_mut()
                            .filter(|f| f.fourcc == n.fourcc)
                        {
                            f.modifiers.clear();
                        }
                        self.fixed = None;
                        self.negotiated = None;
                        self.formats()
                    }
                }
            }
            Kind::Shm => {
                let p = buffer_params(&n, 1, self.spec.cursor_metadata);
                self.accept(n);
                p
            }
        }
    }

    fn accept(&mut self, n: Negotiated) {
        let fps = match (self.spec.max_fps, n.max_fps) {
            (0, c) => c,
            (p, 0) => p,
            (p, c) => p.min(c),
        };
        self.pacer.set_max_fps(fps);
        self.journal.resize(n.width, n.height);
        self.pacer.changed();
        self.negotiated = Some(n);
    }

    /// PipeWire asks for a buffer's memory.
    ///
    /// # Safety
    /// `buf` is a valid `pw_buffer` whose data and chunk arrays PipeWire
    /// allocated for the negotiated params.
    unsafe fn add_buffer(&mut self, buf: *mut pw::sys::pw_buffer) {
        let Some(n) = self.negotiated.clone() else {
            return;
        };
        // SAFETY: per the caller, valid for the call.
        let sb = unsafe { &mut *(*buf).buffer };
        if sb.n_datas == 0 {
            return;
        }
        // SAFETY: `datas` holds `n_datas` entries.
        let datas = unsafe { std::slice::from_raw_parts_mut(sb.datas, sb.n_datas as usize) };
        let allowed = datas[0].type_;
        let mem = match n.kind {
            Kind::Dmabuf(m) if allowed & (1 << s::SPA_DATA_DmaBuf) != 0 => {
                let Some(d) = self
                    .alloc
                    .borrow_mut()
                    .allocate(n.width, n.height, n.fourcc, &[m])
                else {
                    return;
                };
                if d.planes.len() != datas.len() {
                    return;
                }
                for (i, (data, plane)) in datas.iter_mut().zip(&d.planes).enumerate() {
                    data.type_ = s::SPA_DATA_DmaBuf;
                    data.flags = s::SPA_DATA_FLAG_READWRITE;
                    data.fd = i64::from(plane.fd.as_raw_fd());
                    data.mapoffset = 0;
                    data.maxsize = if i == 0 { plane.stride * n.height } else { 0 };
                    data.data = std::ptr::null_mut();
                    // SAFETY: PipeWire gives every data a chunk.
                    let chunk = unsafe { &mut *data.chunk };
                    chunk.offset = plane.offset;
                    chunk.size = data.maxsize;
                    chunk.stride = plane.stride as i32;
                    chunk.flags = 0;
                }
                Mem::Dmabuf {
                    buffer: Rc::new(d.buffer),
                    _fds: d.planes.into_iter().map(|p| p.fd).collect(),
                }
            }
            Kind::Shm if allowed & (1 << s::SPA_DATA_MemFd) != 0 => {
                let stride = shm_stride(n.width);
                let len = (stride * n.height) as usize;
                let Ok(shm) = Shm::new(len) else { return };
                let data = &mut datas[0];
                data.type_ = s::SPA_DATA_MemFd;
                data.flags = s::SPA_DATA_FLAG_READWRITE;
                data.fd = i64::from(shm.fd.as_raw_fd());
                data.mapoffset = 0;
                data.maxsize = len as u32;
                data.data = shm.ptr.cast();
                // SAFETY: PipeWire gives every data a chunk.
                let chunk = unsafe { &mut *data.chunk };
                chunk.offset = 0;
                chunk.size = len as u32;
                chunk.stride = stride as i32;
                chunk.flags = 0;
                Mem::Shm(Rc::new(RefCell::new(shm)))
            }
            _ => return,
        };
        self.next_key += 1;
        self.slots.push(Slot {
            key: self.next_key,
            pw: buf,
            mem,
            written: None,
        });
    }

    fn state_changed(&mut self, stream: &pw::stream::Stream, new: StreamState) {
        match new {
            StreamState::Paused => {
                if !self.announced {
                    self.announced = true;
                    let serial = stream
                        .properties()
                        .get("object.serial")
                        .and_then(|v| v.parse().ok());
                    self.push(CastEvent::Ready {
                        stream: self.id,
                        node_id: stream.node_id(),
                        serial,
                    });
                } else if self.streaming {
                    self.streaming = false;
                    self.push(CastEvent::Paused { stream: self.id });
                }
            }
            StreamState::Streaming => {
                self.streaming = true;
                self.whole = 2;
                self.sent_seq = None;
                self.pacer.changed();
                if let Some(format) = self.negotiated.clone() {
                    self.push(CastEvent::Streaming {
                        stream: self.id,
                        format,
                    });
                }
            }
            StreamState::Error(e) => {
                self.streaming = false;
                self.push(CastEvent::Closed {
                    stream: self.id,
                    error: e,
                });
            }
            StreamState::Unconnected => {
                if self.announced {
                    self.streaming = false;
                    self.push(CastEvent::Closed {
                        stream: self.id,
                        error: "disconnected from PipeWire".into(),
                    });
                }
            }
            StreamState::Connecting => {}
        }
    }
}

struct Cast<A: Allocator> {
    shared: Rc<RefCell<Shared<A>>>,
    // Field order is drop order: the listener goes before the stream.
    _listener: StreamListener<()>,
    stream: StreamRc,
}

/// Every running cast, on one PipeWire connection.
pub struct Casts<A: Allocator + 'static> {
    casts: Vec<(StreamId, Cast<A>)>,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    lp: pw::loop_::LoopRc,
    alloc: Rc<RefCell<A>>,
    events: Rc<RefCell<VecDeque<CastEvent>>>,
    next_id: u64,
}

fn pw_err(e: pw::Error) -> io::Error {
    io::Error::other(e.to_string())
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// The metadata block of `type_` in a buffer, with its size.
///
/// # Safety
/// `sb` is a valid `spa_buffer`.
unsafe fn find_meta(sb: &s::spa_buffer, type_: u32) -> Option<(*mut u8, usize)> {
    if sb.n_metas == 0 {
        return None;
    }
    // SAFETY: `metas` holds `n_metas` entries.
    let metas = unsafe { std::slice::from_raw_parts(sb.metas, sb.n_metas as usize) };
    metas
        .iter()
        .find(|m| m.type_ == type_ && !m.data.is_null())
        .map(|m| (m.data.cast::<u8>(), m.size as usize))
}

impl<A: Allocator + 'static> Casts<A> {
    /// Connects to PipeWire (the session's daemon, or `$PIPEWIRE_REMOTE`).
    pub fn new(alloc: A) -> io::Result<Casts<A>> {
        pw::init();
        let lp = pw::loop_::LoopRc::new(None).map_err(pw_err)?;
        let context = pw::context::ContextRc::new(&lp, None).map_err(pw_err)?;
        let core = context.connect_rc(None).map_err(pw_err)?;
        Ok(Casts {
            casts: Vec::new(),
            core,
            _context: context,
            lp,
            alloc: Rc::new(RefCell::new(alloc)),
            events: Rc::new(RefCell::new(VecDeque::new())),
            next_id: 1,
        })
    }

    /// Poll this for readability, then call [`Casts::dispatch`].
    pub fn fd(&self) -> RawFd {
        self.lp.fd().as_raw_fd()
    }

    /// Handles what PipeWire sent. Never blocks; what is left after
    /// [`DISPATCH_ROUNDS`] keeps the fd readable for the next call, so a
    /// source that is always ready cannot hold the caller.
    pub fn dispatch(&mut self) {
        for _ in 0..DISPATCH_ROUNDS {
            if self.lp.iterate(pw::loop_::Timeout::None) <= 0 {
                break;
            }
        }
    }

    /// What happened since the last call.
    pub fn events(&mut self) -> Vec<CastEvent> {
        self.events.borrow_mut().drain(..).collect()
    }

    /// Creates a stream; [`CastEvent::Ready`] follows with its node id.
    pub fn start(&mut self, spec: StreamSpec) -> io::Result<StreamId> {
        let id = StreamId(self.next_id);
        self.next_id += 1;
        let props = pw::properties::properties! {
            "media.class" => "Video/Source",
            "media.role" => "Screen",
            "node.name" => spec.name.as_str(),
            "node.description" => spec.name.as_str(),
        };
        let stream = StreamRc::new(self.core.clone(), &spec.name, props).map_err(pw_err)?;
        let shared = Rc::new(RefCell::new(Shared {
            id,
            journal: Journal::new(spec.width, spec.height),
            pacer: Pacer::new(spec.max_fps),
            spec,
            alloc: self.alloc.clone(),
            events: self.events.clone(),
            negotiated: None,
            fixed: None,
            slots: Vec::new(),
            next_key: 0,
            streaming: false,
            announced: false,
            sent_seq: None,
            header_seq: 0,
            whole: 2,
        }));
        let (sh1, sh2, sh3, sh4) = (
            shared.clone(),
            shared.clone(),
            shared.clone(),
            shared.clone(),
        );
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |stream, _, _old, new| {
                if let Ok(mut sh) = sh1.try_borrow_mut() {
                    sh.state_changed(stream, new);
                }
            })
            .param_changed(move |stream, _, id, pod| {
                if id != s::SPA_PARAM_Format {
                    return;
                }
                let params = {
                    let Ok(mut sh) = sh2.try_borrow_mut() else {
                        return;
                    };
                    match pod.and_then(parse_format) {
                        Some(n) => sh.format_changed(n),
                        None => {
                            sh.negotiated = None;
                            return;
                        }
                    }
                };
                let mut pods: Vec<&pw::spa::pod::Pod> = params.iter().map(|b| as_pod(b)).collect();
                if let Err(e) = stream.update_params(&mut pods) {
                    eprintln!("caelum-screencast: announcing params: {e}");
                }
            })
            .add_buffer(move |_, _, buf| {
                if let Ok(mut sh) = sh3.try_borrow_mut() {
                    // SAFETY: PipeWire hands a valid buffer for the negotiated params.
                    unsafe { sh.add_buffer(buf) };
                }
            })
            .remove_buffer(move |_, _, buf| {
                if let Ok(mut sh) = sh4.try_borrow_mut() {
                    sh.slots.retain(|slot| slot.pw != buf);
                }
            })
            .register()
            .map_err(pw_err)?;
        let params = shared.borrow().formats();
        let mut pods: Vec<&pw::spa::pod::Pod> = params.iter().map(|b| as_pod(b)).collect();
        stream
            .connect(
                pw::spa::utils::Direction::Output,
                None,
                StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
                &mut pods,
            )
            .map_err(pw_err)?;
        self.casts.push((
            id,
            Cast {
                shared,
                _listener: listener,
                stream,
            },
        ));
        Ok(id)
    }

    /// Ends a stream (its consumers see it disappear).
    pub fn stop(&mut self, id: StreamId) {
        if let Some(i) = self.casts.iter().position(|(c, _)| *c == id) {
            let (_, cast) = self.casts.remove(i);
            let _ = cast.stream.disconnect();
            drop(cast);
        }
        self.events.borrow_mut().retain(|e| !matches!(e, CastEvent::Ready { stream, .. } | CastEvent::Streaming { stream, .. } | CastEvent::Paused { stream } | CastEvent::Closed { stream, .. } if *stream == id));
    }

    /// No stream is left: the compositor may drop the `Casts`.
    pub fn is_empty(&self) -> bool {
        self.casts.is_empty()
    }

    fn cast(&self, id: StreamId) -> Option<&Cast<A>> {
        self.casts.iter().find(|(c, _)| *c == id).map(|(_, c)| c)
    }

    /// The source changed size (a window was resized): renegotiate.
    pub fn resize(&mut self, id: StreamId, width: u32, height: u32) {
        let Some(cast) = self.cast(id) else { return };
        let params = {
            let mut sh = cast.shared.borrow_mut();
            if sh.spec.width == width && sh.spec.height == height {
                return;
            }
            sh.spec.width = width;
            sh.spec.height = height;
            sh.fixed = None;
            sh.journal.resize(width, height);
            sh.formats()
        };
        let mut pods: Vec<&pw::spa::pod::Pod> = params.iter().map(|b| as_pod(b)).collect();
        let _ = cast.stream.update_params(&mut pods);
    }

    /// These pixels of the source changed (in the cast's pixels). Pass no
    /// rectangles for a change outside the pixels, such as the pointer
    /// moving in metadata mode.
    pub fn damage(&mut self, id: StreamId, rects: &[Rect]) {
        let Some(cast) = self.cast(id) else { return };
        let mut sh = cast.shared.borrow_mut();
        sh.journal.add(rects);
        sh.pacer.changed();
    }

    /// A frame is wanted now.
    pub fn due(&self, id: StreamId, now: Instant) -> bool {
        self.cast(id).is_some_and(|c| {
            let sh = c.shared.borrow();
            sh.streaming && sh.negotiated.is_some() && sh.pacer.due(now)
        })
    }

    /// The streams that want a frame now.
    pub fn due_streams(&self, now: Instant) -> Vec<StreamId> {
        self.casts
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| self.due(*id, now))
            .collect()
    }

    /// The earliest time a stream will want a frame, for a timer.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.casts
            .iter()
            .filter_map(|(_, c)| {
                let sh = c.shared.borrow();
                (sh.streaming && sh.negotiated.is_some())
                    .then(|| sh.pacer.deadline())
                    .flatten()
            })
            .min()
    }

    /// Takes a free buffer to draw the next frame into. Call it right before
    /// copying: the repair region is computed from the damage reported so far.
    /// `None` when the consumer holds every buffer; [`Casts::next_deadline`]
    /// then names a time to try again.
    pub fn dequeue(&mut self, id: StreamId, now: Instant) -> Option<Frame<A::Buffer>> {
        let cast = self.cast(id)?;
        let mut sh = cast.shared.borrow_mut();
        let n = sh.negotiated.clone()?;
        if !sh.streaming {
            return None;
        }
        // SAFETY: the stream is alive; a null result means no free buffer.
        let buf = unsafe { cast.stream.dequeue_raw_buffer() };
        if buf.is_null() {
            sh.pacer.retry_at(now + Duration::from_millis(4));
            return None;
        }
        let seq = sh.journal.head();
        let Some(slot) = sh.slots.iter().find(|x| x.pw == buf) else {
            // A buffer without memory (allocation failed): give it back unused.
            // SAFETY: returning the buffer just dequeued.
            unsafe { mark_corrupted(buf) };
            // SAFETY: as above.
            unsafe { cast.stream.queue_raw_buffer(buf) };
            sh.pacer.retry_at(now + Duration::from_millis(4));
            return None;
        };
        let repair = sh.journal.repair(slot.written);
        let target = match &slot.mem {
            Mem::Shm(m) => Target::Shm {
                memory: m.clone(),
                stride: shm_stride(n.width),
            },
            Mem::Dmabuf { buffer, .. } => Target::Dmabuf(buffer.clone()),
        };
        Some(Frame {
            stream: id,
            target,
            repair,
            width: n.width,
            height: n.height,
            fourcc: n.fourcc,
            corrupted: false,
            slot: slot.key,
            seq,
        })
    }

    /// Sends a filled frame, with the pointer when casting with cursor
    /// metadata (`None`: the pointer is not over the cast).
    pub fn queue(&mut self, frame: Frame<A::Buffer>, cursor: Option<&Cursor>) {
        let Some(cast) = self.cast(frame.stream) else {
            return;
        };
        let now_ns = monotonic_ns();
        let mut sh = cast.shared.borrow_mut();
        let damage = sh.journal.between(sh.sent_seq, frame.seq);
        let cursor_meta = sh.spec.cursor_metadata;
        let Some(slot) = sh.slots.iter_mut().find(|x| x.key == frame.slot) else {
            // The buffer went away with a renegotiation: draw again.
            sh.pacer.changed();
            return;
        };
        let buf = slot.pw;
        if !frame.corrupted {
            slot.written = Some(frame.seq);
        }
        sh.header_seq += 1;
        let header_seq = sh.header_seq;
        // SAFETY: `buf` is the dequeued buffer, still owned by the stream.
        unsafe {
            let sb = &mut *(*buf).buffer;
            write_header(sb, now_ns, header_seq, frame.corrupted);
            write_damage(sb, &damage);
            if cursor_meta {
                write_cursor(sb, cursor);
            }
            let data = &mut *sb.datas;
            (*data.chunk).flags = if frame.corrupted {
                s::SPA_CHUNK_FLAG_CORRUPTED as i32
            } else {
                0
            };
            cast.stream.queue_raw_buffer(buf);
        }
        if !frame.corrupted {
            sh.sent_seq = Some(frame.seq);
            if sh.whole > 0 {
                sh.whole -= 1;
            }
        }
        let again = sh.whole > 0;
        if again {
            // The next frame reports whole damage too: the consumer may not
            // have this one.
            sh.sent_seq = None;
        }
        let changed_meanwhile = sh.journal.head() > frame.seq || frame.corrupted || again;
        sh.pacer.sent(Instant::now());
        if changed_meanwhile {
            sh.pacer.changed();
        }
        drop(sh);
        // A consumer that is just leaving took the stream out of its
        // running state: there is nothing to trigger.
        if let Err(e) = cast.stream.trigger_process()
            && cast.stream.state() == StreamState::Streaming
        {
            eprintln!("caelum-screencast: trigger: {e}");
        }
    }
}

/// # Safety
/// `buf` is a valid dequeued buffer.
unsafe fn mark_corrupted(buf: *mut pw::sys::pw_buffer) {
    // SAFETY: per the caller.
    unsafe {
        let sb = &mut *(*buf).buffer;
        write_header(sb, monotonic_ns(), 0, true);
        if sb.n_datas > 0 {
            (*(*sb.datas).chunk).flags = s::SPA_CHUNK_FLAG_CORRUPTED as i32;
        }
    }
}

/// # Safety
/// `sb` is a valid buffer.
unsafe fn write_header(sb: &mut s::spa_buffer, pts: i64, seq: u64, corrupted: bool) {
    // SAFETY: per the caller.
    if let Some((p, size)) = unsafe { find_meta(sb, s::SPA_META_Header) }
        && size >= std::mem::size_of::<s::spa_meta_header>()
    {
        let h = p.cast::<s::spa_meta_header>();
        // SAFETY: the block holds a header.
        unsafe {
            h.write_unaligned(s::spa_meta_header {
                flags: if corrupted {
                    s::SPA_META_HEADER_FLAG_CORRUPTED
                } else {
                    0
                },
                offset: 0,
                pts,
                dts_offset: 0,
                seq,
            })
        };
    }
}

/// # Safety
/// `sb` is a valid buffer.
unsafe fn write_damage(sb: &mut s::spa_buffer, damage: &[Rect]) {
    // SAFETY: per the caller.
    let Some((p, size)) = (unsafe { find_meta(sb, s::SPA_META_VideoDamage) }) else {
        return;
    };
    let cap = size / std::mem::size_of::<s::spa_meta_region>();
    if cap == 0 {
        return;
    }
    let region = |r: Rect| s::spa_meta_region {
        region: s::spa_region {
            position: s::spa_point { x: r.x, y: r.y },
            size: s::spa_rectangle {
                width: r.w.max(0) as u32,
                height: r.h.max(0) as u32,
            },
        },
    };
    let regions = p.cast::<s::spa_meta_region>();
    let list: Vec<Rect> = if damage.len() > cap {
        vec![damage.iter().fold(Rect::default(), |h, r| h.hull(*r))]
    } else {
        damage.to_vec()
    };
    for (i, r) in list.iter().enumerate() {
        // SAFETY: `i < cap`, inside the block.
        unsafe { regions.add(i).write_unaligned(region(*r)) };
    }
    if list.len() < cap {
        // An empty region ends the list.
        // SAFETY: `list.len() < cap`.
        unsafe {
            regions
                .add(list.len())
                .write_unaligned(region(Rect::default()))
        };
    }
}

/// # Safety
/// `sb` is a valid buffer.
unsafe fn write_cursor(sb: &mut s::spa_buffer, cursor: Option<&Cursor>) {
    // SAFETY: per the caller.
    let Some((p, size)) = (unsafe { find_meta(sb, s::SPA_META_Cursor) }) else {
        return;
    };
    let head = std::mem::size_of::<s::spa_meta_cursor>();
    if size < head {
        return;
    }
    let mc = p.cast::<s::spa_meta_cursor>();
    let Some(c) = cursor else {
        // SAFETY: the block holds a cursor header.
        unsafe {
            mc.write_unaligned(s::spa_meta_cursor {
                id: 0,
                flags: 0,
                position: s::spa_point { x: 0, y: 0 },
                hotspot: s::spa_point { x: 0, y: 0 },
                bitmap_offset: 0,
            })
        };
        return;
    };
    let mut bitmap_offset = 0;
    if let Some(b) = &c.bitmap {
        let bm_head = std::mem::size_of::<s::spa_meta_bitmap>();
        let row = (b.width * 4) as usize;
        let need = head + bm_head + row * b.height as usize;
        if need <= size
            && b.pixels.len() >= b.stride as usize * (b.height as usize).saturating_sub(1) + row
        {
            bitmap_offset = head as u32;
            // SAFETY: `need <= size`: the bitmap header and pixels fit the block.
            unsafe {
                let bm = p.add(head).cast::<s::spa_meta_bitmap>();
                bm.write_unaligned(s::spa_meta_bitmap {
                    format: s::SPA_VIDEO_FORMAT_BGRA,
                    size: s::spa_rectangle {
                        width: b.width,
                        height: b.height,
                    },
                    stride: row as i32,
                    offset: bm_head as u32,
                });
                let dst = p.add(head + bm_head);
                for y in 0..b.height as usize {
                    std::ptr::copy_nonoverlapping(
                        b.pixels.as_ptr().add(y * b.stride as usize),
                        dst.add(y * row),
                        row,
                    );
                }
            }
        }
    }
    // SAFETY: the block holds a cursor header.
    unsafe {
        mc.write_unaligned(s::spa_meta_cursor {
            id: 1,
            flags: 0,
            position: s::spa_point { x: c.x, y: c.y },
            hotspot: s::spa_point {
                x: c.hotspot_x,
                y: c.hotspot_y,
            },
            bitmap_offset,
        })
    };
}
