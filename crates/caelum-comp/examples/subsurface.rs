//! A toplevel with subsurfaces past its edges, for the corner clipping
//! test: KWin cuts every surface of a window with a rounded frame to that
//! frame, so the parts past it must not show.
//!
//! ```text
//! WAYLAND_DISPLAY=… subsurface [SECONDS]
//! ```
//!
//! The window is 300×200 (its window geometry), grey (#808080), asks for
//! server-side decorations and has three subsurfaces, placed relative to
//! it:
//!
//! - red (#ff0000) 120×60 at (240, 40): 60 px past the right edge;
//! - blue (#0000ff) 80×80 at (-40, 150): across the bottom-left corner;
//! - green (#00ff00) 50×50 at (400, 50): wholly outside.
//!
//! Prints `configured W H` once the first configure is answered.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{wl_output, wl_shm, wl_surface};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::{XdgShell, XdgSurface};
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use smithay_client_toolkit::{
    delegate_compositor, delegate_output, delegate_registry, delegate_shm,
    delegate_subcompositor, delegate_xdg_shell, delegate_xdg_window, registry_handlers,
};

const SIZE: (i32, i32) = (300, 200);
/// A subsurface: position, size and colour.
type Sub = ((i32, i32), (i32, i32), u32);
const SUBS: [Sub; 3] = [
    ((240, 40), (120, 60), 0xff0000),
    ((-40, 150), (80, 80), 0x0000ff),
    ((400, 50), (50, 50), 0x00ff00),
];

struct App {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    subs: Vec<wl_surface::WlSurface>,
    configured: bool,
    closed: bool,
}

impl App {
    /// Fills `surface` with `rgb` at `size` and commits it.
    fn fill(&mut self, surface: &wl_surface::WlSurface, size: (i32, i32), rgb: u32) {
        let (w, h) = size;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        for px in canvas.chunks_exact_mut(4) {
            px.copy_from_slice(&(0xff00_0000 | rgb).to_le_bytes());
        }
        surface.damage_buffer(0, 0, w, h);
        if buffer.attach_to(surface).is_ok() {
            surface.commit();
        }
    }

    fn draw(&mut self) {
        // Subsurfaces are synchronized: their state lands with the parent's
        // next commit.
        for (s, (_, size, rgb)) in self.subs.clone().iter().zip(SUBS) {
            self.fill(s, size, rgb);
        }
        // Without a window geometry the window would be the bounds of the
        // whole tree, subsurfaces included (xdg-shell).
        self.window.xdg_surface().set_window_geometry(0, 0, SIZE.0, SIZE.1);
        let main = self.window.wl_surface().clone();
        self.fill(&main, SIZE, 0x808080);
    }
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

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.closed = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        _: WindowConfigure,
        _: u32,
    ) {
        // A fixed size whatever is asked: the test reads known pixels.
        self.draw();
        if !self.configured {
            self.configured = true;
            println!("configured {} {}", SIZE.0, SIZE.1);
        }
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
delegate_subcompositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);

fn run() -> Result<(), String> {
    let secs: u64 = match std::env::args().nth(1) {
        Some(s) => s.parse().map_err(|_| "usage: subsurface [SECONDS]")?,
        None => 30,
    };
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let subcompositor = SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)
        .map_err(|e| e.to_string())?;
    let shell = XdgShell::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let surface = compositor.create_surface(&qh);
    let window = shell.create_window(surface.clone(), WindowDecorations::RequestServer, &qh);
    window.set_title("subsurface");
    window.set_app_id("caelum-subsurface");
    window.set_min_size(Some((SIZE.0 as u32, SIZE.1 as u32)));
    window.set_max_size(Some((SIZE.0 as u32, SIZE.1 as u32)));
    let subs = SUBS
        .iter()
        .map(|&((x, y), _, _)| {
            let (sub, s) = subcompositor.create_subsurface(surface.clone(), &qh);
            sub.set_position(x, y);
            s
        })
        .collect();
    window.commit();
    let pool = SlotPool::new(4 * 400 * 300, &shm).map_err(|e| e.to_string())?;
    let mut app = App {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        shm,
        pool,
        window,
        subs,
        configured: false,
        closed: false,
    };
    let end = Instant::now() + Duration::from_secs(secs);
    while !app.closed && Instant::now() < end {
        queue.flush().map_err(|e| e.to_string())?;
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut pfd = [libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: one valid pollfd for the duration of the call.
            if unsafe { libc::poll(pfd.as_mut_ptr(), 1, 100) } > 0 {
                let _ = guard.read();
            }
        }
        queue
            .dispatch_pending(&mut app)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("subsurface: {e}");
            ExitCode::FAILURE
        }
    }
}
