//! The live wallpaper (`caelum-wallpaper run`): one background layer
//! surface per output on a Wayland connection of its own, frames rendered
//! into GBM dmabufs and attached through linux-dmabuf, so the compositor
//! samples them in place.
//!
//! Work happens only when a frame is wanted *and* the surface is shown:
//! an animated package renders the next frame when the compositor reports
//! the last one painted (frame callback), targeted at a vblank a whole
//! number of refresh periods later (commit-timing); a package that reads
//! no time renders only when an input it reads changes. While the
//! compositor says the wallpaper is covered (IPC `background_visible`),
//! nothing is rendered and no callback is asked for.
//!
//! Every frame is complete before it is committed (its native fence is
//! polled), so the compositor never waits on this process's GPU work. A
//! frame that does not finish within [`HANG`] means a shader that does not
//! end: the engine reports it and exits with code 3, its surfaces vanish
//! and the shell's still image underneath shows.

use crate::cli::{self, Args};
use crate::gpu::{self, Gpu, Priority};
use crate::inputs::{self, Desktop, DesktopState, Location, Mouse, Pointer, Weather};
use crate::pkg::{self, Diagnostic, Package};
use crate::render::{Renderer, Targets};
use serde_json::json;
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags};
use smithay::backend::allocator::{Buffer, Fourcc, Modifier};
use smithay::backend::egl::fence::EGLFence;
use smithay::backend::egl::ffi::egl as egl_ffi;
use smithay::backend::renderer::gles::ffi;
use smithay::utils::DeviceFd;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_output::{self, Transform, WlOutput};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::commit_timing::v1::client::wp_commit_timer_v1::WpCommitTimerV1;
use wayland_protocols::wp::commit_timing::v1::client::wp_commit_timing_manager_v1::WpCommitTimingManagerV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::presentation_time::client::wp_presentation::{self, WpPresentation};
use wayland_protocols::wp::presentation_time::client::wp_presentation_feedback::{
    self, WpPresentationFeedback,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, Anchor, ZwlrLayerSurfaceV1,
};

/// A frame that takes longer than this is a hang.
pub const HANG: Duration = Duration::from_secs(2);
/// Buffers per output: one shown, one queued for its vblank, one being
/// drawn (Wallpaper.lean `three_buffers_never_wait`).
const BUFFERS: usize = 3;
/// The layer-shell namespace the compositor sees.
pub const NAMESPACE: &str = "caelum-wallpaper-engine";
/// Re-anchor the vblank grid with presentation feedback this often.
const GRID_EVERY: u32 = 240;

fn now_ns(clock: libc::clockid_t) -> i128 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the struct.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec)
}

/// A dmabuf the shown pass draws into, and its `wl_buffer`.
struct Buf {
    _bo: GbmBuffer,
    _dmabuf: Dmabuf,
    image: *const std::ffi::c_void,
    rb: u32,
    fbo: u32,
    wl: WlBuffer,
    busy: bool,
}

#[derive(Debug, Default)]
enum Phase {
    /// Nothing in flight.
    #[default]
    Idle,
    /// Drawn; waiting for the fence (fd, buffer, target ns, start ns).
    Drawing(OwnedFd, usize, i128, i128),
    /// Committed; waiting for the frame callback.
    Shown,
}

struct Surf {
    id: u32,
    output: WlOutput,
    output_name: String,
    wl: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    timer: Option<WpCommitTimerV1>,
    /// Logical size from the layer configure.
    size: (u32, u32),
    configured: bool,
    resized: bool,
    dead: bool,
    targets: Option<Targets>,
    bufs: Vec<Buf>,
    phase: Phase,
    /// Set by the frame callback (the last commit was painted).
    painted: bool,
    /// A frame is wanted at this presentation time (ns, presentation
    /// clock).
    want: Option<i128>,
    /// Inputs changed since the last frame.
    dirty: bool,
    /// Shown according to the compositor (IPC); true without IPC.
    visible: bool,
    /// The vblank grid: last presented time and refresh period (ns).
    presented: Option<i128>,
    refresh_ns: i128,
    since_grid: u32,
    last_target: Option<i128>,
    last_render: i128,
    frames: u64,
    gpu_ns: f64,
    shown_buf: Option<usize>,
}

struct Out {
    global: u32,
    wl: WlOutput,
    name: String,
    scale: i32,
    refresh_mhz: i32,
    done: bool,
}

#[derive(Default)]
struct Feedback {
    table: Vec<(u32, u64)>,
    main: Option<u64>,
    tranche_dev: Option<u64>,
    tranche: Vec<u16>,
    mods: Vec<u64>,
    done: bool,
}

/// The Wayland side; handlers only record, the engine acts.
pub struct App {
    compositor: Option<WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    viewporter: Option<WpViewporter>,
    presentation: Option<WpPresentation>,
    timing: Option<WpCommitTimingManagerV1>,
    clock: libc::clockid_t,
    outputs: Vec<Out>,
    surfs: Vec<Surf>,
    feedback: Feedback,
    v3_mods: Vec<u64>,
    next_id: u32,
    closed: bool,
}

impl App {
    fn surf(&mut self, id: u32) -> Option<&mut Surf> {
        self.surfs.iter_mut().find(|s| s.id == id)
    }
}

/// What the engine was started with (and what `load` changes).
#[derive(Clone, Debug)]
struct Config {
    package: String,
    fps: Option<f64>,
    scale: Option<f64>,
    params: BTreeMap<String, toml::Value>,
}

struct Engine {
    app: App,
    conn: Connection,
    queue: EventQueue<App>,
    qh: QueueHandle<App>,
    gpu: Gpu,
    allocator: GbmAllocator<DeviceFd>,
    mods: Vec<Modifier>,
    renderer: Renderer,
    config: Config,
    pkg_dir: PathBuf,
    /// Package clock origin (ns, presentation clock).
    t0: i128,
    wrap: f64,
    mouse: Mouse,
    pointer: Option<(String, Pointer)>,
    desktop: Desktop,
    weather: Option<Weather>,
    location: Option<Location>,
    locked: bool,
    timerfd: OwnedFd,
    inotify: Option<OwnedFd>,
    reload_at: Option<i128>,
    control: Option<UnixStream>,
    control_buf: Vec<u8>,
    listener: Option<UnixListener>,
    socket_path: Option<PathBuf>,
    clients: Vec<(UnixStream, Vec<u8>)>,
    ipc: Option<UnixStream>,
    ipc_buf: Vec<u8>,
    last_error: Option<String>,
    sun_minute: i64,
}

fn config_from(a: &Args) -> Result<Config, String> {
    let package = a
        .pos
        .first()
        .cloned()
        .or_else(|| a.get("package").map(str::to_owned))
        .ok_or("run needs a package")?;
    let num = |k: &str| {
        a.get(k)
            .map(|s| s.parse::<f64>().map_err(|_| format!("--{k} N")))
            .transpose()
    };
    Ok(Config {
        package,
        fps: num("fps")?,
        scale: num("scale")?,
        params: cli::params(a.opts.get("param").map_or(&[], Vec::as_slice))?,
    })
}

/// Loads and compiles the package for `config` on `gpu`.
fn compile(gpu: &Gpu, config: &Config) -> Result<(Renderer, Vec<Diagnostic>), Vec<Diagnostic>> {
    let (mut p, mut warn) = cli::load(&config.package, &config.params)?;
    if let Some(f) = config.fps {
        p.manifest.fps = f.clamp(0.0, 240.0);
    }
    if let Some(s) = config.scale {
        p.manifest.scale = s.clamp(0.1, 2.0);
    }
    let (r, w) = Renderer::new(gpu, p)?;
    warn.extend(w);
    Ok((r, warn))
}

pub fn run(a: &Args) -> i32 {
    // Die with the shell that started us.
    // SAFETY: prctl with a signal number.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) };
    let control = a
        .get("control-fd")
        .and_then(|s| s.parse::<RawFd>().ok())
        .map(|fd| {
            // SAFETY: the shell passed us this fd and nothing else owns it;
            // trial children must not inherit it (their exit would not be ours).
            let s = unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                UnixStream::from_raw_fd(fd)
            };
            let _ = s.set_nonblocking(true);
            s
        });
    match Engine::start(a, control) {
        Ok(mut e) => e.run(),
        Err((code, msg)) => {
            eprintln!("caelum-wallpaper: {msg}");
            code
        }
    }
}

fn tell(control: &mut Option<UnixStream>, v: serde_json::Value) {
    if let Some(c) = control {
        let mut line = v.to_string();
        line.push('\n');
        let _ = c.write_all(line.as_bytes());
    }
}

impl Engine {
    fn start(a: &Args, mut control: Option<UnixStream>) -> Result<Engine, (i32, String)> {
        let config = config_from(a).map_err(|e| (2, e))?;
        let conn = Connection::connect_to_env().map_err(|e| (2, format!("Wayland: {e}")))?;
        let mut queue: EventQueue<App> = conn.new_event_queue();
        let qh = queue.handle();
        let mut app = App {
            compositor: None,
            layer_shell: None,
            dmabuf: None,
            viewporter: None,
            presentation: None,
            timing: None,
            clock: libc::CLOCK_MONOTONIC,
            outputs: Vec::new(),
            surfs: Vec::new(),
            feedback: Feedback::default(),
            v3_mods: Vec::new(),
            next_id: 1,
            closed: false,
        };
        conn.display().get_registry(&qh, ());
        queue
            .roundtrip(&mut app)
            .map_err(|e| (2, format!("Wayland: {e}")))?;
        if app.compositor.is_none() || app.layer_shell.is_none() {
            return Err((
                2,
                "the compositor lacks wl_compositor or zwlr_layer_shell_v1".into(),
            ));
        }
        let Some(dmabuf) = app.dmabuf.clone() else {
            return Err((2, "the compositor lacks zwp_linux_dmabuf_v1".into()));
        };
        if dmabuf.version() >= 4 {
            dmabuf.get_default_feedback(&qh, ());
        }
        queue
            .roundtrip(&mut app)
            .map_err(|e| (2, format!("Wayland: {e}")))?;
        queue
            .roundtrip(&mut app)
            .map_err(|e| (2, format!("Wayland: {e}")))?;
        // The GPU: the compositor's main device, so it imports our buffers.
        let dev = match (
            a.get("device"),
            app.feedback.main.and_then(gpu::render_node_of),
        ) {
            (Some(d), _) => gpu::pick(Some(d)),
            (None, Some(p)) => gpu::pick(Some(&p.display().to_string())),
            (None, None) => gpu::pick(None),
        }
        .map_err(|e| (2, e))?;
        let gpu = Gpu::open(&dev, Priority::Low).map_err(|e| (2, e))?;
        // Modifiers for XRGB8888 the compositor takes and we can render.
        let xr24 = Fourcc::Xrgb8888 as u32;
        let theirs: Vec<u64> = if app.feedback.done {
            app.feedback.mods.clone()
        } else {
            app.v3_mods.clone()
        };
        let ours: Vec<u64> = gpu
            .display
            .dmabuf_render_formats()
            .iter()
            .filter(|f| f.code as u32 == xr24)
            .map(|f| u64::from(f.modifier))
            .collect();
        let mut mods: Vec<Modifier> = ours
            .iter()
            .filter(|m| theirs.is_empty() || theirs.contains(m))
            .map(|&m| Modifier::from(m))
            .collect();
        if mods.is_empty() {
            mods = vec![Modifier::Linear];
        }
        let allocator = GbmAllocator::new(gpu.gbm.clone(), GbmBufferFlags::RENDERING);
        if let Some(dir) = pkg::resolve(&config.package)
            && let Some(msg) = pkg::recorded_fault(&dir)
        {
            let msg = format!(
                "this version of {} hung or faulted the GPU before ({msg}); edit it, then `caelum-wallpaper check` it",
                dir.display()
            );
            tell(&mut control, json!({ "status": "fault", "message": msg }));
            return Err((3, msg));
        }
        let (renderer, warn) = match compile(&gpu, &config) {
            Ok(r) => r,
            Err(d) => {
                let text: Vec<String> = d.iter().map(|x| x.to_string()).collect();
                tell(
                    &mut control,
                    json!({ "status": "error", "message": text.join("\n") }),
                );
                return Err((1, text.join("\n")));
            }
        };
        for w in &warn {
            eprintln!("caelum-wallpaper: {w}");
        }
        let pkg_dir = renderer.pkg.dir.clone();
        let wrap = renderer.pkg.time_wrap();
        // SAFETY: plain timerfd creation.
        let tfd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if tfd < 0 {
            return Err((2, "timerfd_create failed".into()));
        }
        // SAFETY: a fresh fd we own.
        let timerfd = unsafe { OwnedFd::from_raw_fd(tfd) };
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let socket_path =
            caelum_config::paths::runtime_dir().join(format!("caelum-wallpaper-{display}.sock"));
        let listener = bind_socket(&socket_path);
        let ipc = if control.is_some() {
            None
        } else {
            watch_background(&display)
        };
        let t0 = now_ns(app.clock);
        let mut e = Engine {
            app,
            conn,
            queue,
            qh,
            gpu,
            allocator,
            mods,
            renderer,
            config,
            pkg_dir,
            t0,
            wrap,
            mouse: Mouse::default(),
            pointer: None,
            desktop: Desktop::default(),
            weather: None,
            location: None,
            locked: false,
            timerfd,
            inotify: None,
            reload_at: None,
            control,
            control_buf: Vec::new(),
            listener: listener
                .as_ref()
                .ok()
                .map(|l| l.try_clone().expect("listener clone")),
            socket_path: listener.ok().map(|_| socket_path),
            clients: Vec::new(),
            ipc,
            ipc_buf: Vec::new(),
            last_error: None,
            sun_minute: -1,
        };
        e.watch_package();
        e.sync_surfaces();
        tell(
            &mut e.control,
            json!({ "status": "running", "package": e.renderer.pkg.manifest.name }),
        );
        Ok(e)
    }

    /// Inotify on the package directory and its asset folders (hot
    /// reload).
    fn watch_package(&mut self) {
        // SAFETY: plain inotify calls on a fresh fd.
        unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return;
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_DELETE;
            let mut dirs = vec![self.pkg_dir.clone()];
            if let Ok(rd) = std::fs::read_dir(&self.pkg_dir) {
                dirs.extend(rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.path()));
            }
            for d in dirs {
                if let Ok(c) = std::ffi::CString::new(d.as_os_str().as_encoded_bytes()) {
                    libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask);
                }
            }
            self.inotify = Some(fd);
        }
    }

    /// A surface for every output that has none; drop the dead ones.
    fn sync_surfaces(&mut self) {
        let qh = self.qh.clone();
        let app = &mut self.app;
        for s in app.surfs.iter_mut().filter(|s| s.dead) {
            for b in s.bufs.drain(..) {
                free_buf(&self.gpu, b);
            }
            if let Some(t) = s.targets.take() {
                t.destroy(&self.gpu);
            }
            s.layer.destroy();
            s.wl.destroy();
        }
        app.surfs.retain(|s| !s.dead);
        let (Some(comp), Some(shell)) = (app.compositor.clone(), app.layer_shell.clone()) else {
            return;
        };
        for o in app.outputs.iter().filter(|o| o.done) {
            if app.surfs.iter().any(|s| s.output == o.wl) {
                continue;
            }
            let id = app.next_id;
            app.next_id += 1;
            let wl = comp.create_surface(&qh, id);
            let layer = shell.get_layer_surface(
                &wl,
                Some(&o.wl),
                Layer::Background,
                NAMESPACE.into(),
                &qh,
                id,
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            let empty: WlRegion = comp.create_region(&qh, ());
            wl.set_input_region(Some(&empty));
            empty.destroy();
            // GL draws bottom-up; the compositor flips while sampling.
            wl.set_buffer_transform(Transform::Flipped180);
            let viewport = app
                .viewporter
                .as_ref()
                .map(|v| v.get_viewport(&wl, &qh, ()));
            let timer = app.timing.as_ref().map(|t| t.get_timer(&wl, &qh, ()));
            wl.commit();
            let refresh_ns = if o.refresh_mhz > 0 {
                1_000_000_000_000 / i128::from(o.refresh_mhz)
            } else {
                16_666_667
            };
            app.surfs.push(Surf {
                id,
                output: o.wl.clone(),
                output_name: o.name.clone(),
                wl,
                layer,
                viewport,
                timer,
                size: (0, 0),
                configured: false,
                resized: false,
                dead: false,
                targets: None,
                bufs: Vec::new(),
                phase: Phase::Idle,
                painted: false,
                want: None,
                dirty: true,
                visible: true,
                presented: None,
                refresh_ns,
                since_grid: GRID_EVERY,
                last_target: None,
                last_render: 0,
                frames: 0,
                gpu_ns: 0.0,
                shown_buf: None,
            });
        }
    }

    fn scale_of(&self, s: &Surf) -> i32 {
        self.app
            .outputs
            .iter()
            .find(|o| o.wl == s.output)
            .map_or(1, |o| o.scale.max(1))
    }

    /// Allocates targets and buffers for surfaces that were (re)sized.
    fn realize(&mut self, i: usize) -> Result<(), String> {
        let scale = self.scale_of(&self.app.surfs[i]);
        let s = &mut self.app.surfs[i];
        if !s.resized {
            return Ok(());
        }
        s.resized = false;
        for b in s.bufs.drain(..) {
            free_buf(&self.gpu, b);
        }
        if let Some(t) = s.targets.take() {
            t.destroy(&self.gpu);
        }
        let (pw, ph) = (s.size.0 * scale as u32, s.size.1 * scale as u32);
        let t = self.renderer.targets(&self.gpu, pw, ph)?;
        let [rw, rh] = t.render;
        let dmabuf = self.app.dmabuf.clone().ok_or("no linux-dmabuf")?;
        for k in 0..BUFFERS {
            let b = alloc_buf(
                &self.gpu,
                &mut self.allocator,
                &self.mods,
                rw,
                rh,
                &dmabuf,
                &self.qh,
                (s.id, k),
            )?;
            s.bufs.push(b);
        }
        if let Some(v) = &s.viewport {
            v.set_destination(s.size.0 as i32, s.size.1 as i32);
        }
        s.targets = Some(t);
        s.want = Some(now_ns(self.app.clock));
        s.phase = Phase::Idle;
        s.shown_buf = None;
        Ok(())
    }

    fn run(&mut self) -> i32 {
        loop {
            if let Err(e) = self.queue.dispatch_pending(&mut self.app) {
                eprintln!("caelum-wallpaper: Wayland: {e}");
                return 0;
            }
            if self.app.closed {
                return 0;
            }
            self.after_events();
            if let Err(e) = self.conn.flush()
                && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
            {
                eprintln!("caelum-wallpaper: Wayland: {e}");
                return 0;
            }
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            // Poll set: Wayland, timer, inotify, control, socket, its
            // clients, the compositor's IPC, and every frame's fence.
            let mut fds: Vec<libc::pollfd> = Vec::new();
            let mut push = |fd: RawFd| {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                fds.len() - 1
            };
            let w = push(guard.connection_fd().as_raw_fd());
            let t = push(self.timerfd.as_raw_fd());
            let ino = self.inotify.as_ref().map(|f| push(f.as_raw_fd()));
            let ctl = self.control.as_ref().map(|c| push(c.as_raw_fd()));
            let lis = self.listener.as_ref().map(|l| push(l.as_raw_fd()));
            let cl: Vec<usize> = self
                .clients
                .iter()
                .map(|(c, _)| push(c.as_raw_fd()))
                .collect();
            let ipc = self.ipc.as_ref().map(|c| push(c.as_raw_fd()));
            let fences: Vec<(usize, usize)> = self
                .app
                .surfs
                .iter()
                .enumerate()
                .filter_map(|(i, s)| match &s.phase {
                    Phase::Drawing(fd, ..) => Some((i, push(fd.as_raw_fd()))),
                    _ => None,
                })
                .collect();
            self.arm_timer();
            // A drawing frame bounds the sleep (the hang watchdog).
            let timeout = if fences.is_empty() { -1 } else { 250 };
            // SAFETY: `fds` is a valid array of pollfds.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if n < 0 {
                drop(guard);
                continue;
            }
            let ready = |k: usize| fds[k].revents != 0;
            if ready(w) {
                if let Err(e) = guard.read()
                    && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    eprintln!("caelum-wallpaper: Wayland: {e}");
                    return 0;
                }
            } else {
                drop(guard);
            }
            if ready(t) {
                let mut b = [0u8; 8];
                // SAFETY: reading the expiration count into 8 bytes.
                unsafe { libc::read(self.timerfd.as_raw_fd(), b.as_mut_ptr() as *mut _, 8) };
            }
            if ino.is_some_and(ready) {
                self.inotify_ready();
            }
            if ctl.is_some_and(ready) && !self.control_ready() {
                return 0;
            }
            if lis.is_some_and(ready) {
                self.accept();
            }
            let readable: Vec<usize> = cl
                .iter()
                .enumerate()
                .filter(|(_, k)| ready(**k))
                .map(|(i, _)| i)
                .collect();
            self.clients_ready(&readable);
            if ipc.is_some_and(ready) {
                self.ipc_ready();
            }
            for (i, k) in fences {
                if ready(k) {
                    self.fence_ready(i);
                }
            }
            if let Some(code) = self.watchdog() {
                return code;
            }
        }
    }

    /// Acts on what the handlers recorded: new surfaces, sizes, painted
    /// frames, wanted frames.
    fn after_events(&mut self) {
        self.sync_surfaces();
        let now = now_ns(self.app.clock);
        // Reload when the debounce ran out.
        if self.reload_at.is_some_and(|t| now >= t) {
            self.reload_at = None;
            self.reload();
        }
        self.refresh_slow_inputs();
        let animated = self.renderer.animated() || self.desktop.easing(self.clock_secs(now));
        for i in 0..self.app.surfs.len() {
            if !self.app.surfs[i].configured {
                continue;
            }
            if let Err(e) = self.realize(i) {
                self.error(format!("output {}: {e}", self.app.surfs[i].output_name));
                continue;
            }
            let s = &mut self.app.surfs[i];
            if s.painted {
                s.painted = false;
                if matches!(s.phase, Phase::Shown) {
                    s.phase = Phase::Idle;
                }
                if animated && s.visible {
                    s.want = Some(next_target(s, self.renderer.pkg.manifest.fps, now));
                }
            }
            // A surface shows nothing until its first frame, so that one is
            // drawn even when the compositor says the desktop is hidden
            // (it may say so because nothing is there yet).
            let shown = s.visible || s.frames == 0;
            if s.dirty && shown && s.want.is_none() && matches!(s.phase, Phase::Idle) {
                // A static package, or an animated one that was idle:
                // at most one frame per frame interval.
                let interval = interval_ns(s, self.renderer.pkg.manifest.fps);
                s.want = Some(now.max(s.last_render + interval));
            }
            if !shown {
                s.want = None;
            }
            if let Some(want) = s.want
                && matches!(s.phase, Phase::Idle)
            {
                // With commit-timing the frame is drawn now and the
                // compositor holds it for its vblank; without, a timer
                // starts it one refresh ahead.
                let lead = s.refresh_ns + (s.gpu_ns as i128) + 1_000_000;
                if s.timer.is_some() || now >= want - lead {
                    self.draw(i, want);
                }
            }
        }
    }

    fn clock_secs(&self, now: i128) -> f64 {
        (now - self.t0) as f64 / 1e9
    }

    /// The sun, moon and date for packages that read them, once a minute.
    fn refresh_slow_inputs(&mut self) {
        let u = &self.renderer.uses;
        if !(u.sun || u.date) {
            return;
        }
        let unix = inputs::unix_now();
        let minute = (unix / 60.0) as i64;
        if minute != self.sun_minute {
            self.sun_minute = minute;
            if u.sun || (u.date && !u.time) {
                for s in &mut self.app.surfs {
                    s.dirty = true;
                }
            }
        }
    }

    fn arm_timer(&self) {
        let now = now_ns(self.app.clock);
        let mut at: Option<i128> = self.reload_at;
        for s in &self.app.surfs {
            if let (Some(w), Phase::Idle, true) = (s.want, &s.phase, s.timer.is_none()) {
                let t = w - s.refresh_ns - s.gpu_ns as i128 - 1_000_000;
                at = Some(at.map_or(t, |a: i128| a.min(t)));
            }
        }
        // Static packages that read the date/sun: the next minute.
        if self.renderer.uses.sun || (self.renderer.uses.date && !self.renderer.animated()) {
            let unix = inputs::unix_now();
            let next = now
                + (((unix / 60.0).floor() + 1.0) * 60.0 - unix) as i128 * 1_000_000_000
                + 50_000_000;
            at = Some(at.map_or(next, |a| a.min(next)));
        }
        let mut spec: libc::itimerspec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        };
        if let Some(t) = at {
            let d = (t - now).max(1);
            spec.it_value.tv_sec = (d / 1_000_000_000) as libc::time_t;
            spec.it_value.tv_nsec = (d % 1_000_000_000) as libc::c_long;
        }
        // SAFETY: a relative timerfd setting (zero disarms).
        unsafe { libc::timerfd_settime(self.timerfd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
    }

    /// Draws surface `i`'s frame for presentation at `target`.
    fn draw(&mut self, i: usize, target: i128) {
        let now = now_ns(self.app.clock);
        let secs = self.clock_secs(target.max(now));
        let fps = self.renderer.pkg.manifest.fps;
        let pointer = self.pointer.clone();
        let desk = self.desktop.uniform(self.clock_secs(now));
        let unix = inputs::unix_now();
        let date = inputs::date(unix);
        let sun = inputs::sun_uniform(unix, f64::from(date[3]), self.location);
        let s = &mut self.app.surfs[i];
        let Some(k) = s.bufs.iter().position(|b| !b.busy) else {
            return;
        };
        let Some(t) = s.targets.as_mut() else { return };
        let mut f = inputs::Frame::at(
            secs,
            self.wrap,
            t.out[0],
            t.out[1],
            self.renderer.pkg.manifest.scale,
        );
        f.dt = if s.last_render > 0 {
            ((target - s.last_target.unwrap_or(target)) as f64 / 1e9).clamp(0.0, 0.25) as f32
        } else {
            0.0
        };
        f.fps = fps as f32;
        f.date = date;
        f.sun = sun;
        f.desktop = desk;
        if let Some(w) = &self.weather {
            f.set_weather(w);
        }
        if let Some((out, p)) = &pointer
            && *out == s.output_name
        {
            self.mouse.update(p);
            f.pointer = [
                p.x,
                1.0 - p.y,
                if p.over { 1.0 } else { 0.0 },
                if p.pressed { 1.0 } else { 0.0 },
            ];
        }
        f.mouse = self.mouse;
        let fbo = s.bufs[k].fbo;
        self.renderer
            .render(&self.gpu, t, &mut f, fbo, self.gpu.info.timer_queries);
        self.mouse = f.mouse;
        // SAFETY: GL is current.
        unsafe { self.gpu.gl.Flush() };
        let fence = EGLFence::create(&self.gpu.display)
            .ok()
            .and_then(|f| f.export().ok());
        s.want = None;
        s.dirty = false;
        s.last_render = now;
        s.last_target = Some(target);
        match fence {
            Some(fd) => s.phase = Phase::Drawing(fd, k, target, now),
            None => {
                // No native fences: wait here (bounded) instead.
                if let Err(e) = cli::finish(&self.gpu, HANG) {
                    self.fault(&e);
                }
                self.commit(i, k, target);
            }
        }
    }

    fn fence_ready(&mut self, i: usize) {
        let s = &mut self.app.surfs[i];
        let Phase::Drawing(_, k, target, _) = std::mem::take(&mut s.phase) else {
            return;
        };
        if let Some(st) = self.gpu.reset_status() {
            self.fault(&format!(
                "the GPU context was lost (0x{st:x}): the shader faulted"
            ));
        }
        self.commit(i, k, target);
    }

    fn commit(&mut self, i: usize, k: usize, target: i128) {
        let timings = self.renderer.timings(&self.gpu);
        let qh = self.qh.clone();
        let animated = self.renderer.animated();
        let presentation = self.app.presentation.clone();
        let s = &mut self.app.surfs[i];
        if let Some(ns) = timings {
            let total: u64 = ns.iter().sum();
            s.gpu_ns = if s.frames == 0 {
                total as f64
            } else {
                s.gpu_ns * 0.9 + total as f64 * 0.1
            };
        }
        let b = &mut s.bufs[k];
        b.busy = true;
        s.wl.attach(Some(&b.wl), 0, 0);
        s.wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
        if animated {
            s.wl.frame(&qh, s.id);
        }
        if s.since_grid >= GRID_EVERY
            && let Some(p) = &presentation
        {
            p.feedback(&s.wl, &qh, s.id);
            s.since_grid = 0;
        }
        s.since_grid += 1;
        if let Some(t) = &s.timer {
            // Aim half a refresh early: the compositor shows a timed
            // commit at the first vblank at or after its time.
            let at = (target - s.refresh_ns / 2).max(0);
            let sec = (at / 1_000_000_000) as u64;
            t.set_timestamp((sec >> 32) as u32, sec as u32, (at % 1_000_000_000) as u32);
        }
        s.wl.commit();
        s.phase = if animated { Phase::Shown } else { Phase::Idle };
        s.shown_buf = Some(k);
        s.frames += 1;
    }

    /// A frame that has not finished within [`HANG`] is a shader that does
    /// not end.
    fn watchdog(&mut self) -> Option<i32> {
        let now = now_ns(self.app.clock);
        let hung = self.app.surfs.iter().any(|s| matches!(s.phase, Phase::Drawing(_, _, _, t0) if now - t0 > HANG.as_nanos() as i128));
        if hung {
            self.fault(&format!(
                "a frame did not finish within {} s: the shader does not end",
                HANG.as_secs()
            ));
        }
        None
    }

    /// Reports a GPU fault and leaves at once (the context may be wedged;
    /// no teardown). The shell keeps its still image and does not restart
    /// this package until it changes.
    fn fault(&mut self, msg: &str) -> ! {
        eprintln!("caelum-wallpaper: fault: {msg}");
        pkg::record_fault(&self.pkg_dir, msg);
        tell(
            &mut self.control,
            json!({ "status": "fault", "message": msg }),
        );
        if let Some(p) = &self.socket_path {
            let _ = std::fs::remove_file(p);
        }
        // SAFETY: exiting the process.
        unsafe { libc::_exit(3) }
    }

    fn error(&mut self, msg: String) {
        eprintln!("caelum-wallpaper: {msg}");
        tell(
            &mut self.control,
            json!({ "status": "error", "message": msg }),
        );
        self.last_error = Some(msg);
    }

    fn inotify_ready(&mut self) {
        let Some(fd) = &self.inotify else { return };
        let mut buf = [0u8; 4096];
        // SAFETY: reading inotify events into our buffer.
        while unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) } > 0 {}
        // Editors write in bursts: reload 150 ms after the last event.
        self.reload_at = Some(now_ns(self.app.clock) + 150_000_000);
    }

    /// Hot reload: a trial in a child process first (a shader that hangs
    /// or faults takes the child, not this engine), then the swap.
    fn reload(&mut self) {
        let size = self
            .app
            .surfs
            .first()
            .and_then(|s| s.targets.as_ref().map(|t| t.out))
            .unwrap_or([1920, 1080]);
        match trial(&self.config, &self.gpu.info.device, size) {
            Ok(()) => {}
            Err(msg) => {
                if msg.contains("hung or faulted")
                    && let Some(dir) = pkg::resolve(&self.config.package)
                {
                    pkg::record_fault(&dir, &msg);
                }
                self.error(format!("reload refused, the old wallpaper stays:\n{msg}"));
                return;
            }
        }
        match compile(&self.gpu, &self.config) {
            Ok((r, warn)) => {
                for w in warn {
                    eprintln!("caelum-wallpaper: {w}");
                }
                let old = std::mem::replace(&mut self.renderer, r);
                old.destroy(&self.gpu);
                self.wrap = self.renderer.pkg.time_wrap();
                if self.renderer.pkg.dir != self.pkg_dir {
                    self.pkg_dir = self.renderer.pkg.dir.clone();
                    self.watch_package();
                }
                for s in &mut self.app.surfs {
                    s.resized = s.configured;
                    s.dirty = true;
                }
                self.last_error = None;
                tell(
                    &mut self.control,
                    json!({ "status": "running", "package": self.renderer.pkg.manifest.name }),
                );
                eprintln!(
                    "caelum-wallpaper: reloaded {}",
                    self.renderer.pkg.manifest.name
                );
            }
            Err(d) => {
                let text: Vec<String> = d.iter().map(|x| x.to_string()).collect();
                self.error(format!(
                    "reload failed, the old wallpaper stays:\n{}",
                    text.join("\n")
                ));
            }
        }
    }

    fn mark_dirty(&mut self, used: bool) {
        if used {
            for s in &mut self.app.surfs {
                s.dirty = true;
            }
        }
    }

    /// One message from the shell or a client: JSON with one key.
    fn message(&mut self, v: &serde_json::Value) -> serde_json::Value {
        let now = self.clock_secs(now_ns(self.app.clock));
        if let Some(p) = v.get("pointer") {
            let out = p
                .get("output")
                .and_then(|o| o.as_str())
                .unwrap_or("")
                .to_owned();
            if let Ok(ptr) = serde_json::from_value::<Pointer>(p.clone()) {
                self.pointer = Some((out, ptr));
                self.mark_dirty(self.renderer.uses.pointer);
            }
        }
        if let Some(d) = v.get("desktop")
            && let Ok(ds) = serde_json::from_value::<DesktopState>(d.clone())
        {
            self.desktop.set(ds, now);
            self.mark_dirty(self.renderer.uses.desktop);
        }
        if let Some(w) = v.get("weather")
            && let Ok(w) = serde_json::from_value::<Weather>(w.clone())
        {
            self.weather = Some(w);
            self.mark_dirty(self.renderer.uses.weather);
        }
        if let Some(l) = v.get("location")
            && let Ok(l) = serde_json::from_value::<Location>(l.clone())
        {
            self.location = Some(l);
            self.mark_dirty(self.renderer.uses.sun);
        }
        // `[[output, visible], ...]`: the compositor's `background_visible`
        // as the shell last heard it.
        if let Some(b) = v.get("background")
            && let Ok(list) = serde_json::from_value::<Vec<(String, bool)>>(b.clone())
        {
            for (output, visible) in list {
                self.set_visible(&output, visible);
            }
        }
        if let Some(l) = v.get("locked").and_then(|b| b.as_bool()) {
            self.locked = l;
        }
        if let Some(c) = v.get("config") {
            let mut config = self.config.clone();
            if let Some(p) = c.get("package").and_then(|p| p.as_str()) {
                config.package = p.to_owned();
            }
            config.fps = c.get("fps").and_then(|f| f.as_f64());
            config.scale = c.get("scale").and_then(|f| f.as_f64());
            config.params = c
                .get("params")
                .and_then(|p| p.as_object())
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| json_to_toml(v).map(|t| (k.clone(), t)))
                        .collect()
                })
                .unwrap_or_default();
            self.config = config;
            self.reload();
        }
        match v.get("cmd").and_then(|c| c.as_str()) {
            Some("status") => self.status(),
            Some("reload") => {
                self.reload();
                json!({ "ok": self.last_error.is_none(), "error": self.last_error })
            }
            Some("param") => {
                let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let value = v.get("value").and_then(json_to_toml);
                match value
                    .ok_or_else(|| "no value".to_owned())
                    .and_then(|val| self.renderer.set_param(name, &val))
                {
                    Ok(()) => {
                        self.mark_dirty(true);
                        json!({ "ok": true })
                    }
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            Some("capture") => {
                let path = v.get("path").and_then(|p| p.as_str()).map(PathBuf::from);
                match path
                    .ok_or_else(|| "no path".to_owned())
                    .and_then(|p| self.capture(&p))
                {
                    Ok(()) => json!({ "ok": true }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            Some(other) => json!({ "ok": false, "error": format!("unknown command `{other}`") }),
            None => json!({ "ok": true }),
        }
    }

    fn status(&self) -> serde_json::Value {
        let m = &self.renderer.pkg.manifest;
        let surfs: Vec<_> = self
            .app
            .surfs
            .iter()
            .map(|s| {
                json!({
                    "output": s.output_name,
                    "size": s.targets.as_ref().map(|t| t.out),
                    "render_size": s.targets.as_ref().map(|t| t.render),
                    "visible": s.visible,
                    "frames": s.frames,
                    "gpu_ms": s.gpu_ns / 1e6,
                    "refresh_hz": 1e9 / s.refresh_ns as f64,
                    "frame_interval_vblanks": frames_per(s, m.fps),
                })
            })
            .collect();
        json!({
            "ok": true,
            "package": m.name,
            "dir": self.renderer.pkg.dir,
            "fps": m.fps,
            "scale": m.scale,
            "animated": self.renderer.animated(),
            "uses": self.renderer.uses,
            "gpu": self.gpu.info.renderer,
            "commit_timing": self.app.timing.is_some(),
            "visibility_from_compositor": self.ipc.is_some() || self.control.is_some(),
            "outputs": surfs,
            "inputs": self.inputs_now(),
            "error": self.last_error,
        })
    }

    /// The inputs the next frame would see (for `status`: what the engine
    /// is receiving from the shell).
    fn inputs_now(&self) -> serde_json::Value {
        let now = now_ns(self.app.clock);
        let unix = inputs::unix_now();
        let date = inputs::date(unix);
        let mut f = inputs::Frame::at(0.0, self.wrap, 1, 1, 1.0);
        if let Some(w) = &self.weather {
            f.set_weather(w);
        }
        json!({
            "cDesktop": self.desktop.uniform(self.clock_secs(now)),
            "cPointer": self.pointer.as_ref().map(|(out, p)| json!({
                "output": out, "x": p.x, "y": p.y, "over": p.over, "pressed": p.pressed,
            })),
            "cSun": inputs::sun_uniform(unix, f64::from(date[3]), self.location),
            "cWeather": f.weather,
            "cWind": f.wind,
            "location": self.location,
        })
    }

    /// The last shown frame of the first output, as a PNG (what the
    /// compositor shows, before its scaling).
    fn capture(&self, path: &std::path::Path) -> Result<(), String> {
        let s = self
            .app
            .surfs
            .iter()
            .find(|s| s.shown_buf.is_some())
            .ok_or("nothing shown yet")?;
        let t = s.targets.as_ref().ok_or("no targets")?;
        let b = &s.bufs[s.shown_buf.expect("checked")];
        let [w, h] = t.render;
        let row = w as usize * 4;
        let mut buf = vec![0u8; row * h as usize];
        // SAFETY: GL is current; the buffer holds w×h RGBA8.
        unsafe {
            self.gpu.gl.BindFramebuffer(ffi::FRAMEBUFFER, b.fbo);
            self.gpu.gl.PixelStorei(ffi::PACK_ALIGNMENT, 1);
            self.gpu.gl.ReadPixels(
                0,
                0,
                w as i32,
                h as i32,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                buf.as_mut_ptr() as *mut _,
            );
        }
        let top_first: Vec<u8> = buf.chunks_exact(row).rev().flatten().copied().collect();
        crate::image::save_png(path, w, h, &top_first)
    }

    /// Lines from the shell. `false` when the shell went away.
    fn control_ready(&mut self) -> bool {
        let Some(c) = &mut self.control else {
            return true;
        };
        let mut buf = [0u8; 4096];
        loop {
            match c.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => self.control_buf.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }
        while let Some(nl) = self.control_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.control_buf.drain(..=nl).collect();
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) {
                let reply = self.message(&v);
                if v.get("cmd").is_some() {
                    tell(&mut self.control, reply);
                }
            }
        }
        true
    }

    fn accept(&mut self) {
        let Some(l) = &self.listener else { return };
        while let Ok((s, _)) = l.accept() {
            let _ = s.set_nonblocking(true);
            self.clients.push((s, Vec::new()));
        }
    }

    fn clients_ready(&mut self, which: &[usize]) {
        let mut gone = Vec::new();
        for &i in which {
            let mut buf = [0u8; 4096];
            let mut lines = Vec::new();
            {
                let (c, acc) = &mut self.clients[i];
                loop {
                    match c.read(&mut buf) {
                        Ok(0) => {
                            gone.push(i);
                            break;
                        }
                        Ok(n) => acc.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            gone.push(i);
                            break;
                        }
                    }
                }
                while let Some(nl) = acc.iter().position(|&b| b == b'\n') {
                    lines.push(acc.drain(..=nl).collect::<Vec<u8>>());
                }
            }
            for line in lines {
                let reply = match serde_json::from_slice::<serde_json::Value>(&line) {
                    Ok(v) => self.message(&v),
                    Err(e) => json!({ "ok": false, "error": e.to_string() }),
                };
                let mut out = reply.to_string();
                out.push('\n');
                let _ = self.clients[i].0.set_nonblocking(false);
                let _ = self.clients[i].0.write_all(out.as_bytes());
                let _ = self.clients[i].0.set_nonblocking(true);
            }
        }
        gone.sort_unstable();
        gone.dedup();
        for i in gone.into_iter().rev() {
            self.clients.remove(i);
        }
    }

    /// The compositor's `background_visible` events (others are dropped).
    fn ipc_ready(&mut self) {
        let Some(c) = &mut self.ipc else { return };
        let mut buf = [0u8; 4096];
        loop {
            match c.read(&mut buf) {
                Ok(0) => {
                    self.ipc = None;
                    for s in &mut self.app.surfs {
                        s.visible = true;
                    }
                    return;
                }
                Ok(n) => self.ipc_buf.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.ipc = None;
                    return;
                }
            }
        }
        while let Some(nl) = self.ipc_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.ipc_buf.drain(..=nl).collect();
            let Ok(ev) = serde_json::from_slice::<caelum_ipc::Event>(&line) else {
                continue;
            };
            if let caelum_ipc::Event::BackgroundVisible { output, visible } = ev {
                self.set_visible(&output, visible);
            }
        }
    }

    /// The compositor says whether any of `output`'s wallpaper is on
    /// screen (`Event::BackgroundVisible`, directly or through the shell).
    fn set_visible(&mut self, output: &str, visible: bool) {
        for s in self
            .app
            .surfs
            .iter_mut()
            .filter(|s| s.output_name == output)
        {
            let was = s.visible;
            s.visible = visible;
            if visible && !was {
                // Shown again: a fresh frame now, a fresh grid (a
                // callback still owed may come late or never).
                if matches!(s.phase, Phase::Shown) {
                    s.phase = Phase::Idle;
                }
                s.dirty = true;
                s.since_grid = GRID_EVERY;
                s.presented = None;
            }
        }
    }
}

/// Converts a JSON parameter value to TOML.
fn json_to_toml(v: &serde_json::Value) -> Option<toml::Value> {
    Some(match v {
        serde_json::Value::Bool(b) => toml::Value::Boolean(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) if !n.to_string().contains('.') => toml::Value::Integer(i),
            _ => toml::Value::Float(n.as_f64()?),
        },
        serde_json::Value::String(s) => toml::Value::String(s.clone()),
        serde_json::Value::Array(a) => {
            toml::Value::Array(a.iter().map(json_to_toml).collect::<Option<_>>()?)
        }
        _ => return None,
    })
}

/// How many vblanks one frame lasts at `fps`: a whole number, so frames
/// are evenly spaced (Wallpaper.lean `even_pacing`).
fn frames_per(s: &Surf, fps: f64) -> i128 {
    if fps <= 0.0 {
        return 1;
    }
    let refresh_hz = 1e9 / s.refresh_ns as f64;
    ((refresh_hz / fps).round() as i128).max(1)
}

fn interval_ns(s: &Surf, fps: f64) -> i128 {
    if fps <= 0.0 {
        return 0;
    }
    frames_per(s, fps) * s.refresh_ns
}

/// The presentation time of the next frame: `frames_per` vblanks after
/// the last target, on the presented grid, and not in the past.
fn next_target(s: &Surf, fps: f64, now: i128) -> i128 {
    let iv = interval_ns(s, fps).max(s.refresh_ns);
    let base = match (s.last_target, s.presented) {
        (Some(t), Some(p)) => {
            // Snap the last target onto the grid through the anchor.
            let k = ((t - p) as f64 / s.refresh_ns as f64).round() as i128;
            p + k * s.refresh_ns
        }
        (Some(t), None) => t,
        _ => now,
    };
    let mut next = base + iv;
    // Late (we were away or slow): the first grid slot a refresh ahead.
    if next < now + s.refresh_ns / 2 {
        let behind = (now + s.refresh_ns - next + iv - 1) / iv;
        next += behind * iv;
    }
    next
}

#[allow(clippy::too_many_arguments)]
fn alloc_buf(
    gpu: &Gpu,
    alloc: &mut GbmAllocator<DeviceFd>,
    mods: &[Modifier],
    w: u32,
    h: u32,
    dmabuf_global: &ZwpLinuxDmabufV1,
    qh: &QueueHandle<App>,
    data: (u32, usize),
) -> Result<Buf, String> {
    let bo = alloc
        .create_buffer_with_flags(w, h, Fourcc::Xrgb8888, mods, GbmBufferFlags::RENDERING)
        .map_err(|e| format!("GBM buffer {w}x{h}: {e}"))?;
    let dmabuf = bo.export().map_err(|e| format!("dmabuf export: {e:?}"))?;
    let image = gpu
        .display
        .create_image_from_dmabuf(&dmabuf)
        .map_err(|e| format!("EGL import: {e}"))?;
    let gl = &gpu.gl;
    let (mut rb, mut fbo) = (0, 0);
    // SAFETY: GL is current; the image is a valid EGLImage of ours.
    unsafe {
        gl.GenRenderbuffers(1, &mut rb);
        gl.BindRenderbuffer(ffi::RENDERBUFFER, rb);
        gl.EGLImageTargetRenderbufferStorageOES(ffi::RENDERBUFFER, image);
        gl.GenFramebuffers(1, &mut fbo);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
        gl.FramebufferRenderbuffer(
            ffi::FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::RENDERBUFFER,
            rb,
        );
        let st = gl.CheckFramebufferStatus(ffi::FRAMEBUFFER);
        if st != ffi::FRAMEBUFFER_COMPLETE {
            gl.DeleteFramebuffers(1, &fbo);
            gl.DeleteRenderbuffers(1, &rb);
            return Err(format!("dmabuf framebuffer incomplete (0x{st:x})"));
        }
    }
    let params = dmabuf_global.create_params(qh, ());
    let modifier = u64::from(dmabuf.format().modifier);
    for (i, (fd, (off, stride))) in dmabuf
        .handles()
        .zip(dmabuf.offsets().zip(dmabuf.strides()))
        .enumerate()
    {
        params.add(
            fd,
            i as u32,
            off,
            stride,
            (modifier >> 32) as u32,
            modifier as u32,
        );
    }
    let wl = params.create_immed(
        w as i32,
        h as i32,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        data,
    );
    params.destroy();
    Ok(Buf {
        _bo: bo,
        _dmabuf: dmabuf,
        image,
        rb,
        fbo,
        wl,
        busy: false,
    })
}

fn free_buf(gpu: &Gpu, b: Buf) {
    // SAFETY: GL is current; our objects; the image belongs to this display.
    unsafe {
        gpu.gl.DeleteFramebuffers(1, &b.fbo);
        gpu.gl.DeleteRenderbuffers(1, &b.rb);
        egl_ffi::DestroyImageKHR(**gpu.display.get_display_handle(), b.image);
    }
    b.wl.destroy();
}

/// The public control socket (`reload`, `status`, `param`, `capture`). A
/// live one is left alone; a stale one is replaced.
fn bind_socket(path: &std::path::Path) -> std::io::Result<UnixListener> {
    if UnixStream::connect(path).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "another engine serves this display",
        ));
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Subscribes to the compositor's events for `background_visible`
/// (Caelum only). Only when running without the shell: the shell is
/// subscribed already and forwards it, so the engine does not wake for
/// every window event.
fn watch_background(display: &str) -> Option<UnixStream> {
    let path = caelum_config::paths::ipc_socket_for(display);
    let mut s = UnixStream::connect(path).ok()?;
    let sub = caelum_ipc::Request::Subscribe {
        client: "caelum-wallpaper".into(),
        version: caelum_ipc::PROTOCOL_VERSION,
    };
    let mut line = serde_json::to_vec(&sub).ok()?;
    line.push(b'\n');
    s.write_all(&line).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(s)
}

/// Renders the reloaded package in a child process at the output's size
/// (`check`): compile errors, hangs and faults stay in the child.
fn trial(config: &Config, device: &str, size: [u32; 2]) -> Result<(), String> {
    // This very binary, even when an update has replaced the file since the
    // engine started (the trial must match the renderer it guards).
    let mut cmd = std::process::Command::new("/proc/self/exe");
    cmd.arg0("caelum-wallpaper")
        .arg("check")
        .arg(&config.package)
        .arg("--json")
        .arg("--device")
        .arg(device)
        .arg("--size")
        .arg(format!("{}x{}", size[0], size[1]));
    for (k, v) in &config.params {
        cmd.arg("--param").arg(format!("{k}={v}"));
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("trial: {e}"))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let mut out = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_string(&mut out);
                }
                let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or(json!({}));
                if st.success() {
                    return Ok(());
                }
                if st.code() == Some(3) {
                    return Err("the trial frame hung or faulted the GPU".into());
                }
                let diags: Vec<String> = v["diagnostics"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| serde_json::from_value::<TrialDiag>(d.clone()).ok())
                    .map(|d| d.to_string())
                    .collect();
                return Err(if diags.is_empty() {
                    format!("trial failed ({st})")
                } else {
                    diags.join("\n")
                });
            }
            Ok(None) if std::time::Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the trial did not finish in 20 s".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("trial: {e}")),
        }
    }
}

#[derive(serde::Deserialize)]
struct TrialDiag {
    severity: String,
    file: Option<String>,
    line: Option<u32>,
    message: String,
}

impl std::fmt::Display for TrialDiag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.file, self.line) {
            (Some(file), Some(l)) => write!(f, "{file}:{l}: {}: {}", self.severity, self.message),
            (Some(file), None) => write!(f, "{file}: {}: {}", self.severity, self.message),
            _ => write!(f, "{}: {}", self.severity, self.message),
        }
    }
}

// ----- Wayland handlers: record, never render. -----

impl Dispatch<WlRegistry, ()> for App {
    fn event(
        app: &mut App,
        reg: &WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<App>,
    ) {
        match ev {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => app.compositor = Some(reg.bind(name, version.min(5), qh, ())),
                "zwlr_layer_shell_v1" => {
                    app.layer_shell = Some(reg.bind(name, version.min(4), qh, ()))
                }
                "zwp_linux_dmabuf_v1" => app.dmabuf = Some(reg.bind(name, version.min(4), qh, ())),
                "wp_viewporter" => app.viewporter = Some(reg.bind(name, 1, qh, ())),
                "wp_presentation" => {
                    app.presentation = Some(reg.bind(name, version.min(2), qh, ()))
                }
                "wp_commit_timing_manager_v1" => app.timing = Some(reg.bind(name, 1, qh, ())),
                "wl_output" => {
                    let wl: WlOutput = reg.bind(name, version.min(4), qh, name);
                    app.outputs.push(Out {
                        global: name,
                        wl,
                        name: String::new(),
                        scale: 1,
                        refresh_mhz: 0,
                        done: false,
                    });
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = app.outputs.iter().position(|o| o.global == name) {
                    let o = app.outputs.remove(i);
                    for s in app.surfs.iter_mut().filter(|s| s.output == o.wl) {
                        s.dead = true;
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for App {
    fn event(
        app: &mut App,
        _: &WlOutput,
        ev: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let Some(o) = app.outputs.iter_mut().find(|o| o.global == *global) else {
            return;
        };
        match ev {
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Scale { factor } => o.scale = factor,
            wl_output::Event::Mode { flags, refresh, .. } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    o.refresh_mhz = refresh;
                }
            }
            wl_output::Event::Done => o.done = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for App {
    fn event(
        app: &mut App,
        l: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                l.ack_configure(serial);
                if let Some(s) = app.surf(*id) {
                    if (width, height) != s.size && width > 0 && height > 0 {
                        s.size = (width, height);
                        s.resized = true;
                    }
                    s.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(s) = app.surf(*id) {
                    s.dead = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, u32> for App {
    fn event(
        app: &mut App,
        _: &WlCallback,
        ev: wl_callback::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_callback::Event::Done { .. } = ev
            && let Some(s) = app.surf(*id)
        {
            s.painted = true;
        }
    }
}

impl Dispatch<WlBuffer, (u32, usize)> for App {
    fn event(
        app: &mut App,
        _: &WlBuffer,
        ev: wl_buffer::Event,
        d: &(u32, usize),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_buffer::Event::Release = ev
            && let Some(s) = app.surf(d.0)
            && let Some(b) = s.bufs.get_mut(d.1)
        {
            b.busy = false;
        }
    }
}

impl Dispatch<WpPresentation, ()> for App {
    fn event(
        app: &mut App,
        _: &WpPresentation,
        ev: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = ev {
            app.clock = clk_id as libc::clockid_t;
        }
    }
}

impl Dispatch<WpPresentationFeedback, u32> for App {
    fn event(
        app: &mut App,
        _: &WpPresentationFeedback,
        ev: wp_presentation_feedback::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_presentation_feedback::Event::Presented {
            tv_sec_hi,
            tv_sec_lo,
            tv_nsec,
            refresh,
            ..
        } = ev
            && let Some(s) = app.surf(*id)
        {
            let sec = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
            s.presented = Some(i128::from(sec) * 1_000_000_000 + i128::from(tv_nsec));
            if refresh > 0 {
                s.refresh_ns = i128::from(refresh);
            }
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for App {
    fn event(
        app: &mut App,
        _: &ZwpLinuxDmabufV1,
        ev: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = ev
            && format == Fourcc::Xrgb8888 as u32
        {
            app.v3_mods
                .push((u64::from(modifier_hi) << 32) | u64::from(modifier_lo));
        }
    }
}

fn dev_t(bytes: &[u8]) -> Option<u64> {
    let a: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some(u64::from_ne_bytes(a))
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for App {
    fn event(
        app: &mut App,
        _: &ZwpLinuxDmabufFeedbackV1,
        ev: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event as E;
        let fb = &mut app.feedback;
        match ev {
            E::FormatTable { fd, size } => {
                fb.table = read_table(fd.as_fd(), size as usize);
            }
            E::MainDevice { device } => fb.main = dev_t(&device),
            E::TrancheTargetDevice { device } => fb.tranche_dev = dev_t(&device),
            E::TrancheFormats { indices } => {
                fb.tranche = indices
                    .chunks_exact(2)
                    .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                    .collect();
            }
            E::TrancheDone => {
                if fb.tranche_dev.is_none() || fb.tranche_dev == fb.main {
                    for &i in &fb.tranche {
                        if let Some(&(f, m)) = fb.table.get(usize::from(i))
                            && f == Fourcc::Xrgb8888 as u32
                            && !fb.mods.contains(&m)
                        {
                            fb.mods.push(m);
                        }
                    }
                }
                fb.tranche.clear();
            }
            E::Done => fb.done = true,
            _ => {}
        }
    }
}

/// The format table: 16-byte entries of (format u32, pad u32, modifier
/// u64).
fn read_table(fd: BorrowedFd<'_>, size: usize) -> Vec<(u32, u64)> {
    if size == 0 {
        return Vec::new();
    }
    // SAFETY: a read-only private mapping of the compositor's table, of
    // the size it announced; unmapped before return.
    unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd.as_raw_fd(),
            0,
        );
        if p == libc::MAP_FAILED {
            return Vec::new();
        }
        let bytes = std::slice::from_raw_parts(p as *const u8, size);
        let v = bytes
            .chunks_exact(16)
            .map(|c| {
                (
                    u32::from_ne_bytes(c[0..4].try_into().expect("4 bytes")),
                    u64::from_ne_bytes(c[8..16].try_into().expect("8 bytes")),
                )
            })
            .collect();
        libc::munmap(p, size);
        v
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for App {
    fn event(
        _: &mut App,
        _: &ZwpLinuxBufferParamsV1,
        _: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<WlSurface, u32> for App {
    fn event(
        _: &mut App,
        _: &WlSurface,
        _: wayland_client::protocol::wl_surface::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlRegion);
delegate_noop!(App: ignore ZwlrLayerShellV1);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpCommitTimingManagerV1);
delegate_noop!(App: ignore WpCommitTimerV1);

/// The live engine's public socket path for this display.
pub fn socket_path() -> PathBuf {
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    caelum_config::paths::runtime_dir().join(format!("caelum-wallpaper-{display}.sock"))
}

/// Sends one request to the running engine; its JSON answer.
pub fn ask(req: serde_json::Value) -> Result<serde_json::Value, String> {
    let path = socket_path();
    let mut s = UnixStream::connect(&path)
        .map_err(|e| format!("no running engine at {}: {e}", path.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut line = req.to_string();
    line.push('\n');
    s.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut r = BufReader::new(s);
    let mut out = String::new();
    r.read_line(&mut out).map_err(|e| e.to_string())?;
    serde_json::from_str(out.trim()).map_err(|e| format!("engine answer: {e}"))
}

/// The package's manifest path, for messages.
pub fn manifest_of(p: &Package) -> PathBuf {
    p.dir.join(pkg::MANIFEST)
}
