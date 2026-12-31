//! A Wayland drag-and-drop test client for the Xwayland DnD tests: a solid
//! layer surface in a bottom corner of the (single) output.
//!
//! ```text
//! WAYLAND_DISPLAY=… wldnd source TEXT [SECONDS]   bottom right; drags TEXT
//!                                                  out on a left press
//! WAYLAND_DISPLAY=… wldnd target [SECONDS]        bottom left; takes one drop
//! WAYLAND_DISPLAY=… wldnd early [SECONDS]         the target, but as Chrome does:
//!                                                  receives every known type at
//!                                                  enter, finishes at the drop
//! ```
//!
//! Prints `at X Y W H` (global layout position) once configured, then as
//! they happen: `enter MIME…`, `drop MIME: TEXT`, `early MIME: TEXT`,
//! `accepted MIME`, `send MIME`, `finished`, `cancelled`. Offers and accepts
//! `text/uri-list`, `text/plain;charset=utf-8` and `text/plain`, in that
//! order of preference. Exits after a drop, `finished` or `cancelled`.

use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{DataSourceHandler, DragSource};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device::WlDataDevice;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction;
use smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_data_device, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, registry_handlers,
};

const MIMES: [&str; 3] = ["text/uri-list", "text/plain;charset=utf-8", "text/plain"];
const SIZE: (u32, u32) = (200, 150);

struct App {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    shm: Shm,
    pool: SlotPool,
    ddm: DataDeviceManagerState,
    device: Option<DataDevice>,
    pointer: Option<wl_pointer::WlPointer>,
    layer: LayerSurface,
    /// `Some(text)`: the source; `None`: the target.
    text: Option<String>,
    drag: Option<DragSource>,
    /// `early`: the readers of the receives asked for at enter.
    early: Option<Vec<std::thread::JoinHandle<()>>>,
    printed_at: bool,
    done: bool,
}

impl App {
    fn draw(&mut self) {
        let (w, h) = SIZE;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let argb: u32 = if self.text.is_some() {
            0xff20_60c0
        } else {
            0xff30_a050
        };
        for px in canvas.chunks_exact_mut(4) {
            px.copy_from_slice(&argb.to_le_bytes());
        }
        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            self.layer.commit();
        }
    }

    fn print_at(&mut self) {
        if self.printed_at {
            return;
        }
        let Some((ow, oh)) = self
            .outputs
            .outputs()
            .next()
            .and_then(|o| self.outputs.info(&o))
            .and_then(|i| i.logical_size)
        else {
            return;
        };
        let (w, h) = (SIZE.0 as i32, SIZE.1 as i32);
        let x = if self.text.is_some() { ow - w } else { 0 };
        println!("at {x} {} {w} {h}", oh - h);
        self.printed_at = true;
    }
}

impl DataDeviceHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        device: &WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
        let Some(offer) = self.device_offer(device) else {
            return;
        };
        let mimes = offer.with_mime_types(|m| m.to_vec());
        println!("enter {}", mimes.join(" "));
        let pick = MIMES.iter().find(|m| mimes.iter().any(|o| o == *m));
        offer.accept_mime_type(offer.serial, pick.map(|m| m.to_string()));
        offer.set_actions(DndAction::Copy, DndAction::Copy);
        if let Some(readers) = self.early.as_mut().filter(|r| r.is_empty()) {
            for mime in MIMES.iter().filter(|m| mimes.iter().any(|o| o == *m)) {
                let Ok(mut pipe) = offer.receive(mime.to_string()) else {
                    println!("early {mime}: receive failed");
                    continue;
                };
                readers.push(std::thread::spawn(move || {
                    let mut data = Vec::new();
                    let _ = pipe.read_to_end(&mut data);
                    println!("early {mime}: {}", String::from_utf8_lossy(&data));
                }));
            }
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, conn: &Connection, _: &QueueHandle<Self>, device: &WlDataDevice) {
        let Some(offer) = self.device_offer(device) else {
            return;
        };
        if let Some(readers) = self.early.take() {
            offer.finish();
            offer.destroy();
            let _ = conn.flush();
            for r in readers {
                let _ = r.join();
            }
            self.done = true;
            return;
        }
        let mimes = offer.with_mime_types(|m| m.to_vec());
        let Some(mime) = MIMES.iter().find(|m| mimes.iter().any(|o| o == *m)) else {
            println!("drop: no known type");
            self.done = true;
            return;
        };
        let Ok(mut pipe) = offer.receive(mime.to_string()) else {
            println!("drop: receive failed");
            self.done = true;
            return;
        };
        let _ = conn.flush();
        let mut data = Vec::new();
        let _ = pipe.read_to_end(&mut data);
        println!("drop {mime}: {}", String::from_utf8_lossy(&data));
        offer.finish();
        offer.destroy();
        let _ = conn.flush();
        self.done = true;
    }
}

impl App {
    fn device_offer(&self, device: &WlDataDevice) -> Option<DragOffer> {
        self.device
            .as_ref()
            .filter(|d| d.inner() == device)
            .and_then(|d| d.data().drag_offer())
    }
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for App {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        mime: Option<String>,
    ) {
        println!("accepted {}", mime.unwrap_or_else(|| "-".into()));
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        mime: String,
        mut fd: WritePipe,
    ) {
        println!("send {mime}");
        if let Some(text) = &self.text {
            let _ = fd.write_all(text.as_bytes());
        }
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {
        println!("cancelled");
        self.done = true;
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {
        println!("finished");
        self.done = true;
    }

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for e in events {
            if let PointerEventKind::Press {
                button: 0x110,
                serial,
                ..
            } = e.kind
                && self.drag.is_none()
                && let (Some(_), Some(device)) = (&self.text, &self.device)
            {
                let source = self
                    .ddm
                    .create_drag_and_drop_source(qh, MIMES, DndAction::Copy);
                source.start_drag(device, self.layer.wl_surface(), None, serial);
                self.drag = Some(source);
            }
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.device.is_none() {
            self.device = Some(self.ddm.get_data_device(qh, &seat));
        }
    }
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seats.get_pointer(qh, &seat).ok();
        }
        if self.device.is_none() {
            self.device = Some(self.ddm.get_data_device(qh, &seat));
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        _: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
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
        self.done = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        self.draw();
        self.print_at();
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
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_pointer!(App);
delegate_layer!(App);
delegate_data_device!(App);
delegate_registry!(App);

fn run() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: wldnd source TEXT [SECONDS] | wldnd target|early [SECONDS]";
    let (text, rest) = match a.first().map(String::as_str) {
        Some("source") => (Some(a.get(1).ok_or(usage)?.clone()), &a[2..]),
        Some("target" | "early") => (None, &a[1..]),
        _ => return Err(usage.into()),
    };
    let early = (a[0] == "early").then(Vec::new);
    let secs: u64 = rest.first().and_then(|s| s.parse().ok()).unwrap_or(20);

    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let shell = LayerShell::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let ddm = DataDeviceManagerState::bind(&globals, &qh).map_err(|e| e.to_string())?;
    let surface = compositor.create_surface(&qh);
    let ls = shell.create_layer_surface(&qh, surface, Layer::Top, Some("wldnd"), None);
    let side = if text.is_some() {
        Anchor::RIGHT
    } else {
        Anchor::LEFT
    };
    ls.set_anchor(Anchor::BOTTOM | side);
    ls.set_size(SIZE.0, SIZE.1);
    ls.set_keyboard_interactivity(KeyboardInteractivity::None);
    ls.commit();
    let pool = SlotPool::new((SIZE.0 * SIZE.1 * 4) as usize, &shm).map_err(|e| e.to_string())?;
    let mut app = App {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        shm,
        pool,
        ddm,
        device: None,
        pointer: None,
        layer: ls,
        text,
        drag: None,
        early,
        printed_at: false,
        done: false,
    };
    let end = Instant::now() + Duration::from_secs(secs);
    while !app.done && Instant::now() < end {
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
        app.print_at();
    }
    if !app.done {
        println!("timeout");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wldnd: {e}");
            ExitCode::FAILURE
        }
    }
}
