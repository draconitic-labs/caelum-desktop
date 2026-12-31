//! The wallpaper's own Wayland connection, run on wisp's event loop.
//!
//! One background layer surface per output carries the still: a colour is
//! a 1×1 buffer scaled by the viewporter (or a full-size buffer without
//! one); an image, and Deskloop's fallback, is decoded and scaled once into
//! a memfd that Caelum unmaps right away. Deskloop's frames go on two
//! subsurface planes above it, so a new wallpaper crossfades over the old
//! one, or over the still, through `wp_alpha_modifier_v1`: the compositor
//! blends, no pixel is touched here. The frames themselves are never
//! copied by the shell. A renderer with a frame socket hands its three
//! slots over once as dmabufs when it draws on the compositor's GPU, so a
//! frame never leaves VRAM; otherwise the mailbox file becomes a `wl_shm`
//! pool with one buffer per slot. Each new frame costs four requests
//! (attach, damage, frame, commit). With a socket it is announced rather
//! than polled for, and a renderer whose outputs all have their wallpaper
//! covered (the compositor says which) is told to stop drawing.

use super::deskloop::{self, Controller, FeedSocket, Hello, Slots, Status, Watch};
use super::dmabuf::{self, Feedback};
use super::image::{self, Pixels};
use super::mailbox::Mailbox;
use super::schedule::{Look, Schedule};
use caelum_config::{Fill, Wallpaper};
use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use wayland_client::backend::ReadEventsGuard;
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_output::{self, Transform, WlOutput};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1;
use wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_v1::WpAlphaModifierV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, ZwlrLayerSurfaceV1,
};
use wisp::ext::{LoopSource, PollFd};

/// The Deskloop plugin's background, shown when there is no fallback.
const DESKLOOP_BACKGROUND: u32 = 0xff12_131a;
/// How long a crossfade between wallpapers takes.
const FADE: Duration = Duration::from_millis(700);
/// How long the last frame of a renderer that died stays up, for the
/// controller's replacement (it starts one a second later) to take over.
const GRACE: Duration = Duration::from_secs(10);
/// "When the renderer says so": the next look of a feed with a socket.
const NEVER: Duration = Duration::from_secs(3600);

/// Shared with the shell, on the same thread: the shell writes what it
/// knows (visibility, lock, config), the wallpaper reads it before every
/// sleep.
#[derive(Default)]
pub struct Control {
    /// The compositor's IPC is up, so `on_screen` and `locked` mean
    /// something. Without it nothing is held and nothing is sent.
    pub connected: Cell<bool>,
    /// Some of the wallpaper is on screen (`DesktopFocused` on the bus).
    pub on_screen: Cell<bool>,
    pub locked: Cell<bool>,
    /// Outputs whose wallpaper the compositor reports covered.
    pub hidden: RefCell<Vec<String>>,
    /// A new wallpaper config to apply.
    pub config: RefCell<Option<Wallpaper>>,
    /// Pointer over the desktop, from the icons layer: output name,
    /// position in 0..1, click.
    pub pointer: RefCell<Option<(String, f64, f64, bool)>>,
}

impl Control {
    /// The wallpaper stands still: nothing of it is on screen, or the
    /// screen is locked.
    pub fn hold(&self) -> bool {
        self.locked() || (self.connected.get() && !self.on_screen.get())
    }

    /// The screen is locked: nothing is shown, not even a new wallpaper.
    fn locked(&self) -> bool {
        self.connected.get() && self.locked.get()
    }
}

/// What the wallpaper tells the shell.
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    /// Deskloop's message for the desktop (loading, errors), or none.
    Banner(Option<String>),
}

enum Kind {
    Color(u32),
    Image(PathBuf, Fill),
    Deskloop(Option<PathBuf>, Fill),
}

impl Kind {
    fn from(w: &Wallpaper) -> Kind {
        let xrgb = |c: caelum_config::Color| {
            0xff00_0000 | u32::from(c.r) << 16 | u32::from(c.g) << 8 | u32::from(c.b)
        };
        match w {
            Wallpaper::Color { color } => Kind::Color(xrgb(*color)),
            Wallpaper::Image { path, fill } => {
                Kind::Image(caelum_config::paths::expand_tilde(path), *fill)
            }
            Wallpaper::Deskloop { fallback, fill } => Kind::Deskloop(
                fallback.as_deref().map(caelum_config::paths::expand_tilde),
                *fill,
            ),
            // The engine (`engine.rs`) draws above; this is its fallback.
            Wallpaper::Shader {
                fallback: Some(path),
                fill,
                ..
            } => Kind::Image(caelum_config::paths::expand_tilde(path), *fill),
            Wallpaper::Shader { color, .. } => Kind::Color(xrgb(*color)),
        }
    }
}

/// One renderer's frames: its mailbox, how many planes hold each slot, and
/// its frame socket when it has one.
struct Feed {
    id: u32,
    path: PathBuf,
    pid: Option<i32>,
    mailbox: Mailbox,
    holders: [u8; 3],
    socket: Option<FeedSocket>,
    /// The renderer's slots as dmabufs, when this compositor can import them.
    slots: Option<Slots>,
    /// The renderer was told to put its frames in the dmabufs.
    gpu: bool,
    /// The newest frame the socket announced: slot, number, in a dmabuf.
    newest: Option<(usize, u64, bool)>,
    /// Hidden, as last told to the renderer.
    told_hidden: Option<bool>,
}

impl Feed {
    /// Holds slot `i` for one more plane; the frame it holds.
    fn hold(&mut self, i: usize) -> Option<u64> {
        if self.holders[i] == 0 {
            self.mailbox.hold(i)?;
        }
        self.holders[i] += 1;
        Some(self.mailbox.frame_hint(i))
    }

    fn unhold(&mut self, i: usize) {
        self.holders[i] = self.holders[i].saturating_sub(1);
        if self.holders[i] == 0 {
            self.mailbox.release(i);
        }
    }

    /// Sends a command to a renderer that has said hello.
    fn tell(&self, command: u8) {
        if let Some(s) = self.socket.as_ref().filter(|s| s.greeted()) {
            s.send(command);
        }
    }
}

/// One plane's view of a feed: a buffer per slot over the mailbox file
/// and, once the compositor has imported them, one per slot's dmabuf.
struct Binding {
    feed: u32,
    pool: WlShmPool,
    shm: Vec<WlBuffer>,
    gpu: [Option<WlBuffer>; 3],
    /// Attached and not yet released by the compositor: the slot is held.
    pending: [bool; 3],
    /// The frame attached last (0: none yet).
    frame: u64,
    size: (u32, u32),
    schedule: Schedule,
    next_look: Instant,
}

impl Binding {
    fn destroy(self, feeds: &mut [Feed]) {
        if let Some(f) = feeds.iter_mut().find(|f| f.id == self.feed) {
            for (i, p) in self.pending.iter().enumerate() {
                if *p {
                    f.unhold(i);
                }
            }
        }
        for b in self.shm.into_iter().chain(self.gpu.into_iter().flatten()) {
            b.destroy();
        }
        self.pool.destroy();
    }
}

/// Buffer transform, buffer scale and viewport destination.
type Geometry = (Transform, i32, Option<(u32, u32)>);

/// A subsurface for frames, above the still.
struct Plane {
    surface: WlSurface,
    sub: WlSubsurface,
    viewport: Option<WpViewport>,
    alpha: Option<WpAlphaModifierSurfaceV1>,
    geometry: Option<Geometry>,
    /// Transform and size of the attached frame, while one is.
    shown: Option<(Transform, (u32, u32))>,
    feed: Option<Binding>,
    /// A frame callback is outstanding: the compositor has not shown the
    /// last commit yet (or the plane is covered, and it never will).
    callback: bool,
}

/// A crossfade in progress.
#[derive(Clone, Copy, Debug)]
struct Fade {
    /// The plane whose opacity moves: up from 0, or down to 0.
    plane: usize,
    rising: bool,
    start: Instant,
    /// Emptied when the fade ends.
    clear: Option<usize>,
}

impl Fade {
    /// The opacity now, and whether the fade is over.
    fn at(&self, now: Instant) -> (f64, bool) {
        let t =
            (now.saturating_duration_since(self.start).as_secs_f64() / FADE.as_secs_f64()).min(1.0);
        let eased = t * t * (3.0 - 2.0 * t);
        (if self.rising { eased } else { 1.0 - eased }, t >= 1.0)
    }
}

struct Surf {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    /// Logical size from the last configure.
    size: (u32, u32),
    configured: bool,
    /// The still buffer and the buffer size it was made for.
    still: Option<(WlBuffer, (u32, u32))>,
    /// Transform, scale and viewport as last set, to send them only on change.
    geometry: Option<Geometry>,
    /// Two planes for frames, the second above the first; made with the
    /// first feed.
    planes: Vec<Plane>,
    /// The plane whose feed is the wallpaper.
    current: Option<usize>,
    /// The plane whose new feed has not shown a frame yet.
    incoming: Option<usize>,
    fade: Option<Fade>,
}

struct Out {
    global: u32,
    output: WlOutput,
    name: Option<String>,
    scale: i32,
    surf: Option<Surf>,
}

struct State {
    qh: QueueHandle<State>,
    compositor: Option<WlCompositor>,
    compositor_version: u32,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    subcompositor: Option<WlSubcompositor>,
    alpha_modifier: Option<WpAlphaModifierV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    feedback: Feedback,
    outputs: Vec<Out>,
    kind: Kind,
    /// The decoded still, kept only while surfaces still need it.
    decoded: Option<Option<Pixels>>,
    dir: PathBuf,
    status: Option<Status>,
    /// Renderers seen dead, and when.
    dead: Vec<(i32, Instant)>,
    /// When a dead renderer's grace runs out.
    grace: Vec<Instant>,
    feeds: Vec<Feed>,
    next_feed: u32,
    /// Bindings taken off a plane, kept until the compositor has released
    /// their slots: output, plane, binding.
    retired: Vec<(u32, usize, Binding)>,
    hold: bool,
    locked: bool,
    /// Outputs whose wallpaper is covered.
    hidden: Vec<String>,
    banner: Option<String>,
    notes: Vec<Note>,
}

/// Tag on every buffer: which output, and which plane, feed and slot
/// (`None` for still buffers, which are never released early).
#[derive(Clone, Copy, Debug)]
struct BufTag {
    global: u32,
    slot: Option<(usize, u32, usize)>,
}

/// A dmabuf buffer's tag, set when the compositor has made it.
type GpuTag = OnceLock<BufTag>;

/// What a polled descriptor is.
#[derive(Clone, Copy)]
enum Polled {
    Wayland,
    Watch,
    Feed(u32),
}

/// The wallpaper. Add it with [`wisp::ext::add_loop_source`].
pub struct Source {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    control: Rc<Control>,
    guard: Option<ReadEventsGuard>,
    watch: Option<Watch>,
    controller: Controller,
    /// `(on_screen, locked)` as last told to Deskloop, and when.
    sent: Option<((bool, bool), Instant)>,
    last_pointer: Option<Instant>,
    want_write: bool,
    polled: Vec<Polled>,
    sink: Box<dyn FnMut(Note)>,
    dead: bool,
}

impl Source {
    /// Connects to the compositor in `WAYLAND_DISPLAY` and puts a wallpaper
    /// on every output.
    pub fn connect(
        config: &Wallpaper,
        control: Rc<Control>,
        sink: impl FnMut(Note) + 'static,
    ) -> io::Result<Source> {
        let conn = Connection::connect_to_env().map_err(io::Error::other)?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State {
            qh,
            compositor: None,
            compositor_version: 0,
            shm: None,
            layer_shell: None,
            viewporter: None,
            subcompositor: None,
            alpha_modifier: None,
            dmabuf: None,
            feedback: Feedback::default(),
            outputs: Vec::new(),
            kind: Kind::from(config),
            decoded: None,
            dir: deskloop::dir(),
            status: None,
            dead: Vec::new(),
            grace: Vec::new(),
            feeds: Vec::new(),
            next_feed: 1,
            retired: Vec::new(),
            hold: false,
            locked: false,
            hidden: Vec::new(),
            banner: None,
            notes: Vec::new(),
        };
        // Globals, then the outputs' names and scales and the dmabuf
        // feedback.
        queue.roundtrip(&mut state).map_err(io::Error::other)?;
        if state.compositor.is_none() || state.shm.is_none() || state.layer_shell.is_none() {
            return Err(io::Error::other(
                "the compositor lacks wl_compositor, wl_shm or zwlr_layer_shell_v1",
            ));
        }
        queue.roundtrip(&mut state).map_err(io::Error::other)?;
        let mut source = Source {
            conn,
            queue,
            state,
            control,
            guard: None,
            watch: Watch::new().ok(),
            controller: Controller::default(),
            sent: None,
            last_pointer: None,
            want_write: false,
            polled: Vec::new(),
            sink: Box::new(sink),
            dead: false,
        };
        source.state.hold = source.control.hold();
        source.state.locked = source.control.locked();
        source.state.hidden = source.control.hidden.borrow().clone();
        source.unheld();
        Ok(source)
    }

    /// Applies what the shell changed since the last sleep.
    fn sync(&mut self) {
        let config = self.control.config.borrow_mut().take();
        if let Some(config) = config {
            self.state.set_kind(Kind::from(&config));
            self.unheld();
        }
        let hold = self.control.hold();
        let locked = self.control.locked();
        let hidden = self.control.hidden.borrow();
        if hold != self.state.hold || locked != self.state.locked || *hidden != self.state.hidden {
            let shown: Vec<usize> = (0..self.state.outputs.len())
                .filter(|&i| {
                    self.state.covered(i) && !covered(&self.state.outputs[i], hold, locked, &hidden)
                })
                .collect();
            let was_held = self.state.hold;
            self.state.hold = hold;
            self.state.locked = locked;
            self.state.hidden.clone_from(&hidden);
            drop(hidden);
            for i in 0..self.state.outputs.len() {
                if self.state.covered(i) {
                    // Nobody sees it: no fade to wait for.
                    self.state.finish_fade(i);
                }
            }
            if was_held && !hold {
                self.unheld();
            }
            // Outputs shown again look right away (their renderers resume).
            let now = Instant::now();
            for i in shown {
                for b in self.state.bindings_mut(i) {
                    b.next_look = now;
                }
            }
            self.state.tell_visibility();
        } else {
            drop(hidden);
        }
        self.tell_deskloop(false);
        let pointer = self.control.pointer.borrow_mut().take();
        if let Some((screen, x, y, click)) = pointer {
            self.pointer(&screen, x, y, click);
        }
    }

    /// The wallpaper plays again (or the kind changed): read the status
    /// once and look for a frame now. The status stays watched while held
    /// too, so that a wallpaper chosen meanwhile is noticed.
    fn unheld(&mut self) {
        if !matches!(self.state.kind, Kind::Deskloop(..)) {
            if let Some(w) = &mut self.watch {
                w.disarm();
            }
            return;
        }
        if let Some(w) = &mut self.watch {
            w.arm(&self.state.dir);
        }
        self.state.read_status();
        let now = Instant::now();
        for i in 0..self.state.outputs.len() {
            for b in self.state.bindings_mut(i) {
                b.schedule.reset();
                b.next_look = now;
            }
        }
        self.tell_deskloop(true);
    }

    /// `DesktopFocused` and `ScreenLocked`, when they changed, or when
    /// Deskloop's `auto_paused` disagrees (it restarted) and a second has
    /// passed since the last call.
    fn tell_deskloop(&mut self, check_status: bool) {
        if !matches!(self.state.kind, Kind::Deskloop(..))
            || !self.control.connected.get()
            || self.state.status.is_none()
        {
            return;
        }
        let want = (self.control.on_screen.get(), self.control.locked.get());
        let disagree = check_status
            && self
                .state
                .status
                .as_ref()
                .is_some_and(|s| s.auto_paused != (want.1 || !want.0))
            && self
                .sent
                .is_none_or(|(_, at)| at.elapsed() >= Duration::from_secs(1));
        let changed = self.sent.is_none_or(|(sent, _)| sent != want);
        if changed || disagree {
            let previous = self.sent.map(|(s, _)| s);
            if disagree || previous.is_none_or(|p| p.0 != want.0) {
                self.controller.desktop_focused(want.0);
            }
            if disagree || previous.is_none_or(|p| p.1 != want.1) {
                self.controller.screen_locked(want.1);
            }
            self.sent = Some((want, Instant::now()));
        }
    }

    /// Forwards the pointer as the Plasma plugin does: clicks always,
    /// moves at most once per renderer period, only while playing.
    fn pointer(&mut self, screen: &str, x: f64, y: f64, click: bool) {
        let Some(status) = &self.state.status else {
            return;
        };
        if self.state.hold
            || !matches!(self.state.kind, Kind::Deskloop(..))
            || status.phase != "playing"
        {
            return;
        }
        let period = Duration::from_millis(u64::from(Schedule::period_for_fps(status.fps)));
        if !click && self.last_pointer.is_some_and(|t| t.elapsed() < period) {
            return;
        }
        self.last_pointer = Some(Instant::now());
        self.controller.pointer(screen, x, y, click);
    }

    fn flush_notes(&mut self) {
        for n in std::mem::take(&mut self.state.notes) {
            (self.sink)(n);
        }
    }

    fn shut_down(&mut self, why: &str) {
        eprintln!("caelum-shell: wallpaper stopped: {why}");
        self.dead = true;
        self.guard = None;
        for out in std::mem::take(&mut self.state.outputs) {
            if let Some(s) = out.surf {
                self.state.drop_surf(s);
            }
        }
    }
}

/// Whether `out`'s wallpaper rests: nobody sees it, or it is held.
fn covered(out: &Out, hold: bool, locked: bool, hidden: &[String]) -> bool {
    let unseen = locked || out.name.as_ref().is_some_and(|n| hidden.contains(n));
    let arriving = out
        .surf
        .as_ref()
        .is_some_and(|s| s.incoming.is_some() || s.fade.is_some());
    rests(unseen, hold, arriving)
}

/// A held wallpaper that is on screen rests, but a new one first shows its
/// first frame and finishes its crossfade.
fn rests(unseen: bool, hold: bool, arriving: bool) -> bool {
    unseen || (hold && !arriving)
}

impl LoopSource for Source {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        self.polled.clear();
        if self.dead {
            return None;
        }
        self.sync();
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            self.shut_down(&e.to_string());
            return None;
        }
        self.state.service_all();
        self.flush_notes();
        self.want_write = match self.conn.flush() {
            Ok(()) => false,
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == io::ErrorKind::WouldBlock =>
            {
                true
            }
            Err(e) => {
                self.shut_down(&e.to_string());
                return None;
            }
        };
        let Some(guard) = self.queue.prepare_read() else {
            return Some(Duration::ZERO);
        };
        let write = if self.want_write { libc::POLLOUT } else { 0 };
        fds.push(PollFd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN | write,
            revents: 0,
        });
        self.polled.push(Polled::Wayland);
        self.guard = Some(guard);
        if let Some(w) = self.watch.as_ref().filter(|w| w.armed()) {
            fds.push(PollFd {
                fd: w.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            self.polled.push(Polled::Watch);
        }
        for f in &self.state.feeds {
            if let Some(s) = &f.socket {
                fds.push(PollFd {
                    fd: s.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                self.polled.push(Polled::Feed(f.id));
            }
        }
        self.state
            .next_deadline()
            .map(|t| t.saturating_duration_since(Instant::now()))
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        if self.dead {
            return;
        }
        let polled = std::mem::take(&mut self.polled);
        let ready = |what: &dyn Fn(Polled) -> bool| {
            polled.iter().zip(fds).any(|(p, f)| {
                what(*p) && f.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            })
        };
        let wayland = ready(&|p| matches!(p, Polled::Wayland));
        if let Some(guard) = self.guard.take()
            && wayland
            && let Err(e) = guard.read()
            && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == io::ErrorKind::WouldBlock)
        {
            self.shut_down(&e.to_string());
            return;
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            self.shut_down(&e.to_string());
            return;
        }
        for (p, f) in polled.iter().zip(fds) {
            if let Polled::Feed(id) = p
                && f.revents != 0
            {
                self.state.feed_readable(*id);
            }
        }
        if self.watch.as_ref().is_some_and(|w| w.armed())
            && ready(&|p| matches!(p, Polled::Watch))
            && self
                .watch
                .as_mut()
                .is_some_and(|w| w.drain(&self.state.dir))
        {
            self.state.read_status();
            self.tell_deskloop(true);
        }
        self.state.service_all();
        self.flush_notes();
        let _ = self.conn.flush();
    }
}

impl State {
    fn set_kind(&mut self, kind: Kind) {
        let deskloop = matches!(kind, Kind::Deskloop(..));
        self.kind = kind;
        self.decoded = None;
        self.status = None;
        for i in 0..self.outputs.len() {
            let Some(s) = self.outputs[i].surf.as_mut() else {
                continue;
            };
            if let Some((b, _)) = s.still.take() {
                b.destroy();
            }
            self.show_still(i);
            if !deskloop {
                // The frames fade away over the new still.
                self.stop_feed(i);
            }
        }
        self.gc_feeds();
    }

    /// Whether output `i`'s wallpaper rests (see [`rests`]).
    fn covered(&self, i: usize) -> bool {
        covered(&self.outputs[i], self.hold, self.locked, &self.hidden)
    }

    /// The bindings on output `i`'s planes.
    fn bindings_mut(&mut self, i: usize) -> impl Iterator<Item = &mut Binding> {
        self.outputs[i]
            .surf
            .iter_mut()
            .flat_map(|s| s.planes.iter_mut())
            .filter_map(|p| p.feed.as_mut())
    }

    /// Re-reads `status.json` and rebinds surfaces whose renderer changed.
    fn read_status(&mut self) {
        let status = deskloop::read_status(&self.dir);
        let banner = status.as_ref().and_then(|s| s.banner()).map(str::to_owned);
        if banner != self.banner {
            self.banner.clone_from(&banner);
            self.notes.push(Note::Banner(banner));
        }
        self.status = status;
        self.rebind_all();
    }

    fn rebind_all(&mut self) {
        for i in 0..self.outputs.len() {
            self.rebind(i);
        }
        self.gc_feeds();
        self.tell_visibility();
    }

    /// The renderer output `i` should show, if any: mailbox, process,
    /// socket and frame period. A renderer that died stays for `GRACE`.
    fn wanted(&self, i: usize) -> Option<(PathBuf, Option<i32>, Option<PathBuf>, u32)> {
        let status = self.status.as_ref()?;
        let out = status.frame_for(self.outputs[i].name.as_deref())?;
        if let Some(pid) = out.pid
            && self
                .dead
                .iter()
                .any(|&(p, at)| p == pid && at.elapsed() >= GRACE)
        {
            return None;
        }
        Some((
            out.frame.clone(),
            out.pid,
            out.socket.clone(),
            Schedule::period_for_fps(status.fps),
        ))
    }

    fn feed_path(&self, b: &Binding) -> Option<&Path> {
        self.feeds
            .iter()
            .find(|f| f.id == b.feed)
            .map(|f| f.path.as_path())
    }

    fn rebind(&mut self, i: usize) {
        if !matches!(self.kind, Kind::Deskloop(..))
            || self.outputs[i].surf.as_ref().is_none_or(|s| !s.configured)
        {
            return;
        }
        let want = self.wanted(i);
        let s = self.outputs[i].surf.as_ref().expect("configured");
        let latest = s
            .incoming
            .or(s.current)
            .and_then(|p| s.planes[p].feed.as_ref());
        let latest_path = latest.and_then(|b| self.feed_path(b)).map(Path::to_owned);
        match (want, latest_path) {
            (Some((path, _, _, period)), Some(cur)) if path == cur => {
                let s = self.outputs[i].surf.as_mut().expect("configured");
                let p = s.incoming.or(s.current).expect("bound");
                if let Some(b) = s.planes[p].feed.as_mut() {
                    b.schedule.set_period(period);
                }
            }
            (None, None) => {}
            (None, Some(_)) => self.stop_feed(i),
            (Some((path, pid, socket, period)), _) => {
                if !self.make_planes(i) {
                    return;
                }
                let s = self.outputs[i].surf.as_mut().expect("configured");
                if let Some(p) = s.incoming.take() {
                    self.retire(i, p);
                }
                self.finish_fade(i);
                let s = self.outputs[i].surf.as_mut().expect("configured");
                let p = s.current.map_or(1, |c| 1 - c);
                if s.planes[p].shown.is_some() || s.planes[p].feed.is_some() {
                    self.clear(i, p);
                }
                if let Some(b) = self.bind(i, p, &path, pid, socket.as_deref(), period) {
                    let s = self.outputs[i].surf.as_mut().expect("configured");
                    s.planes[p].feed = Some(b);
                    // It goes on screen, fading in, with its first frame.
                    s.incoming = Some(p);
                }
            }
        }
    }

    /// Output `i` shows no feed any more: the current one fades away over
    /// the still.
    fn stop_feed(&mut self, i: usize) {
        let Some(s) = self.outputs[i].surf.as_mut() else {
            return;
        };
        if let Some(p) = s.incoming.take() {
            self.retire(i, p);
        }
        self.finish_fade(i);
        let Some(s) = self.outputs[i].surf.as_mut() else {
            return;
        };
        if let Some(c) = s.current.take() {
            if self.alpha_modifier.is_some() && !self.covered(i) {
                let s = self.outputs[i].surf.as_mut().expect("checked");
                s.fade = Some(Fade {
                    plane: c,
                    rising: false,
                    start: Instant::now(),
                    clear: Some(c),
                });
            } else {
                self.clear(i, c);
            }
        }
    }

    /// Ends output `i`'s fade at once.
    fn finish_fade(&mut self, i: usize) {
        let Some(s) = self.outputs[i].surf.as_mut() else {
            return;
        };
        let Some(fade) = s.fade.take() else {
            return;
        };
        let plane = &mut s.planes[fade.plane];
        set_opacity(plane, if fade.rising { 1.0 } else { 0.0 });
        plane.surface.commit();
        if let Some(c) = fade.clear {
            self.clear(i, c);
        }
    }

    /// Takes plane `p` of output `i` off screen and retires its feed.
    fn clear(&mut self, i: usize, p: usize) {
        let s = self.outputs[i].surf.as_mut().expect("surface");
        let plane = &mut s.planes[p];
        if plane.shown.take().is_some() {
            plane.surface.attach(None, 0, 0);
            plane.surface.commit();
        }
        // An unmapped plane's callback may never come.
        plane.callback = false;
        if s.current == Some(p) {
            s.current = None;
        }
        self.retire(i, p);
    }

    /// Keeps plane `p`'s binding until the compositor has released its
    /// slots.
    fn retire(&mut self, i: usize, p: usize) {
        let global = self.outputs[i].global;
        let s = self.outputs[i].surf.as_mut().expect("surface");
        if let Some(b) = s.planes[p].feed.take() {
            self.retired.push((global, p, b));
        }
        self.reap_retired();
    }

    fn reap_retired(&mut self) {
        let mut k = 0;
        while k < self.retired.len() {
            if self.retired[k].2.pending.iter().any(|p| *p) {
                k += 1;
            } else {
                let (_, _, b) = self.retired.swap_remove(k);
                b.destroy(&mut self.feeds);
            }
        }
    }

    /// Makes output `i`'s two planes, if it has none yet.
    fn make_planes(&mut self, i: usize) -> bool {
        let (Some(compositor), Some(subcompositor)) = (&self.compositor, &self.subcompositor)
        else {
            return false;
        };
        let s = self.outputs[i].surf.as_mut().expect("surface");
        if !s.planes.is_empty() {
            return true;
        }
        for _ in 0..2 {
            let surface = compositor.create_surface(&self.qh, ());
            let region = compositor.create_region(&self.qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            // Each is placed above everything made before it.
            let sub = subcompositor.get_subsurface(&surface, &s.surface, &self.qh, ());
            sub.set_desync();
            let viewport = self
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&surface, &self.qh, ()));
            let alpha = self
                .alpha_modifier
                .as_ref()
                .map(|a| a.get_surface(&surface, &self.qh, ()));
            s.planes.push(Plane {
                surface,
                sub,
                viewport,
                alpha,
                geometry: None,
                shown: None,
                feed: None,
                callback: false,
            });
        }
        // Their place in the stack is the parent's state.
        s.surface.commit();
        true
    }

    fn bind(
        &mut self,
        i: usize,
        plane: usize,
        path: &Path,
        pid: Option<i32>,
        socket: Option<&Path>,
        period: u32,
    ) -> Option<Binding> {
        let feed = match self.feeds.iter().position(|f| f.path == path) {
            Some(f) => f,
            None => {
                let mailbox = match Mailbox::open(path) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("caelum-shell: wallpaper: {e}");
                        return None;
                    }
                };
                let socket = socket.and_then(|p| {
                    FeedSocket::connect(p)
                        .map_err(|e| {
                            eprintln!("caelum-shell: wallpaper: frame socket {}: {e}", p.display())
                        })
                        .ok()
                });
                self.feeds.push(Feed {
                    id: self.next_feed,
                    path: path.to_owned(),
                    pid,
                    mailbox,
                    holders: [0; 3],
                    socket,
                    slots: None,
                    gpu: false,
                    newest: None,
                    told_hidden: None,
                });
                self.next_feed += 1;
                self.feeds.len() - 1
            }
        };
        let f = &self.feeds[feed];
        let m = &f.mailbox;
        let len = i32::try_from(m.len).ok()?;
        let (w, h) = (m.width as i32, m.height as i32);
        let pool = self.shm.as_ref()?.create_pool(m.fd(), len, &self.qh, ());
        let global = self.outputs[i].global;
        let shm = (0..3)
            .map(|slot| {
                let tag = BufTag {
                    global,
                    slot: Some((plane, f.id, slot)),
                };
                pool.create_buffer(
                    m.offset(slot) as i32,
                    w,
                    h,
                    w * 4,
                    Format::Xrgb8888,
                    &self.qh,
                    tag,
                )
            })
            .collect();
        let id = f.id;
        let size = (m.width, m.height);
        let b = Binding {
            feed: id,
            pool,
            shm,
            gpu: [None, None, None],
            pending: [false; 3],
            frame: 0,
            size,
            schedule: Schedule::new(period),
            next_look: Instant::now(),
        };
        self.import(feed, global, plane);
        Some(b)
    }

    /// Asks the compositor for buffers over feed `feed`'s dmabufs, for the
    /// binding on output `global`'s plane `plane`.
    fn import(&self, feed: usize, global: u32, plane: usize) {
        let f = &self.feeds[feed];
        let (Some(slots), Some(dmabuf)) = (&f.slots, &self.dmabuf) else {
            return;
        };
        let n = slots.planes[0].len();
        let (w, h) = (f.mailbox.width as i32, f.mailbox.height as i32);
        for slot in 0..3 {
            let tag = BufTag {
                global,
                slot: Some((plane, f.id, slot)),
            };
            let params = dmabuf.create_params(&self.qh, tag);
            for (k, &(offset, stride)) in slots.planes[slot].iter().enumerate() {
                params.add(
                    slots.fds[slot * n + k].as_fd(),
                    k as u32,
                    offset,
                    stride,
                    (slots.modifier >> 32) as u32,
                    slots.modifier as u32,
                );
            }
            params.create(
                w,
                h,
                dmabuf::opaque(slots.fourcc),
                zwp_linux_buffer_params_v1::Flags::empty(),
            );
        }
    }

    /// The renderer's hello: frame size and, maybe, its slots as dmabufs.
    fn hello(&mut self, feed: usize, hello: Hello) {
        let f = &mut self.feeds[feed];
        let same_size = hello.width == f.mailbox.width && hello.height == f.mailbox.height;
        if let Some(slots) = hello.dmabuf.filter(|s| {
            same_size
                && self.dmabuf.is_some()
                && dmabuf::same_gpu(s.device, self.feedback.device)
                && self
                    .feedback
                    .accepts_format(dmabuf::opaque(s.fourcc), s.modifier)
        }) {
            f.slots = Some(slots);
            let id = f.id;
            for out in &self.outputs {
                let Some(s) = &out.surf else { continue };
                for (p, plane) in s.planes.iter().enumerate() {
                    if plane.feed.as_ref().is_some_and(|b| b.feed == id) {
                        self.import(feed, out.global, p);
                    }
                }
            }
        }
        self.feeds[feed].told_hidden = None;
        self.tell_visibility();
    }

    /// Reads feed `id`'s socket: its hello, frame notices, or its end.
    fn feed_readable(&mut self, id: u32) {
        let Some(k) = self.feeds.iter().position(|f| f.id == id) else {
            return;
        };
        let Some(socket) = self.feeds[k].socket.as_mut() else {
            return;
        };
        let read = socket.read();
        if let Some(hello) = read.hello {
            self.hello(k, hello);
        }
        if let Some(n) = read.newest {
            self.feeds[k].newest = Some(n);
            self.due(id);
        }
        if read.closed {
            // Back to polling the mailbox; a renderer that died stays on
            // screen, frozen, until its replacement or for `GRACE`.
            let f = &mut self.feeds[k];
            f.socket = None;
            f.gpu = false;
            f.newest = None;
            f.told_hidden = None;
            let dead = f.pid.filter(|&p| !deskloop::alive(p));
            if let Some(pid) = dead {
                self.died(pid);
            }
            let now = Instant::now();
            for i in 0..self.outputs.len() {
                for b in self.bindings_mut(i).filter(|b| b.feed == id) {
                    b.schedule.reset();
                    b.next_look = now;
                }
            }
        }
    }

    /// Feed `id` has a new frame: every plane showing it looks now.
    fn due(&mut self, id: u32) {
        let now = Instant::now();
        for i in 0..self.outputs.len() {
            for b in self.bindings_mut(i).filter(|b| b.feed == id) {
                b.next_look = now;
            }
        }
    }

    /// Tells each renderer with a socket whether any of its outputs shows
    /// its wallpaper.
    fn tell_visibility(&mut self) {
        for k in 0..self.feeds.len() {
            let id = self.feeds[k].id;
            let mut bound = false;
            let mut seen = false;
            for i in 0..self.outputs.len() {
                let on = self.outputs[i].surf.as_ref().is_some_and(|s| {
                    s.planes
                        .iter()
                        .any(|p| p.feed.as_ref().is_some_and(|b| b.feed == id))
                });
                if on {
                    bound = true;
                    seen |= !self.covered(i);
                }
            }
            let f = &mut self.feeds[k];
            if bound
                && f.socket.as_ref().is_some_and(|s| s.greeted())
                && f.told_hidden != Some(!seen)
            {
                f.tell(if seen { b'S' } else { b'H' });
                f.told_hidden = Some(!seen);
            }
        }
    }

    fn gc_feeds(&mut self) {
        let used: Vec<u32> = self
            .outputs
            .iter()
            .filter_map(|o| o.surf.as_ref())
            .flat_map(|s| s.planes.iter())
            .filter_map(|p| p.feed.as_ref())
            .chain(self.retired.iter().map(|(_, _, b)| b))
            .map(|b| b.feed)
            .collect();
        self.feeds.retain(|f| used.contains(&f.id));
    }

    /// When the next look or renderer check is due.
    fn next_deadline(&self) -> Option<Instant> {
        let looks = self
            .outputs
            .iter()
            .enumerate()
            .filter(|&(i, _)| !self.covered(i))
            .filter_map(|(_, o)| o.surf.as_ref())
            .filter(|s| s.configured)
            .flat_map(|s| s.planes.iter())
            .filter(|p| !p.callback)
            .filter_map(|p| p.feed.as_ref().map(|b| b.next_look));
        looks.chain(self.grace.iter().copied()).min()
    }

    /// Looks for new frames, steps fades, and lets go of renderers whose
    /// grace ran out.
    fn service_all(&mut self) {
        let now = Instant::now();
        if self.grace.iter().any(|&t| t <= now) {
            self.grace.retain(|&t| t > now);
            self.rebind_all();
        }
        for i in 0..self.outputs.len() {
            if self.outputs[i].surf.as_ref().is_some_and(|s| s.configured) {
                self.service(i, now);
            }
        }
        if self.hold {
            // A new wallpaper that has faded in rests from now on.
            self.tell_visibility();
        }
    }

    fn service(&mut self, i: usize, now: Instant) {
        let covered = self.covered(i);
        let planes = self.outputs[i].surf.as_ref().map_or(0, |s| s.planes.len());
        for p in 0..planes {
            let s = self.outputs[i].surf.as_ref().expect("configured");
            let plane = &s.planes[p];
            if plane.callback {
                continue;
            }
            let due = !covered && plane.feed.as_ref().is_some_and(|b| b.next_look <= now);
            let mut commit = false;
            if due {
                let look = self.look(i, p);
                commit = look == Look::Hit;
                self.after_look(i, p, look, now);
            }
            let s = self.outputs[i].surf.as_mut().expect("configured");
            let fade = s.fade.filter(|f| f.plane == p);
            if let Some(fade) = fade {
                let (opacity, over) = fade.at(now);
                set_opacity(&mut s.planes[p], opacity);
                commit = true;
                if over {
                    s.fade = None;
                }
            }
            if commit {
                self.commit_plane(i, p);
            }
            if let Some(Fade { clear: Some(c), .. }) = fade.filter(|f| f.at(now).1) {
                self.clear(i, c);
            }
        }
    }

    /// Renderer `pid` died: its last frame stays up for `GRACE`.
    fn died(&mut self, pid: i32) {
        if self.dead.iter().any(|&(d, _)| d == pid) {
            return;
        }
        let now = Instant::now();
        self.dead.push((pid, now));
        // A handful is plenty: they only filter the current status.
        if self.dead.len() > 16 {
            self.dead.remove(0);
        }
        self.grace.push(now + GRACE);
    }

    /// Commits plane `p` with a frame callback (shown planes only).
    fn commit_plane(&mut self, i: usize, p: usize) {
        let global = self.outputs[i].global;
        let s = self.outputs[i].surf.as_mut().expect("configured");
        let plane = &mut s.planes[p];
        if plane.shown.is_some() {
            plane.surface.frame(&self.qh, (global, p));
            plane.callback = true;
        }
        plane.surface.commit();
    }

    /// When plane `p` looks next, and whether its renderer died unseen.
    fn after_look(&mut self, i: usize, p: usize, look: Look, now: Instant) {
        let s = self.outputs[i].surf.as_mut().expect("configured");
        let Some(b) = s.planes[p].feed.as_mut() else {
            return;
        };
        let Some(f) = self.feeds.iter().find(|f| f.id == b.feed) else {
            return;
        };
        if f.socket.is_some() {
            b.next_look = now + NEVER;
            return;
        }
        b.next_look = now + b.schedule.after(look);
        if look == Look::Miss
            && b.schedule.slow()
            && let Some(pid) = f.pid.filter(|&p| !deskloop::alive(p))
        {
            // The renderer died and no new status came.
            self.died(pid);
        }
    }

    /// The slot protocol (D1): a new published frame is held, attached and
    /// damaged on plane `p`; the slot stays held until release. The first
    /// frame of an incoming feed starts its crossfade.
    fn look(&mut self, i: usize, p: usize) -> Look {
        let scale = self.outputs[i].scale;
        let viewporter = self.viewporter.is_some();
        let version = self.compositor_version;
        let s = self.outputs[i].surf.as_mut().expect("due");
        let size = s.size;
        let plane = &mut s.planes[p];
        let b = plane.feed.as_mut().expect("due");
        let Some(feed) = self.feeds.iter_mut().find(|f| f.id == b.feed) else {
            return Look::Miss;
        };
        // With a socket the renderer names the frame; without, the mailbox.
        let (slot, expect, gpu) = if feed.socket.as_ref().is_some_and(|s| s.greeted()) {
            let Some((slot, frame, gpu)) = feed.newest else {
                return Look::Miss;
            };
            (slot, Some(frame), gpu)
        } else {
            let Some(slot) = feed.mailbox.published() else {
                return Look::Miss;
            };
            (slot, None, false)
        };
        if expect.is_some_and(|e| e == b.frame)
            || feed.mailbox.frame_hint(slot) == b.frame
            || b.pending[slot]
        {
            return Look::Miss;
        }
        let buffer = if gpu {
            match &b.gpu[slot] {
                Some(buf) => buf.clone(),
                None => return Look::Miss,
            }
        } else {
            b.shm[slot].clone()
        };
        let Some(frame) = feed.hold(slot) else {
            return Look::Miss;
        };
        if frame == b.frame || frame == 0 || expect.is_some_and(|e| e != frame) {
            // A newer frame is being written there; its notice will come.
            feed.unhold(slot);
            return Look::Miss;
        }
        b.pending[slot] = true;
        b.frame = frame;
        let buf_size = b.size;
        // Dmabuf frames are top-down; the mailbox's rows are bottom-up.
        let transform = if gpu {
            Transform::Normal
        } else {
            Transform::Flipped180
        };
        plane.shown = Some((transform, buf_size));
        set_geometry(
            &plane.surface,
            plane.viewport.as_ref(),
            &mut plane.geometry,
            size,
            transform,
            buf_size,
            scale,
            viewporter,
        );
        plane.surface.attach(Some(&buffer), 0, 0);
        damage_all(&plane.surface, buf_size, version);
        if s.incoming == Some(p) {
            self.arrive(i, p);
        }
        Look::Hit
    }

    /// Plane `p`'s feed has its first frame attached: it becomes the
    /// wallpaper, crossfading with what was there.
    fn arrive(&mut self, i: usize, p: usize) {
        let fades = self.alpha_modifier.is_some() && !self.covered(i);
        let s = self.outputs[i].surf.as_mut().expect("surface");
        s.incoming = None;
        let other = 1 - p;
        let old = s.planes[other].shown.is_some();
        s.current = Some(p);
        if !fades {
            set_opacity(&mut s.planes[p], 1.0);
            if old {
                self.clear(i, other);
            }
            return;
        }
        let start = Instant::now();
        s.fade = Some(if old && p == 0 {
            // The old frames are above: they fade out over the new.
            set_opacity(&mut s.planes[p], 1.0);
            Fade {
                plane: other,
                rising: false,
                start,
                clear: Some(other),
            }
        } else {
            set_opacity(&mut s.planes[p], 0.0);
            Fade {
                plane: p,
                rising: true,
                start,
                clear: old.then_some(other),
            }
        });
    }

    /// Attaches the output's still (building it first if needed) to the
    /// layer surface, under the planes.
    fn show_still(&mut self, i: usize) {
        let scale = self.outputs[i].scale;
        let Some(s) = self.outputs[i].surf.as_ref().filter(|s| s.configured) else {
            return;
        };
        let want = (s.size.0 * scale as u32, s.size.1 * scale as u32);
        let color = match self.kind {
            Kind::Color(c) => Some(c),
            Kind::Deskloop(None, _) => Some(DESKLOOP_BACKGROUND),
            _ => None,
        };
        let one = color.is_some() && self.viewporter.is_some();
        let buf_size = if one { (1, 1) } else { want };
        if s.still.as_ref().is_none_or(|(_, sz)| *sz != buf_size) {
            let pixels = match color {
                Some(c) => Some(vec![c; (buf_size.0 * buf_size.1) as usize]),
                None => self.fitted(buf_size),
            };
            let buffer = pixels.and_then(|p| self.memfd_buffer(i, buf_size, &p));
            let s = self.outputs[i].surf.as_mut().expect("configured");
            if let Some((old, _)) = s.still.take() {
                old.destroy();
            }
            s.still = buffer.map(|b| (b, buf_size));
        }
        let vp = self.viewporter.is_some();
        let version = self.compositor_version;
        let s = self.outputs[i].surf.as_mut().expect("configured");
        let Some((buffer, _)) = s.still.clone() else {
            return;
        };
        if one {
            // A 1×1 colour stretched by the viewport.
            if s.geometry != Some((Transform::Normal, 1, Some(s.size))) {
                s.surface.set_buffer_transform(Transform::Normal);
                s.surface.set_buffer_scale(1);
                if let Some(v) = &s.viewport {
                    v.set_destination(s.size.0 as i32, s.size.1 as i32);
                }
                s.geometry = Some((Transform::Normal, 1, Some(s.size)));
            }
        } else {
            set_geometry(
                &s.surface,
                s.viewport.as_ref(),
                &mut s.geometry,
                s.size,
                Transform::Normal,
                buf_size,
                scale,
                vp,
            );
        }
        s.surface.attach(Some(&buffer), 0, 0);
        damage_all(&s.surface, buf_size, version);
        s.surface.commit();
        self.drop_decoded_if_done();
    }

    /// The still image fitted to `size`, decoding once for all outputs.
    fn fitted(&mut self, size: (u32, u32)) -> Option<Vec<u32>> {
        let (path, fill) = match &self.kind {
            Kind::Image(p, f) => (p.clone(), *f),
            Kind::Deskloop(Some(p), f) => (p.clone(), *f),
            _ => return None,
        };
        let decoded = self
            .decoded
            .get_or_insert_with(|| match image::decode(&path) {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("caelum-shell: wallpaper: {e}");
                    None
                }
            });
        let mut out = vec![0xff00_0000; (size.0 * size.1) as usize];
        if let Some(img) = decoded {
            image::fit(img, &mut out, size.0, size.1, fill);
        }
        Some(out)
    }

    fn drop_decoded_if_done(&mut self) {
        let waiting = self.outputs.iter().any(|o| {
            o.surf
                .as_ref()
                .is_some_and(|s| !s.configured || s.still.is_none())
        });
        if !waiting {
            self.decoded = None;
        }
    }

    /// Writes `pixels` into a fresh memfd and makes a buffer of it; the
    /// mapping and the pool go right away, the compositor keeps the pages.
    fn memfd_buffer(&self, i: usize, (w, h): (u32, u32), pixels: &[u32]) -> Option<WlBuffer> {
        let fd = memfd_with(pixels)
            .map_err(|e| eprintln!("caelum-shell: wallpaper buffer: {e}"))
            .ok()?;
        let len = i32::try_from(pixels.len() * 4).ok()?;
        let pool = self
            .shm
            .as_ref()?
            .create_pool(fd.as_fd(), len, &self.qh, ());
        let tag = BufTag {
            global: self.outputs[i].global,
            slot: None,
        };
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            w as i32 * 4,
            Format::Xrgb8888,
            &self.qh,
            tag,
        );
        pool.destroy();
        Some(buffer)
    }

    fn add_surface(&mut self, i: usize) {
        let (Some(compositor), Some(layer_shell)) = (&self.compositor, &self.layer_shell) else {
            return;
        };
        let out = &mut self.outputs[i];
        if out.surf.is_some() {
            return;
        }
        let surface = compositor.create_surface(&self.qh, ());
        let region = compositor.create_region(&self.qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let layer = layer_shell.get_layer_surface(
            &surface,
            Some(&out.output),
            Layer::Background,
            "caelum-wallpaper".into(),
            &self.qh,
            out.global,
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, &self.qh, ()));
        surface.commit();
        out.surf = Some(Surf {
            surface,
            layer,
            viewport,
            size: (0, 0),
            configured: false,
            still: None,
            geometry: None,
            planes: Vec::new(),
            current: None,
            incoming: None,
            fade: None,
        });
    }

    fn drop_surf(&mut self, mut s: Surf) {
        for mut p in std::mem::take(&mut s.planes) {
            if let Some(b) = p.feed.take() {
                b.destroy(&mut self.feeds);
            }
            if let Some(a) = p.alpha.take() {
                a.destroy();
            }
            if let Some(v) = p.viewport.take() {
                v.destroy();
            }
            p.sub.destroy();
            p.surface.destroy();
        }
        if let Some((b, _)) = s.still.take() {
            b.destroy();
        }
        if let Some(v) = s.viewport.take() {
            v.destroy();
        }
        s.layer.destroy();
        s.surface.destroy();
        self.gc_feeds();
    }

    fn out_index(&self, global: u32) -> Option<usize> {
        self.outputs.iter().position(|o| o.global == global)
    }

    fn configure(&mut self, i: usize, size: (u32, u32)) {
        let s = self.outputs[i].surf.as_mut().expect("configured surface");
        let resized = s.size != size;
        s.size = size;
        s.configured = size.0 > 0 && size.1 > 0;
        if !s.configured {
            return;
        }
        if resized || s.still.is_none() {
            s.geometry = None;
            self.show_still(i);
        } else {
            s.surface.commit();
        }
        if resized {
            // Frames stay on screen: new scale or viewport, no new buffer
            // (attaching the same buffer again would release it early).
            let (scale, vp) = (self.outputs[i].scale, self.viewporter.is_some());
            let s = self.outputs[i].surf.as_mut().expect("configured");
            let size = s.size;
            for plane in &mut s.planes {
                if let Some((transform, shown)) = plane.shown {
                    plane.geometry = None;
                    set_geometry(
                        &plane.surface,
                        plane.viewport.as_ref(),
                        &mut plane.geometry,
                        size,
                        transform,
                        shown,
                        scale,
                        vp,
                    );
                    plane.surface.commit();
                }
            }
        }
        self.rebind(i);
        self.gc_feeds();
        self.tell_visibility();
    }
}

/// Sets the multiplier of a plane's alpha modifier.
fn set_opacity(plane: &mut Plane, opacity: f64) {
    if let Some(a) = &plane.alpha {
        a.set_multiplier((opacity.clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32);
    }
}

/// Sets transform, buffer scale and viewport for a buffer of `buffer` size
/// on a surface of logical `size`, sending only what changed.
#[allow(clippy::too_many_arguments)]
fn set_geometry(
    surface: &WlSurface,
    viewport: Option<&WpViewport>,
    geometry: &mut Option<Geometry>,
    size: (u32, u32),
    transform: Transform,
    buffer: (u32, u32),
    scale: i32,
    viewporter: bool,
) {
    let exact = buffer.0 == size.0 * scale as u32 && buffer.1 == size.1 * scale as u32;
    let (scale, dest) = if exact || !viewporter {
        (if exact { scale } else { 1 }, None)
    } else {
        (1, Some(size))
    };
    let want = (transform, scale, dest);
    if *geometry == Some(want) {
        return;
    }
    surface.set_buffer_transform(transform);
    surface.set_buffer_scale(scale);
    if let Some(v) = viewport {
        let (w, h) = dest.map_or((-1, -1), |(w, h)| (w as i32, h as i32));
        v.set_destination(w, h);
    }
    *geometry = Some(want);
}

fn damage_all(surface: &WlSurface, size: (u32, u32), compositor_version: u32) {
    if compositor_version >= 4 {
        surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
    } else {
        surface.damage(0, 0, i32::MAX, i32::MAX);
    }
}

/// A sealed-size memfd holding `pixels`.
fn memfd_with(pixels: &[u32]) -> io::Result<OwnedFd> {
    // SAFETY: plain syscalls on a descriptor we own; the mapping is written
    // within its length and unmapped before returning.
    unsafe {
        let fd = libc::memfd_create(
            c"caelum-wallpaper".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let len = pixels.len() * 4;
        if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) < 0 {
            return Err(io::Error::last_os_error());
        }
        let map = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        );
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), map.cast::<u32>(), pixels.len());
        libc::munmap(map, len);
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        );
        Ok(fd)
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut State,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor_version = version.min(4);
                    state.compositor = Some(registry.bind(name, state.compositor_version, qh, ()));
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "wp_alpha_modifier_v1" => {
                    state.alpha_modifier = Some(registry.bind(name, 1, qh, ()))
                }
                // Version 4 says which GPU the compositor draws with.
                "zwp_linux_dmabuf_v1" if version >= 4 => {
                    let dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, 4, qh, ());
                    dmabuf.get_default_feedback(qh, ());
                    state.dmabuf = Some(dmabuf);
                }
                "wl_output" => {
                    let output = registry.bind(name, version.min(4), qh, name);
                    state.outputs.push(Out {
                        global: name,
                        output,
                        name: None,
                        scale: 1,
                        surf: None,
                    });
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = state.out_index(name) {
                    let out = state.outputs.remove(i);
                    if let Some(s) = out.surf {
                        state.drop_surf(s);
                    }
                    if out.output.version() >= 3 {
                        out.output.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut State,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        let Some(i) = state.out_index(*global) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => state.outputs[i].name = Some(name),
            wl_output::Event::Scale { factor } => state.outputs[i].scale = factor.max(1),
            wl_output::Event::Done => {
                if state.outputs[i].surf.is_none() {
                    state.add_surface(i);
                } else if let Some(size) = state.outputs[i]
                    .surf
                    .as_ref()
                    .filter(|s| s.configured)
                    .map(|s| s.size)
                {
                    // The scale may have changed: rebuild for the same size.
                    let s = state.outputs[i].surf.as_mut().expect("checked");
                    s.size = (0, 0);
                    state.configure(i, size);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut State,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        let Some(i) = state.out_index(*global) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                state.configure(i, (width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(s) = state.outputs[i].surf.take() {
                    state.drop_surf(s);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, (u32, usize)> for State {
    fn event(
        state: &mut State,
        _: &WlCallback,
        event: wl_callback::Event,
        &(global, p): &(u32, usize),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(plane) = state
                .out_index(global)
                .and_then(|i| state.outputs[i].surf.as_mut())
                .and_then(|s| s.planes.get_mut(p))
        {
            plane.callback = false;
        }
    }
}

impl State {
    /// The compositor let go of a buffer of plane `p`'s binding of `feed`.
    fn released(&mut self, tag: &BufTag) {
        let Some((p, feed, slot)) = tag.slot else {
            return;
        };
        let live = self
            .out_index(tag.global)
            .and_then(|i| self.outputs[i].surf.as_mut())
            .and_then(|s| s.planes.get_mut(p))
            .and_then(|plane| plane.feed.as_mut())
            .filter(|b| b.feed == feed && b.pending[slot]);
        let b = match live {
            Some(b) => Some(b),
            None => self
                .retired
                .iter_mut()
                .find(|(g, rp, b)| {
                    *g == tag.global && *rp == p && b.feed == feed && b.pending[slot]
                })
                .map(|(_, _, b)| b),
        };
        if let Some(b) = b {
            b.pending[slot] = false;
            if let Some(f) = self.feeds.iter_mut().find(|f| f.id == feed) {
                f.unhold(slot);
            }
        }
        self.reap_retired();
        self.gc_feeds();
    }
}

impl Dispatch<WlBuffer, BufTag> for State {
    fn event(
        state: &mut State,
        _: &WlBuffer,
        event: wl_buffer::Event,
        tag: &BufTag,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released(tag);
        }
    }
}

impl Dispatch<WlBuffer, GpuTag> for State {
    fn event(
        state: &mut State,
        _: &WlBuffer,
        event: wl_buffer::Event,
        tag: &GpuTag,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let (wl_buffer::Event::Release, Some(tag)) = (event, tag.get()) {
            state.released(&tag.clone());
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, BufTag> for State {
    fn event(
        state: &mut State,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        tag: &BufTag,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        let Some((p, feed, slot)) = tag.slot else {
            return;
        };
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                let _ = buffer.data::<GpuTag>().map(|t| t.set(*tag));
                let binding = state
                    .out_index(tag.global)
                    .and_then(|i| state.outputs[i].surf.as_mut())
                    .and_then(|s| s.planes.get_mut(p))
                    .and_then(|plane| plane.feed.as_mut())
                    .filter(|b| b.feed == feed && b.gpu[slot].is_none());
                match binding {
                    Some(b) => {
                        b.gpu[slot] = Some(buffer);
                        // A frame announced before this import can show now
                        // (a still scene announces no other).
                        b.next_look = Instant::now();
                        // All three imported: the renderer can stop
                        // reading frames back.
                        if b.gpu.iter().all(Option::is_some)
                            && let Some(f) = state.feeds.iter_mut().find(|f| f.id == feed)
                            && !f.gpu
                            && f.slots.is_some()
                        {
                            f.tell(b'D');
                            f.gpu = true;
                        }
                    }
                    None => buffer.destroy(),
                }
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                eprintln!("caelum-shell: wallpaper: the compositor refused the renderer's dmabufs");
                if let Some(f) = state.feeds.iter_mut().find(|f| f.id == feed) {
                    f.slots = None;
                    if f.gpu {
                        f.tell(b'M');
                        f.gpu = false;
                    }
                }
            }
            _ => {}
        }
        params.destroy();
    }

    event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, GpuTag::new()),
    ]);
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut State,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event as E;
        let f = &mut state.feedback;
        match event {
            E::FormatTable { fd, size } => f.format_table(fd, size),
            E::MainDevice { device } => f.main_device(&device),
            E::TrancheTargetDevice { device } => f.tranche_target_device(&device),
            E::TrancheFormats { indices } => f.tranche_formats(&indices),
            E::TrancheDone => f.tranche_done(),
            E::Done => f.done(),
            _ => {}
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpAlphaModifierV1);
delegate_noop!(State: WpAlphaModifierSurfaceV1);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_wallpaper_rests_except_while_a_new_one_arrives() {
        let (unseen, held, arriving) = (true, true, true);
        assert!(!rests(!unseen, !held, !arriving), "playing");
        assert!(rests(!unseen, held, !arriving), "held");
        assert!(!rests(!unseen, held, arriving), "its first frame, once");
        // Locked or fully covered: nothing is drawn for a new one either.
        assert!(rests(unseen, held, arriving));
        assert!(rests(unseen, !held, arriving));

        let c = Control::default();
        c.locked.set(true);
        assert!(!c.hold() && !c.locked(), "no word from the compositor yet");
        c.connected.set(true);
        assert!(c.hold() && c.locked());
        c.locked.set(false);
        assert!(c.hold() && !c.locked(), "windows cover all of it");
        c.on_screen.set(true);
        assert!(!c.hold());
    }

    #[test]
    fn a_fade_eases_from_end_to_end_and_finishes() {
        let start = Instant::now();
        let rise = Fade {
            plane: 1,
            rising: true,
            start,
            clear: Some(0),
        };
        let fall = Fade {
            rising: false,
            ..rise
        };
        assert_eq!(rise.at(start), (0.0, false));
        assert_eq!(fall.at(start), (1.0, false));
        let (mid, over) = rise.at(start + FADE / 2);
        assert!((mid - 0.5).abs() < 1e-9 && !over, "smoothstep is symmetric");
        let (quarter, _) = rise.at(start + FADE / 4);
        assert!(quarter < 0.25, "slow start: {quarter}");
        assert_eq!(rise.at(start + FADE), (1.0, true));
        assert_eq!(fall.at(start + FADE * 2), (0.0, true));
        // The two schedules of a crossfade add up to one at every step.
        for k in 0..=10 {
            let t = start + FADE * k / 10;
            assert!((rise.at(t).0 + fall.at(t).0 - 1.0).abs() < 1e-9);
        }
    }
}
