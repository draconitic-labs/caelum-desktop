//! A solid-colour layer-shell surface for nested tests (a stand-in panel
//! or desktop).
//!
//! ```text
//! WAYLAND_DISPLAY=… layer LAYER ANCHOR WIDTH HEIGHT RRGGBB [on_demand] [SECONDS]
//!   LAYER: background | bottom | top | overlay
//!   ANCHOR: top | bottom | all | bottomleft   (0 for WIDTH/HEIGHT: stretch)
//!   LAYER_NAMESPACE in the environment: the namespace (else caelum-test)
//!   LAYER_LINGER=SECS: at the end destroy the surface and stay connected
//!     that long (a shell closing a popup) instead of exiting with it
//!   LAYER_MARGIN=T,R,B,L: the margins
//!   LAYER_EXCLUSIVE=N: the exclusive zone (a panel reserving N px)
//!   LAYER_MOVE=SECS:BOTTOM: after SECS, replace the surface by one with
//!     the same namespace and the bottom margin BOTTOM, in one flush (the
//!     shell moving a notification popup)
//!   LAYER_RECOLOR=SECS:RRGGBB: after SECS, repaint in RRGGBB (a theme
//!     change reaching a panel or the desktop)
//!   LAYER_FPS=N: repaint N times a second in changing colours (a live
//!     wallpaper), whether or not frame callbacks come
//!   LAYER_DMABUF=NODE: those frames are three dmabufs made on the render
//!     node NODE and shown in turn, as a GPU wallpaper's
//!   LAYER_HOLD=SOCKET: they stop while the compositor (its IPC socket)
//!     says the wallpaper is covered, as Deskloop's do
//!   LAYER_OPAQUE=1: XRGB pixels, so the surface hides what is below it
//!     (an opaque panel or a fullscreen overlay covering the wallpaper)
//!   LAYER_SLIDE=LOCATION:OFFSET: a slide (`org_kde_kwin_slide`) from
//!     LOCATION (left, top, right, bottom) with OFFSET, committed before
//!     the first buffer (a Plasma popup)
//! ```

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::client::globals::{GlobalList, registry_queue_init};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_buffer, wl_output, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle, delegate_noop};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    registry_handlers,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_plasma::slide::client::{org_kde_kwin_slide, org_kde_kwin_slide_manager};

struct App {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: LayerSurface,
    size: (u32, u32),
    argb: u32,
    closed: bool,
    /// `LAYER_DMABUF`: the global, the render node and its three buffers.
    dmabuf: Option<(ZwpLinuxDmabufV1, String)>,
    /// The buffers and the size they were made at.
    ring: (Vec<wl_buffer::WlBuffer>, (u32, u32)),
    turn: usize,
    qh: QueueHandle<App>,
}

fn format() -> wl_shm::Format {
    if std::env::var_os("LAYER_OPAQUE").is_some() {
        wl_shm::Format::Xrgb8888
    } else {
        wl_shm::Format::Argb8888
    }
}

impl App {
    /// The next of the three dmabufs, made at the first use.
    fn draw_dmabuf(&mut self, dm: &ZwpLinuxDmabufV1, node: &str) -> Result<(), String> {
        use smithay::backend::allocator::dmabuf::AsDmabuf;
        use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
        use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
        let (w, h) = self.size;
        if self.ring.0.is_empty() || self.ring.1 != (w, h) {
            for old in self.ring.0.drain(..) {
                old.destroy();
            }
            self.ring.1 = (w, h);
            let file = std::fs::File::options().read(true).write(true).open(node);
            let fd = std::os::fd::OwnedFd::from(file.map_err(|e| format!("{node}: {e}"))?);
            let gbm =
                GbmDevice::new(smithay::utils::DeviceFd::from(fd)).map_err(|e| e.to_string())?;
            let mut alloc = GbmAllocator::new(gbm, GbmBufferFlags::LINEAR);
            for i in 0..3u32 {
                let bo = alloc
                    .create_buffer(w, h, Fourcc::Xrgb8888, &[Modifier::Linear])
                    .map_err(|e| e.to_string())?;
                let buf = bo.export().map_err(|e| e.to_string())?;
                let (fd, stride) = (buf.handles().next(), buf.strides().next());
                let (fd, stride) = fd.zip(stride).ok_or("no plane")?;
                let argb = self.argb.wrapping_add(i * 0x0010_0800);
                fill(fd, stride as usize * h as usize, argb)?;
                let params = dm.create_params(&self.qh, ());
                params.add(fd, 0, 0, stride, 0, 0);
                let flags = zwp_linux_buffer_params_v1::Flags::empty();
                let code = Fourcc::Xrgb8888 as u32;
                self.ring.0.push(params.create_immed(
                    w as i32,
                    h as i32,
                    code,
                    flags,
                    &self.qh,
                    (),
                ));
            }
        }
        self.turn = (self.turn + 1) % 3;
        let surface = self.layer.wl_surface();
        surface.attach(Some(&self.ring.0[self.turn]), 0, 0);
        surface.damage_buffer(0, 0, w as i32, h as i32);
        self.layer.commit();
        Ok(())
    }

    fn draw(&mut self) {
        if let Some((dm, node)) = self.dmabuf.clone() {
            if let Err(e) = self.draw_dmabuf(&dm, &node) {
                eprintln!("layer: dmabuf: {e}");
                self.closed = true;
            }
            return;
        }
        let (w, h) = self.size;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, format())
        else {
            return;
        };
        for px in canvas.chunks_exact_mut(4) {
            px.copy_from_slice(&self.argb.to_le_bytes());
        }
        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            self.layer.commit();
        }
    }
}

/// Fills the first `len` bytes of a linear buffer with one colour.
fn fill(fd: std::os::fd::BorrowedFd<'_>, len: usize, argb: u32) -> Result<(), String> {
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: a shared mapping of `len` bytes of the buffer, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            prot,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(format!("mmap: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: the mapping is `len` bytes long, page-aligned and ours alone.
    unsafe {
        std::slice::from_raw_parts_mut(map.cast::<u32>(), len / 4).fill(argb);
        libc::munmap(map, len);
    }
    Ok(())
}

/// Follows `background_visible` on the compositor's IPC socket: whether
/// the wallpaper is covered.
fn follow_covered(socket: String) -> Arc<AtomicBool> {
    let covered = Arc::new(AtomicBool::new(false));
    let set = covered.clone();
    std::thread::spawn(move || {
        let Ok(mut s) = std::os::unix::net::UnixStream::connect(&socket) else {
            return eprintln!("layer: no compositor at {socket}");
        };
        let hello = caelum_ipc::Request::Subscribe {
            client: "layer".into(),
            version: caelum_ipc::PROTOCOL_VERSION,
        };
        let _ = writeln!(s, "{}", serde_json::to_string(&hello).unwrap());
        for line in BufReader::new(s).lines().map_while(Result::ok) {
            if let Ok(caelum_ipc::Event::BackgroundVisible { visible, .. }) =
                serde_json::from_str(&line)
            {
                set.store(!visible, Ordering::Relaxed);
            }
        }
    });
    covered
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        c: LayerSurfaceConfigure,
        _: u32,
    ) {
        if c.new_size.0 > 0 && c.new_size.1 > 0 {
            self.size = c.new_size;
        }
        self.draw();
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_layer!(App);
delegate_registry!(App);
delegate_noop!(App: org_kde_kwin_slide_manager::OrgKdeKwinSlideManager);
delegate_noop!(App: org_kde_kwin_slide::OrgKdeKwinSlide);
delegate_noop!(App: ignore ZwpLinuxDmabufV1);
delegate_noop!(App: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(App: ignore wl_buffer::WlBuffer);

/// A slide on `surface` as `LAYER_SLIDE` gives it (`LOCATION:OFFSET`).
fn slide(
    globals: &GlobalList,
    qh: &QueueHandle<App>,
    surface: &wl_surface::WlSurface,
    spec: &str,
) -> Result<org_kde_kwin_slide::OrgKdeKwinSlide, String> {
    use org_kde_kwin_slide::Location;
    let bad = || format!("LAYER_SLIDE={spec}: want LOCATION:OFFSET");
    let (location, offset) = spec.split_once(':').ok_or_else(bad)?;
    let location = match location {
        "left" => Location::Left,
        "top" => Location::Top,
        "right" => Location::Right,
        "bottom" => Location::Bottom,
        _ => return Err(bad()),
    };
    let offset: i32 = offset.parse().map_err(|_| bad())?;
    let manager: org_kde_kwin_slide_manager::OrgKdeKwinSlideManager =
        globals.bind(qh, 1..=1, ()).map_err(|e| e.to_string())?;
    let slide = manager.create(surface, qh, ());
    slide.set_location(location.into());
    slide.set_offset(offset);
    slide.commit();
    Ok(slide)
}

fn run() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: layer LAYER ANCHOR WIDTH HEIGHT RRGGBB [on_demand] [SECONDS]";
    if a.len() < 5 {
        return Err(usage.into());
    }
    let layer = match a[0].as_str() {
        "background" => Layer::Background,
        "bottom" => Layer::Bottom,
        "top" => Layer::Top,
        "overlay" => Layer::Overlay,
        _ => return Err(usage.into()),
    };
    let anchor = match a[1].as_str() {
        "top" => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
        "bottom" => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
        "all" => Anchor::all(),
        "bottomleft" => Anchor::BOTTOM | Anchor::LEFT,
        "bottomright" => Anchor::BOTTOM | Anchor::RIGHT,
        _ => return Err(usage.into()),
    };
    let w: u32 = a[2].parse().map_err(|_| usage)?;
    let h: u32 = a[3].parse().map_err(|_| usage)?;
    let rgb = u32::from_str_radix(&a[4], 16).map_err(|_| usage)?;
    let on_demand = a.iter().any(|s| s == "on_demand");
    let secs: u64 = a
        .last()
        .and_then(|s| s.parse().ok())
        .filter(|_| a.len() > 5)
        .unwrap_or(30);

    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let shell = LayerShell::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let surface = compositor.create_surface(&qh);
    let namespace = std::env::var("LAYER_NAMESPACE").unwrap_or_else(|_| "caelum-test".into());
    let margins: Vec<i32> = std::env::var("LAYER_MARGIN")
        .ok()
        .map(|m| m.split(',').filter_map(|v| v.trim().parse().ok()).collect())
        .unwrap_or_default();
    let exclusive: Option<i32> = std::env::var("LAYER_EXCLUSIVE")
        .ok()
        .and_then(|v| v.trim().parse().ok());
    let make = |surface, bottom: Option<i32>| {
        let ls = shell.create_layer_surface(&qh, surface, layer, Some(namespace.clone()), None);
        ls.set_anchor(anchor);
        ls.set_size(w, h);
        if let [t, r, b, l] = margins[..] {
            ls.set_margin(t, r, bottom.unwrap_or(b), l);
        }
        if let Some(zone) = exclusive {
            ls.set_exclusive_zone(zone);
        }
        ls.set_keyboard_interactivity(if on_demand {
            KeyboardInteractivity::OnDemand
        } else {
            KeyboardInteractivity::None
        });
        ls
    };
    let ls = make(surface, None);
    // Held to the end; its state is the surface's from the next commit.
    let _slide = match std::env::var("LAYER_SLIDE") {
        Ok(spec) => Some(slide(&globals, &qh, ls.wl_surface(), &spec)?),
        Err(_) => None,
    };
    ls.commit();
    let mut moving: Option<(Instant, i32)> = std::env::var("LAYER_MOVE").ok().and_then(|m| {
        let (secs, bottom) = m.split_once(':')?;
        let at = Instant::now() + Duration::from_secs_f64(secs.parse().ok()?);
        Some((at, bottom.parse().ok()?))
    });
    let mut recolor: Option<(Instant, u32)> = std::env::var("LAYER_RECOLOR").ok().and_then(|m| {
        let (secs, rgb) = m.split_once(':')?;
        let at = Instant::now() + Duration::from_secs_f64(secs.parse().ok()?);
        Some((at, u32::from_str_radix(rgb, 16).ok()?))
    });
    let period = std::env::var("LAYER_FPS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map(|fps: f64| Duration::from_secs_f64(1.0 / fps));
    let mut next = Instant::now();
    let pool = SlotPool::new(4096 * 4, &shm).map_err(|e| e.to_string())?;
    let mut app = App {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer: ls,
        size: (w.max(1), h.max(1)),
        argb: 0xff00_0000 | rgb,
        closed: false,
        dmabuf: match std::env::var("LAYER_DMABUF") {
            Ok(node) => Some((
                globals.bind(&qh, 3..=3, ()).map_err(|e| e.to_string())?,
                node,
            )),
            Err(_) => None,
        },
        ring: Default::default(),
        turn: 0,
        qh: qh.clone(),
    };
    let covered = std::env::var("LAYER_HOLD").ok().map(follow_covered);
    let end = Instant::now() + Duration::from_secs(secs);
    while !app.closed && Instant::now() < end {
        if let Some((at, bottom)) = moving
            && Instant::now() >= at
        {
            moving = None;
            // The new one first, then the old one goes, then the new one's
            // first commit: one flush.
            let ls = make(compositor.create_surface(&qh), Some(bottom));
            drop(std::mem::replace(&mut app.layer, ls));
            app.layer.commit();
        }
        if let Some((at, rgb)) = recolor
            && Instant::now() >= at
        {
            recolor = None;
            app.argb = 0xff00_0000 | rgb;
            app.draw();
        }
        let mut wait = 100;
        let held = covered.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
        if let Some(period) = period.filter(|_| !held) {
            let now = Instant::now();
            if now >= next {
                next = (next + period).max(now);
                app.argb = app.argb.wrapping_add(0x0001_0101) | 0xff00_0000;
                app.draw();
            }
            wait = next.saturating_duration_since(now).as_millis() as i32;
        }
        queue.flush().map_err(|e| e.to_string())?;
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut pfd = [libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: one valid pollfd for the duration of the call.
            if unsafe { libc::poll(pfd.as_mut_ptr(), 1, wait) } > 0 {
                let _ = guard.read();
            }
        }
        queue
            .dispatch_pending(&mut app)
            .map_err(|e| e.to_string())?;
    }
    if let Some(linger) = std::env::var("LAYER_LINGER")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
    {
        // Dropping it destroys the layer surface, then the wl_surface.
        drop(app);
        queue.flush().map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_secs_f64(linger));
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("layer: {e}");
            ExitCode::FAILURE
        }
    }
}
