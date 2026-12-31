//! Wayland windows, menus and the clipboard in a private headless
//! compositor: what an app is told when something changes around it.
//!
//! Each client keeps a log of the events it got, one word or two per event
//! (`enter back`, `key-enter menu`), and the tests wait for lines of it.

mod common;

use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::{Session, input};
use serde_json::json;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_v1,
};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1, xdg_wm_dialog_v1};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const BTN_LEFT: u32 = 272;

/// What a client heard.
#[derive(Default)]
struct App {
    log: Vec<String>,
    /// The serial of the last button press.
    press: u32,
    /// The size its last toplevel configure asked for.
    size: (i32, i32),
    /// Where its last menu is, in its window, and its size.
    menu: [i32; 4],
    offer: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    /// The last activation token it was given.
    token: String,
    /// The modifiers that are locked (Num Lock, Caps Lock).
    locks: u32,
}

struct Client {
    conn: Connection,
    queue: EventQueue<App>,
    globals: GlobalList,
    app: App,
    seat: wl_seat::WlSeat,
    device: wl_data_device::WlDataDevice,
}

/// A surface with a role; its events say `name`.
struct Win {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    popup: Option<xdg_popup::XdgPopup>,
}

impl Client {
    fn new(session: &Session) -> Client {
        let conn = Connection::from_socket(UnixStream::connect(session.socket()).unwrap()).unwrap();
        let (globals, queue) = registry_queue_init::<App>(&conn).unwrap();
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=5, ()).unwrap();
        let ddm: wl_data_device_manager::WlDataDeviceManager =
            globals.bind(&qh, 3..=3, ()).unwrap();
        seat.get_keyboard(&qh, ());
        seat.get_pointer(&qh, ());
        let device = ddm.get_data_device(&seat, &qh, ());
        let mut client = Client {
            conn,
            queue,
            globals,
            app: App::default(),
            seat,
            device,
        };
        client.roundtrip();
        client
    }

    fn roundtrip(&mut self) {
        self.queue.roundtrip(&mut self.app).expect("disconnected");
    }

    /// Waits up to 10 s for a line of the log, and forgets the log up to it.
    fn wait(&mut self, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.roundtrip();
            if let Some(at) = self.app.log.iter().position(|l| l == line) {
                self.app.log.drain(..=at);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no `{line}` in {:?}",
                self.app.log
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The log since the last [`Client::wait`], after what is under way.
    fn since(&mut self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(300));
        self.roundtrip();
        std::mem::take(&mut self.app.log)
    }

    fn surface(&self, name: &str) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
        let qh = self.queue.handle();
        let compositor: wl_compositor::WlCompositor = self.globals.bind(&qh, 4..=5, ()).unwrap();
        let base: xdg_wm_base::XdgWmBase = self.globals.bind(&qh, 3..=5, ()).unwrap();
        let surface = compositor.create_surface(&qh, name.to_owned());
        let xdg = base.get_xdg_surface(&surface, &qh, name.to_owned());
        (surface, xdg)
    }

    /// Attaches a `w` x `h` buffer and commits.
    fn draw(&self, surface: &wl_surface::WlSurface, w: i32, h: i32) {
        let qh = self.queue.handle();
        let shm: wl_shm::WlShm = self.globals.bind(&qh, 1..=1, ()).unwrap();
        // SAFETY: plain memfd_create with a static name.
        let fd = unsafe { libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "memfd_create");
        // SAFETY: the fd was just created and is owned here.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(&vec![0x80; (w * h * 4) as usize]).unwrap();
        let pool = shm.create_pool(file.as_fd(), w * h * 4, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
    }

    /// Maps a window titled `name` and waits until it has the keyboard.
    fn window(&mut self, name: &str, w: i32, h: i32) -> Win {
        let (surface, xdg) = self.surface(name);
        let toplevel = xdg.get_toplevel(&self.queue.handle(), ());
        toplevel.set_title(name.to_owned());
        surface.commit();
        self.wait(&format!("configure {name}"));
        self.draw(&surface, w, h);
        self.wait(&format!("key-enter {name}"));
        Win {
            surface,
            xdg,
            toplevel: Some(toplevel),
            popup: None,
        }
    }

    /// Opens a menu of `parent` with the grab of the last button press, at
    /// `(x, y)` in it.
    fn menu(&mut self, parent: &Win, x: i32, y: i32, w: i32, h: i32) -> Win {
        let qh = self.queue.handle();
        let (surface, xdg) = self.surface("menu");
        let base: xdg_wm_base::XdgWmBase = self.globals.bind(&qh, 3..=5, ()).unwrap();
        let at = base.create_positioner(&qh, ());
        at.set_size(w, h);
        at.set_anchor_rect(x, y, 1, 1);
        at.set_anchor(xdg_positioner::Anchor::TopLeft);
        at.set_gravity(xdg_positioner::Gravity::BottomRight);
        at.set_constraint_adjustment(
            xdg_positioner::ConstraintAdjustment::SlideX
                | xdg_positioner::ConstraintAdjustment::SlideY,
        );
        let popup = xdg.get_popup(Some(&parent.xdg), &at, &qh, ());
        popup.grab(&self.seat, self.app.press);
        surface.commit();
        self.wait("key-enter menu");
        self.wait("configure menu");
        self.draw(&surface, w, h);
        self.roundtrip();
        Win {
            surface,
            xdg,
            toplevel: None,
            popup: Some(popup),
        }
    }

    /// Copies `data` as each of `mimes`; needs the keyboard.
    fn copy(&mut self, mimes: &[&str], data: &str) {
        let qh = self.queue.handle();
        let ddm: wl_data_device_manager::WlDataDeviceManager =
            self.globals.bind(&qh, 3..=3, ()).unwrap();
        let source = ddm.create_data_source(&qh, data.to_owned());
        for mime in mimes {
            source.offer((*mime).to_owned());
        }
        self.device.set_selection(Some(&source), self.app.press);
        self.roundtrip();
    }

    /// The clipboard as `mime`.
    fn paste(&mut self, mime: &str) -> String {
        let (offer, _) = self.app.offer.as_ref().expect("nothing to paste");
        let mut fds = [0; 2];
        // SAFETY: a pipe into a local array; both ends are owned below.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: both were just created and are owned here only.
        let (mut read, write) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                OwnedFd::from_raw_fd(fds[1]),
            )
        };
        offer.receive(mime.to_owned(), write.as_fd());
        drop(write);
        self.conn.flush().unwrap();
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        text
    }
}

impl Win {
    /// The client hides the window: a commit without a buffer.
    fn hide(&self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
    }

    fn destroy(self) {
        if let Some(popup) = self.popup {
            popup.destroy();
        }
        if let Some(toplevel) = self.toplevel {
            toplevel.destroy();
        }
        self.xdg.destroy();
        self.surface.destroy();
    }
}

fn name(surface: &wl_surface::WlSurface) -> String {
    surface.data::<String>().cloned().unwrap_or_default()
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                app.log.push(format!("enter {}", name(&surface)))
            }
            wl_pointer::Event::Leave { surface, .. } => {
                app.log.push(format!("leave {}", name(&surface)))
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => app.log.push(format!("motion {surface_x},{surface_y}")),
            wl_pointer::Event::Button { serial, state, .. } => {
                let down = state == wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed);
                if down {
                    app.press = serial;
                }
                app.log
                    .push(if down { "press" } else { "release" }.to_owned());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                app.log.push(format!("key-enter {}", name(&surface)))
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                app.log.push(format!("key-leave {}", name(&surface)))
            }
            wl_keyboard::Event::Modifiers { mods_locked, .. } => app.locks = mods_locked,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        app.log.push("frame".into());
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(
        _: &mut App,
        base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, String> for App {
    fn event(
        app: &mut App,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            app.log.push(format!("configure {name}"));
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        app: &mut App,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            app.size = (width, height);
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for App {
    fn event(
        app: &mut App,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => app.menu = [x, y, width, height],
            xdg_popup::Event::PopupDone => app.log.push("menu done".into()),
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, String> for App {
    fn event(
        app: &mut App,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            surface.ack_configure(serial);
            app.log.push(format!("configure {name}"));
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => app.offer = Some((id, Vec::new())),
            wl_data_device::Event::Selection { id } => {
                if id.is_none() {
                    app.offer = None;
                }
                let what = if id.is_some() { "offer" } else { "nothing" };
                app.log.push(format!("clipboard {what}"));
            }
            _ => {}
        }
    }
    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(
        app: &mut App,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let (wl_data_offer::Event::Offer { mime_type }, Some((current, mimes))) =
            (event, app.offer.as_mut())
            && current == offer
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, String> for App {
    fn event(
        _: &mut App,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        data: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_data_source::Event::Send { fd, .. } = event {
            let _ = std::fs::File::from(fd).write_all(data.as_bytes());
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut App,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for App {
    fn event(
        app: &mut App,
        _: &xdg_activation_token_v1::XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            app.token = token;
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for App {
    fn event(
        app: &mut App,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let ext_session_lock_v1::Event::Locked = event {
            app.log.push("locked".into());
        }
    }
}

delegate_noop!(App: xdg_activation_v1::XdgActivationV1);
delegate_noop!(App: xdg_wm_dialog_v1::XdgWmDialogV1);
delegate_noop!(App: xdg_dialog_v1::XdgDialogV1);
delegate_noop!(App: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_output::WlOutput);
delegate_noop!(App: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
delegate_noop!(App: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: wl_compositor::WlCompositor);
delegate_noop!(App: wl_region::WlRegion);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: xdg_positioner::XdgPositioner);
delegate_noop!(App: zwlr_layer_shell_v1::ZwlrLayerShellV1);

impl Dispatch<wl_surface::WlSurface, String> for App {
    fn event(
        _: &mut App,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

fn move_to(pointer: &mut UnixStream, x: f64, y: f64) {
    input(
        pointer,
        json!({ "kind": "pointer_motion_absolute", "x": x, "y": y }),
    );
}

fn button(pointer: &mut UnixStream, pressed: bool) {
    input(
        pointer,
        json!({ "kind": "pointer_button", "button": BTN_LEFT, "pressed": pressed }),
    );
}

/// Moves the pointer to `(x, y)` in the window titled `title`.
fn point_at(session: &Session, pointer: &mut UnixStream, title: &str, x: f64, y: f64) {
    let g = session.geometry(title);
    move_to(pointer, g.0 + x, g.1 + y);
}

/// Sends one request to the compositor's IPC.
fn request(session: &Session, request: serde_json::Value) {
    let mut ipc = UnixStream::connect(session.ipc()).unwrap();
    ipc.write_all(format!("{request}\n").as_bytes()).unwrap();
}

/// Waits up to 10 s until `done` holds for the snapshot; the snapshot then.
fn wait_snapshot(
    session: &Session,
    done: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snap = session.snapshot();
        if done(&snap) {
            return snap;
        }
        assert!(Instant::now() < deadline, "{snap:#}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The titles of the open windows.
fn titles(session: &Session) -> Vec<String> {
    session.states().0.into_iter().map(|(t, _)| t).collect()
}

/// An app that is busy for a few seconds does not read its socket. The
/// mouse moving over it filled the socket and a 4 KiB buffer, and the app
/// was disconnected, which ends it.
#[test]
fn a_busy_app_survives_the_mouse_moving_over_it() {
    let session = Session::start_wayland("busy");
    let mut app = Client::new(&session);
    let _win = app.window("busy", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "busy", 10.0, 10.0);
    app.wait("enter busy");

    let g = session.geometry("busy");
    for i in 0..3000 {
        let x = g.0 + 20.0 + f64::from(i % 500);
        let event = json!({ "kind": "pointer_motion_absolute", "x": x, "y": g.1 + 20.0 });
        let line = json!({ "request": "remote_input", "input": event });
        pointer.write_all(format!("{line}\n").as_bytes()).unwrap();
        std::thread::sleep(Duration::from_micros(900));
    }

    app.wait("motion 519,20");
    assert_eq!(titles(&session), ["busy"]);
}

/// A window that opens, closes or comes up under a pointer that stands
/// still gets the pointer; the wheel and the next click went to the window
/// that was there.
#[test]
fn a_still_pointer_belongs_to_the_window_now_under_it() {
    let session = Session::start_wayland("still");
    let mut back = Client::new(&session);
    let _back = back.window("back", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "back", 300.0, 200.0);
    back.wait("enter back");

    let mut front = Client::new(&session);
    let win = front.window("front", 600, 400);
    front.wait("enter front");
    back.wait("leave back");

    win.destroy();
    front.roundtrip();
    back.wait("enter back");
}

/// While a button is down, the pointer stays with the window it was
/// pressed in, whatever opens over it, and goes over at the release.
#[test]
fn a_held_button_keeps_the_pointer_in_its_window() {
    let session = Session::start_wayland("held");
    let mut back = Client::new(&session);
    let _back = back.window("back", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "back", 300.0, 200.0);
    button(&mut pointer, true);
    back.wait("press");

    let mut front = Client::new(&session);
    let _front = front.window("front", 600, 400);
    assert!(!back.since().contains(&"leave back".to_owned()));
    button(&mut pointer, false);
    back.wait("release");
    back.wait("leave back");
    front.wait("enter front");
}

/// An open menu closes when another window gets the keyboard, as KWin
/// closes it. It kept the keys: what was typed after Alt+Tab went to it.
#[test]
fn a_menu_closes_when_another_window_takes_the_keyboard() {
    let session = Session::start_wayland("other");
    let mut app = Client::new(&session);
    let win = app.window("app", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "app", 100.0, 100.0);
    button(&mut pointer, true);
    app.wait("press");
    let menu = app.menu(&win, 100, 100, 200, 300);
    button(&mut pointer, false);

    // `window` waits for the keyboard.
    let mut other = Client::new(&session);
    let _other = other.window("other", 300, 200);
    app.wait("menu done");
    menu.destroy();
    assert!(!app.since().contains(&"key-enter app".to_owned()));
    assert!(!other.since().contains(&"key-leave other".to_owned()));
    assert_eq!(session.states().1.as_deref(), Some("other"));
}

/// Once a menu closes, its window has the keyboard and the pointer at
/// once. Both waited for the next input event, and that one was lost if it
/// moved the pointer: a tap right after the menu landed at the old place.
#[test]
fn a_closed_menu_gives_the_keyboard_and_pointer_back_at_once() {
    let session = Session::start_wayland("closed");
    let mut app = Client::new(&session);
    let win = app.window("app", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "app", 100.0, 100.0);
    button(&mut pointer, true);
    app.wait("press");
    let menu = app.menu(&win, 90, 90, 200, 300);
    button(&mut pointer, false);
    app.wait("enter menu");

    menu.destroy();
    app.wait("key-enter app");
    app.wait("enter app");
    point_at(&session, &mut pointer, "app", 400.0, 300.0);
    app.wait("motion 400,300");
}

/// Menus stay clear of the panel, which is drawn over them.
#[test]
fn a_menu_stays_above_the_panel() {
    let session = Session::start_wayland("panel");
    let mut shell = Client::new(&session);
    let qh = shell.queue.handle();
    let compositor: wl_compositor::WlCompositor = shell.globals.bind(&qh, 4..=5, ()).unwrap();
    let layers: zwlr_layer_shell_v1::ZwlrLayerShellV1 = shell.globals.bind(&qh, 1..=4, ()).unwrap();
    let panel = compositor.create_surface(&qh, "panel".to_owned());
    let layer = layers.get_layer_surface(
        &panel,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        "panel".into(),
        &qh,
        "panel".to_owned(),
    );
    layer.set_size(800, 44);
    layer.set_anchor(zwlr_layer_surface_v1::Anchor::Bottom);
    layer.set_exclusive_zone(44);
    panel.commit();
    shell.wait("configure panel");
    shell.draw(&panel, 800, 44);
    shell.roundtrip();

    let mut app = Client::new(&session);
    let (surface, xdg) = app.surface("app");
    let toplevel = xdg.get_toplevel(&app.queue.handle(), ());
    toplevel.set_title("app".into());
    toplevel.set_maximized();
    surface.commit();
    app.wait("configure app");
    let (w, h) = app.app.size;
    app.draw(&surface, w, h);
    app.wait("key-enter app");
    let win = Win {
        surface,
        xdg,
        toplevel: Some(toplevel),
        popup: None,
    };
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "app", 100.0, f64::from(h) - 20.0);
    button(&mut pointer, true);
    app.wait("press");
    let _menu = app.menu(&win, 100, h - 20, 200, 300);
    assert_eq!(app.app.menu, [100, h - 300, 200, 300]);
}

/// A menu of the desktop gives the keyboard back to the desktop when it
/// closes: "New Folder" goes on to type its name.
#[test]
fn the_desktop_has_the_keyboard_after_its_menu() {
    use zwlr_layer_shell_v1::Layer;
    use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity as Keys};
    let session = Session::start_wayland("desk");
    let mut shell = Client::new(&session);
    let qh = shell.queue.handle();
    let compositor: wl_compositor::WlCompositor = shell.globals.bind(&qh, 4..=5, ()).unwrap();
    let layers: zwlr_layer_shell_v1::ZwlrLayerShellV1 = shell.globals.bind(&qh, 1..=4, ()).unwrap();
    let open = |shell: &mut Client, name: &str, layer: Layer, (w, h): (u32, u32), keys: Keys| {
        let qh = shell.queue.handle();
        let surface = compositor.create_surface(&qh, name.to_owned());
        let on = layers.get_layer_surface(&surface, None, layer, name.into(), &qh, name.to_owned());
        on.set_size(w, h);
        on.set_anchor(Anchor::Top | Anchor::Left);
        on.set_keyboard_interactivity(keys);
        surface.commit();
        shell.wait(&format!("configure {name}"));
        shell.draw(&surface, w as i32, h as i32);
        shell.roundtrip();
        (surface, on)
    };
    let _desk = open(&mut shell, "desk", Layer::Bottom, (800, 600), Keys::OnDemand);
    let mut pointer = session.pointer();
    move_to(&mut pointer, 400.0, 300.0);
    button(&mut pointer, true);
    button(&mut pointer, false);
    shell.wait("key-enter desk");
    let (surface, menu) = open(&mut shell, "menu", Layer::Overlay, (200, 300), Keys::Exclusive);
    shell.wait("key-enter menu");
    menu.destroy();
    surface.destroy();
    shell.wait("key-enter desk");
}

/// A window whose client takes its buffer away is gone: apps do that
/// before they destroy it, and it had the keyboard given back meanwhile,
/// which crashes foot 1.27. Shown again it is a new window.
#[test]
fn a_window_without_a_buffer_is_closed_until_it_has_one() {
    let session = Session::start_wayland("hide");
    let mut stays = Client::new(&session);
    let _stays = stays.window("stays", 600, 400);
    let mut app = Client::new(&session);
    let win = app.window("app", 300, 200);
    stays.wait("key-leave stays");

    win.hide();
    app.wait("key-leave app");
    stays.wait("key-enter stays");
    assert_eq!(titles(&session), ["stays"]);

    win.surface.commit();
    app.wait("configure app");
    app.draw(&win.surface, 300, 200);
    app.wait("key-enter app");
    assert_eq!(titles(&session), ["app", "stays"]);
}

/// What was copied can be pasted after the app it came from quit.
#[test]
fn the_clipboard_outlives_the_app_it_came_from() {
    let session = Session::start_wayland("clip");
    let _shell = session.subscribe();
    let mut to = Client::new(&session);
    let _to = to.window("to", 600, 400);
    let mut from = Client::new(&session);
    let _from = from.window("from", 300, 200);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "from", 100.0, 100.0);
    button(&mut pointer, true);
    button(&mut pointer, false);
    from.wait("press");
    let html = "text/html";
    from.copy(&["text/plain;charset=utf-8", html, "x-test/own"], "copied");
    // The compositor reads it while its owner still answers.
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(50));
        from.roundtrip();
    }
    drop(from);

    to.wait("key-enter to");
    to.wait("clipboard offer");
    let mimes = to.app.offer.as_ref().unwrap().1.clone();
    assert!(mimes.iter().any(|m| m == html), "{mimes:?}");
    assert!(!mimes.iter().any(|m| m == "x-test/own"), "{mimes:?}");
    assert_eq!(to.paste("text/plain;charset=utf-8"), "copied");
    assert_eq!(to.paste(html), "copied");
}

/// A screen that is turned off or unplugged is still bindable for a
/// moment: an app busy since the screen came would be disconnected for
/// binding it.
#[test]
fn a_screen_that_goes_does_not_take_a_busy_app_with_it() {
    let config = "[[output]]\nname = \"ONE\"\n[[output]]\nname = \"TWO\"\n";
    let session = Session::start_with("screen", config, &[]);
    let mut app = Client::new(&session);
    let outputs: Vec<_> = (app.globals.contents().clone_list().into_iter())
        .filter(|g| g.interface == "wl_output")
        .collect();
    assert_eq!(outputs.len(), 2);

    let mut ipc = UnixStream::connect(session.ipc()).unwrap();
    let off = json!({ "request": "configure_output", "name": "TWO", "enabled": false });
    ipc.write_all(format!("{off}\n").as_bytes()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let lit = || {
        let snap = session.snapshot();
        let all = snap["outputs"].as_array().unwrap().clone();
        all.iter().filter(|o| o["enabled"] == true).count()
    };
    while lit() != 1 {
        assert!(Instant::now() < deadline, "still {} screens", lit());
        std::thread::sleep(Duration::from_millis(50));
    }

    let qh = app.queue.handle();
    for g in &outputs {
        let _: wl_output::WlOutput = app.globals.registry().bind(g.name, 1, &qh, ());
    }
    app.roundtrip();
}

/// An app that opens maximized keeps its title bar on the screen, however
/// its requests fall: Qt asks to be maximized after its first commit, when
/// it has not drawn the title bar's window yet. It was given the whole
/// height, and the title bar was off the top of the screen.
#[test]
fn a_window_that_opens_maximized_leaves_room_for_its_title_bar() {
    use zxdg_toplevel_decoration_v1::Mode;
    let session = Session::start_wayland("max");
    let mut app = Client::new(&session);
    let qh = app.queue.handle();
    let manager: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 =
        app.globals.bind(&qh, 1..=1, ()).unwrap();
    for order in ["before", "after", "late"] {
        let (surface, xdg) = app.surface(order);
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_title(order.to_owned());
        if order == "late" {
            toplevel.set_maximized();
        }
        let decoration = manager.get_toplevel_decoration(&toplevel, &qh, ());
        decoration.set_mode(Mode::ServerSide);
        if order == "before" {
            toplevel.set_maximized();
        }
        surface.commit();
        if order == "after" {
            toplevel.set_maximized();
        }
        app.wait(&format!("configure {order}"));
        app.since();
        let (w, h) = app.app.size;
        app.draw(&surface, w, h);
        app.wait(&format!("key-enter {order}"));
        app.since();
        let (nw, nh) = app.app.size;
        assert_eq!((w, h), (nw, nh), "{order}: asked for another size");
        assert_eq!(
            session.geometry(order),
            (0.0, 0.0, 1920.0, 1080.0),
            "{order}"
        );
        assert_eq!((w, h), (1920, 1080 - 28), "{order}");

        // It draws its own title bar from now on, then leaves it again.
        for (mode, height) in [(Mode::ClientSide, 1080), (Mode::ServerSide, 1052)] {
            decoration.set_mode(mode);
            app.wait(&format!("configure {order}"));
            app.since();
            assert_eq!(app.app.size, (1920, height), "{order}");
            app.draw(&surface, 1920, height);
            app.since();
            assert_eq!(
                session.geometry(order),
                (0.0, 0.0, 1920.0, 1080.0),
                "{order}"
            );
        }
    }
}

/// A lock is confirmed with the screens off as well (they draw no frame to
/// wait for), so what waits for it, such as going to sleep, goes on. The
/// lock closes an open menu, and unlocking gives the keyboard and the
/// pointer back to the window that had them.
#[test]
fn the_session_locks_with_the_screens_off_and_comes_back() {
    let mut session = Session::start_wayland("lock");
    let mut app = Client::new(&session);
    let win = app.window("app", 600, 400);
    let mut pointer = session.pointer();
    let mut locker = Client::new(&session);
    let qh = locker.queue.handle();
    let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
        locker.globals.bind(&qh, 1..=1, ()).unwrap();

    for off in [true, false] {
        point_at(&session, &mut pointer, "app", 10.0, 10.0);
        button(&mut pointer, true);
        app.wait("press");
        button(&mut pointer, false);
        let menu = app.menu(&win, 100, 100, 200, 100);
        if off {
            let mut ipc = UnixStream::connect(session.ipc()).unwrap();
            ipc.write_all(b"{\"request\":\"screens_off\"}\n").unwrap();
            session.wait_log("screens on=false");
            // The fade before they go off.
            std::thread::sleep(Duration::from_secs(1));
        }
        let lock = manager.lock(&qh, ());
        locker.wait("locked");
        app.wait("menu done");
        menu.destroy();
        app.since();
        lock.unlock_and_destroy();
        locker.roundtrip();
        app.wait("key-enter app");
        app.wait("enter app");
        app.since();
    }
}

/// A window that opened maximized or fullscreen has no other place saved.
/// Leaving that state, it takes the size the app remembers, centred; the
/// button did nothing, and the app then saved the whole screen as its size.
#[test]
fn a_window_that_opened_maximized_returns_to_its_own_size() {
    let session = Session::start_wayland("own");
    for full in [false, true] {
        let mut app = Client::new(&session);
        let (surface, xdg) = app.surface("app");
        let toplevel = xdg.get_toplevel(&app.queue.handle(), ());
        toplevel.set_title("app".into());
        let on = |on: bool| match (full, on) {
            (true, true) => toplevel.set_fullscreen(None),
            (true, false) => toplevel.unset_fullscreen(),
            (false, true) => toplevel.set_maximized(),
            (false, false) => toplevel.unset_maximized(),
        };
        on(true);
        surface.commit();
        app.wait("configure app");
        assert_eq!(app.app.size, (1920, 1080));
        app.draw(&surface, 1920, 1080);
        app.wait("key-enter app");
        app.since();

        on(false);
        app.wait("configure app");
        assert_eq!(app.app.size, (0, 0), "told a size");
        app.draw(&surface, 640, 480);
        app.since();
        assert_eq!(session.geometry("app"), (640.0, 300.0, 640.0, 480.0));

        // From now on it has a place to return to.
        on(true);
        app.wait("configure app");
        app.draw(&surface, 1920, 1080);
        app.since();
        on(false);
        app.wait("configure app");
        assert_eq!(app.app.size, (640, 480));
    }

    // An app that remembers no size of its own keeps the whole screen: it
    // is told one, so that the button does something.
    let mut app = Client::new(&session);
    let (surface, xdg) = app.surface("big");
    let toplevel = xdg.get_toplevel(&app.queue.handle(), ());
    toplevel.set_title("big".into());
    toplevel.set_maximized();
    surface.commit();
    app.wait("configure big");
    app.draw(&surface, 1920, 1080);
    app.wait("key-enter big");
    app.since();
    for again in [false, true] {
        if again {
            // It took the whole screen by itself since.
            app.draw(&surface, 1920, 1080);
            app.since();
            toplevel.set_maximized();
            app.wait("configure big");
        }
        toplevel.unset_maximized();
        app.wait("configure big");
        app.draw(&surface, 1920, 1080);
        app.wait("configure big");
        assert_eq!(app.app.size, (1152, 648), "again: {again}");
        app.draw(&surface, 1152, 648);
        app.since();
        assert_eq!(session.geometry("big"), (384.0, 216.0, 1152.0, 648.0));
    }
}

/// "Open with" in an app's menu brings the other app to the front. The
/// menu has closed by the time the app asks for a token, with the click's
/// serial, and the token was refused: the other window only blinked.
#[test]
fn a_menu_item_may_raise_another_app() {
    let session = Session::start_wayland("raise");
    let mut target = Client::new(&session);
    let window = target.window("target", 300, 200);
    let mut app = Client::new(&session);
    let win = app.window("app", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "app", 100.0, 100.0);
    button(&mut pointer, true);
    app.wait("press");
    let menu = app.menu(&win, 90, 90, 200, 300);
    button(&mut pointer, false);
    app.wait("enter menu");
    button(&mut pointer, true);
    app.wait("press");
    button(&mut pointer, false);
    app.wait("release");
    menu.destroy();
    app.wait("key-enter app");

    let ask = |client: &Client| -> xdg_activation_v1::XdgActivationV1 {
        client
            .globals
            .bind(&client.queue.handle(), 1..=1, ())
            .unwrap()
    };
    let token = ask(&app).get_activation_token(&app.queue.handle(), ());
    token.set_serial(app.app.press, &app.seat);
    token.set_surface(&win.surface);
    token.commit();
    app.roundtrip();
    ask(&target).activate(app.app.token.clone(), &window.surface);
    target.wait("key-enter target");
    assert_eq!(session.states().1.as_deref(), Some("target"));
}

/// Windows that open while no screen is on (a login with the monitor off)
/// are placed when one comes. They stayed in the corner, with the title
/// bar above the top of the screen, and a maximized one kept its size.
#[test]
fn windows_opened_without_a_screen_are_placed_when_one_comes() {
    let config = "[[output]]\nname = \"ONE\"\nenabled = false\n";
    let session = Session::start_with("dark", config, &[]);
    let mut app = Client::new(&session);
    let _free = app.window("free", 640, 480);
    let (surface, xdg) = app.surface("big");
    let toplevel = xdg.get_toplevel(&app.queue.handle(), ());
    toplevel.set_title("big".into());
    toplevel.set_maximized();
    surface.commit();
    app.wait("configure big");
    app.draw(&surface, 300, 200);
    app.wait("key-enter big");
    app.since();

    let mut ipc = UnixStream::connect(session.ipc()).unwrap();
    let on = json!({ "request": "configure_output", "name": "ONE", "enabled": true });
    ipc.write_all(format!("{on}\n").as_bytes()).unwrap();
    app.wait("configure big");
    assert_eq!(app.app.size, (1920, 1080));
    app.draw(&surface, 1920, 1080);
    app.since();
    assert_eq!(session.geometry("free"), (640.0, 300.0, 640.0, 480.0));
    assert_eq!(session.geometry("big"), (0.0, 0.0, 1920.0, 1080.0));
}

/// An app that stands still for as long as it likes (stopped, or a game
/// loading) keeps its connection however much the mouse moves over it: it is
/// sent no more motion once it leaves a ping unanswered, and learns where
/// the pointer is when it goes on. The motion filled its buffer, at a
/// gaming mouse's 1000 events a second within the minute.
#[test]
fn a_stopped_app_survives_the_mouse_for_good() {
    let session = Session::start_wayland("stopped");
    let mut app = Client::new(&session);
    let _win = app.window("stopped", 600, 400);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "stopped", 10.0, 10.0);
    app.wait("enter stopped");

    let g = session.geometry("stopped");
    for i in 0..60_000 {
        let x = g.0 + 20.0 + f64::from(i % 500);
        let event = json!({ "kind": "pointer_motion_absolute", "x": x, "y": g.1 + 20.0 });
        let line = json!({ "request": "remote_input", "input": event });
        pointer.write_all(format!("{line}\n").as_bytes()).unwrap();
    }
    point_at(&session, &mut pointer, "stopped", 333.0, 44.0);

    app.wait("motion 333,44");
    assert_eq!(titles(&session), ["stopped"]);
    // It gets every motion again.
    point_at(&session, &mut pointer, "stopped", 222.0, 55.0);
    app.wait("motion 222,55");
}

/// A dialog that is made modal after it opened takes the keyboard from the
/// window it blocks, which ignores the keys.
#[test]
fn a_dialog_that_turns_modal_takes_the_keyboard() {
    let session = Session::start_wayland("latemodal");
    let mut app = Client::new(&session);
    let main = app.window("main", 600, 400);
    let dialog = app.window("dialog", 200, 100);
    let (parent, child) = (main.toplevel.unwrap(), dialog.toplevel.unwrap());
    child.set_parent(Some(&parent));
    app.roundtrip();
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "main", 10.0, 10.0);
    button(&mut pointer, true);
    button(&mut pointer, false);
    app.wait("key-enter main");

    let qh = app.queue.handle();
    let manager: xdg_wm_dialog_v1::XdgWmDialogV1 = app.globals.bind(&qh, 1..=1, ()).unwrap();
    let modal = manager.get_xdg_dialog(&child, &qh, ());
    app.since();
    assert_eq!(session.states().1.as_deref(), Some("main"));
    modal.set_modal();
    app.wait("key-enter dialog");
    assert_eq!(session.states().1.as_deref(), Some("dialog"));
}

/// A file on a disk that does not answer: a pipe that nobody writes to. It
/// is gone after 3 s, for a compositor that does wait for it.
fn stuck(file: std::path::PathBuf) -> std::thread::JoinHandle<()> {
    let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
    // SAFETY: a valid path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        // An end to write to lets a reader in; without it the file is empty.
        let end = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        drop(end);
    })
}

/// The compositor answers `app` as fast as ever.
fn answers(app: &mut Client) {
    let asked = Instant::now();
    app.roundtrip();
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
}

/// Starting an app asks for desktop files. With the disk busy one took
/// seconds to open, and the whole desktop stood still for it.
#[test]
fn an_app_start_does_not_wait_for_the_disk() {
    let session = Session::start_wayland("disk");
    let apps = session.dir.join("data/applications");
    std::fs::create_dir_all(&apps).unwrap();
    let mut app = Client::new(&session);
    app.window("front", 300, 200);
    let disk = stuck(apps.join("stuck.desktop"));
    request(
        &session,
        json!({ "request": "startup_feedback", "app_id": "nothing" }),
    );
    std::thread::sleep(Duration::from_millis(300));
    answers(&mut app);
    disk.join().unwrap();
}

/// KDE programs save `kdeglobals` for the state of a file dialog. Each save
/// read all of Plasma's files again, and the desktop stood still for it. A
/// setting that did change still arrives.
#[test]
fn a_save_of_plasmas_settings_does_not_wait_for_the_disk() {
    let session = Session::start_with(
        "settings",
        "",
        &[("CAELUM_OWN_NAMES", std::path::Path::new("1"))],
    );
    let mut app = Client::new(&session);
    let config = session.dir.join("config");
    let disk = stuck(config.join("kwinrulesrc"));
    std::fs::write(config.join("kdeglobals"), "[Icons]\nTheme=Trial\n").unwrap();
    // The import begins once the files are quiet for 0.3 s.
    std::thread::sleep(Duration::from_millis(900));
    answers(&mut app);
    disk.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let file = session.dir.join("caelum.toml");
    while !std::fs::read_to_string(&file)
        .unwrap()
        .contains("\"Trial\"")
    {
        assert!(
            Instant::now() < deadline,
            "the new icon theme is not in caelum.toml"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Turns the screen `name` on or off, as the Display page does.
fn enable(session: &Session, name: &str, on: bool) {
    request(
        session,
        json!({ "request": "configure_output", "name": name, "enabled": on }),
    );
    wait_snapshot(session, |s| {
        let lit = (s["outputs"].as_array().unwrap().iter())
            .any(|o| o["name"] == name && o["enabled"] == true);
        lit == on
    });
}

/// How many frames an app that always draws gets in a second.
fn frames(app: &mut Client, win: &Win) -> u32 {
    let end = Instant::now() + Duration::from_secs(1);
    let mut n = 0;
    while Instant::now() < end {
        app.app.log.clear();
        win.surface.frame(&app.queue.handle(), ());
        app.draw(&win.surface, 300, 200);
        let late = Instant::now() + Duration::from_millis(1500);
        while !app.app.log.contains(&"frame".to_owned()) && Instant::now() < late {
            app.roundtrip();
            std::thread::sleep(Duration::from_millis(2));
        }
        n += 1;
    }
    n
}

const TWO_SCREENS: &str = "[[output]]\nname = \"ONE\"\n[[output]]\nname = \"TWO\"\n";

/// Windows of a screen that is turned off go to the other one and are drawn
/// there as before. They got one frame a second, for as long as they lived:
/// the screen turned off still counted as theirs.
#[test]
fn a_window_whose_screen_is_turned_off_stays_smooth() {
    let session = Session::start_with("off", TWO_SCREENS, &[]);
    let mut app = Client::new(&session);
    let win = app.window("app", 300, 200);
    let n = frames(&mut app, &win);
    assert!(n > 20, "{n} frames");
    for (on, off) in [("TWO", "ONE"), ("ONE", "TWO")] {
        enable(&session, on, true);
        enable(&session, off, false);
        let n = frames(&mut app, &win);
        assert!(n > 20, "{n} frames with {off} turned off");
    }
}

/// A monitor that comes while the screens are off stays off with them. Some
/// monitors leave and come back when they are put to sleep, and each time
/// the screen lit up again.
#[test]
fn a_monitor_that_comes_while_the_screens_are_off_stays_off() {
    let mut session = Session::start_with("wake", TWO_SCREENS, &[]);
    enable(&session, "TWO", false);
    request(&session, json!({ "request": "screens_off" }));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !session.log().contains("screens on=false") {
        assert!(Instant::now() < deadline, "{}", session.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    // The fade before they go off.
    std::thread::sleep(Duration::from_secs(1));
    enable(&session, "TWO", true);
    session.wait_log("the screens are off: this one stays dark");
    enable(&session, "ONE", false);

    let mut app = Client::new(&session);
    let win = app.window("app", 300, 200);
    let n = frames(&mut app, &win);
    assert!(n < 5, "{n} frames with the screens off");
    move_to(&mut session.pointer(), 5.0, 5.0);
    let n = frames(&mut app, &win);
    assert!(n > 20, "{n} frames with the screens on");
}

/// A mode chosen in the panel's display popup is saved, as the Display
/// page's is: the next login or config reload went back to the old one. The
/// preferred mode stays what it was, so that the modes are not all
/// announced anew (KScreen could not take a change back then).
#[test]
fn a_chosen_mode_is_saved_and_the_others_stay_valid() {
    let config = "# mine\n[[output]]\nname = \"ONE\"\nmode = \"1920x1080@60\"\ncustom_modes = [\"63.50 1280 1328 1440 1632 720 723 728 748 -hsync +vsync\"]\n";
    let session = Session::start_with("mode", config, &[]);
    let modes = |s: &serde_json::Value| s["outputs"][0]["modes"].as_array().unwrap().clone();
    let before = modes(&session.snapshot());
    let small = before.iter().find(|m| m["width"] == 1280).expect("mode");
    request(
        &session,
        json!({ "request": "configure_output", "name": "ONE", "mode": small }),
    );
    let after = wait_snapshot(&session, |s| s["outputs"][0]["mode"]["width"] == 1280);
    assert_eq!(modes(&after), before);

    let toml = std::fs::read_to_string(session.dir.join("caelum.toml")).unwrap();
    assert!(toml.starts_with("# mine\n"), "{toml}");
    assert!(toml.contains("mode = \"1280x720@"), "{toml}");
    request(&session, json!({ "request": "reload_config" }));
    std::thread::sleep(Duration::from_millis(500));
    let mode = session.snapshot()["outputs"][0]["mode"].clone();
    assert_eq!(mode["width"], 1280);
}

/// A window rule applies to a window that says what app it is after it
/// opened.
#[test]
fn a_rule_applies_to_a_window_that_names_its_app_late() {
    let config = "[[windows.rule]]\nkind = \"match\"\nclass = { value = \"late\" }\nkeep_above = { mode = \"force\", value = true }\n";
    let session = Session::start_with("late", config, &[]);
    let mut app = Client::new(&session);
    let win = app.window("win", 300, 200);
    assert_eq!(session.snapshot()["windows"][0]["keep_above"], false);
    win.toplevel.as_ref().unwrap().set_app_id("late".into());
    app.roundtrip();
    wait_snapshot(&session, |s| s["windows"][0]["keep_above"] == true);
}

/// An edge dragged past the opposite one stops there, and the window comes
/// back when the pointer does. (Test builds ended with a negative size.)
#[test]
fn an_edge_dragged_past_the_other_one_stops() {
    let session = Session::start_wayland("past");
    let mut app = Client::new(&session);
    let win = app.window("app", 400, 300);
    let mut pointer = session.pointer();
    let g = session.geometry("app");
    point_at(&session, &mut pointer, "app", 2.0, 2.0);
    app.wait("enter app");
    button(&mut pointer, true);
    app.wait("press");
    let edges = xdg_toplevel::ResizeEdge::TopLeft;
    let toplevel = win.toplevel.as_ref().unwrap();
    toplevel.resize(&app.seat, app.app.press, edges);
    app.roundtrip();
    move_to(&mut pointer, g.0 + g.2 + 300.0, g.1 + g.3 + 200.0);
    app.wait("configure app");
    assert_eq!(app.app.size, (1, 1));
    app.draw(&win.surface, 1, 1);
    app.since();
    move_to(&mut pointer, g.0 + 102.0, g.1 + 52.0);
    app.wait("configure app");
    assert_eq!(app.app.size, (300, 250));
    button(&mut pointer, false);
    app.roundtrip();
}

/// A window dragged off the screen but for a strip, whose client then makes
/// it narrower than what is hidden, still shows: part of it comes back.
#[test]
fn a_window_that_shrinks_past_the_screens_edge_comes_back() {
    let session = Session::start_wayland("strip");
    let mut app = Client::new(&session);
    let win = app.window("app", 800, 300);
    let mut pointer = session.pointer();
    point_at(&session, &mut pointer, "app", 780.0, 100.0);
    app.wait("enter app");
    button(&mut pointer, true);
    app.wait("press");
    let toplevel = win.toplevel.as_ref().unwrap();
    toplevel._move(&app.seat, app.app.press);
    app.roundtrip();
    // Not to the edge itself, which would tile it.
    for x in [500.0, 250.0, 100.0, 60.0] {
        move_to(&mut pointer, x, 200.0);
    }
    button(&mut pointer, false);
    app.roundtrip();
    let g = session.geometry("app");
    assert_eq!((g.0, g.2), (-700.0, 800.0), "a strip shows");
    for w in [715, 300] {
        app.draw(&win.surface, w, 200);
        app.since();
        let g = session.geometry("app");
        assert_eq!(g.0 + g.2, 100.0, "still in reach: {g:?}");
    }
}

/// A window that is large for less than a frame (a resize there and back)
/// is copied to the GPU within its own bounds: what the large buffer had
/// changed was copied from the small one too, which OpenGL refuses.
#[test]
fn a_window_large_for_a_moment_is_copied_in_its_bounds() {
    let session = Session::start_wayland("moment");
    let mut app = Client::new(&session);
    let win = app.window("app", 400, 300);
    assert!(frames(&mut app, &win) > 0);
    app.draw(&win.surface, 1200, 900);
    app.draw(&win.surface, 400, 300);
    app.since();
    let log = session.log();
    assert!(!log.contains("GL_INVALID"), "{log}");
}

/// Num Lock stays on when the config is read again, which every "Apply" in
/// System Settings and every new shortcut does.
#[test]
fn num_lock_outlives_a_config_reload() {
    const KEY_NUMLOCK: u32 = 69;
    let session = Session::start_wayland("numlock");
    let mut app = Client::new(&session);
    let _win = app.window("one", 300, 200);
    let mut keys = session.pointer();
    for pressed in [true, false] {
        input(
            &mut keys,
            json!({ "kind": "keyboard_keycode", "keycode": KEY_NUMLOCK, "pressed": pressed }),
        );
    }
    app.since();
    let on = app.app.locks;
    assert_ne!(on, 0, "Num Lock is off");
    request(&session, json!({ "request": "reload_config" }));
    std::thread::sleep(Duration::from_millis(500));
    // A window is told the modifiers with the keyboard.
    let _other = app.window("two", 300, 200);
    app.since();
    assert_eq!(app.app.locks, on);

    // Another layout keeps it on too.
    let config = "[input.keyboard]\nlayout = \"us,de\"\n";
    std::fs::write(session.dir.join("caelum.toml"), config).unwrap();
    app.app.locks = 0;
    request(&session, json!({ "request": "reload_config" }));
    std::thread::sleep(Duration::from_millis(500));
    app.since();
    assert_eq!(app.app.locks, on, "with the new layout");
}

/// "Window Under Cursor" in Spectacle and "Detect Window Properties" in the
/// window rules take the window whose title bar is clicked; they took the
/// one behind it.
#[test]
fn a_window_is_picked_by_its_title_bar() {
    use zxdg_toplevel_decoration_v1::Mode;
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    let bus = caelum_sysui::testbus::PrivateBus::start(&home.join(".cache/caelum-comp-test/pick"))
        .expect("dbus-daemon");
    let env = [(
        "DBUS_SESSION_BUS_ADDRESS",
        std::path::Path::new(&bus.address),
    )];
    let mut session = Session::start_with("pick", "", &env);
    session.wait_log("serving org.kde.KWin");
    let mut app = Client::new(&session);
    let _behind = app.window("behind", 1200, 900);
    let qh = app.queue.handle();
    let manager: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 =
        app.globals.bind(&qh, 1..=1, ()).unwrap();
    let (surface, xdg) = app.surface("front");
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("front".to_owned());
    manager
        .get_toplevel_decoration(&toplevel, &qh, ())
        .set_mode(Mode::ServerSide);
    surface.commit();
    app.wait("configure front");
    app.draw(&surface, 300, 200);
    app.wait("key-enter front");

    let address = bus.address.clone();
    let asked = std::thread::spawn(move || {
        async_io::block_on(async {
            let bus = zbus::connection::Builder::address(address.as_str())?
                .build()
                .await?;
            let kwin = Some("org.kde.KWin");
            let reply = bus.call_method(kwin, "/KWin", kwin, "queryWindowInfo", &());
            let info: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
                reply.await?.body().deserialize()?;
            zbus::Result::Ok(String::try_from(info["caption"].try_clone()?)?)
        })
    });
    std::thread::sleep(Duration::from_secs(1));
    let mut pointer = session.pointer();
    // 14 of its 28 px title bar, in the frame.
    point_at(&session, &mut pointer, "front", 60.0, 14.0);
    button(&mut pointer, true);
    button(&mut pointer, false);
    assert_eq!(asked.join().unwrap().unwrap(), "front");
}

/// `caelum-msg frames`: what the session's frames were like.
#[test]
fn the_frames_of_the_session_are_counted() {
    use std::io::{BufRead, BufReader, Write};
    let session = Session::start_wayland("frames");
    let mut app = Client::new(&session);
    let window = app.window("counted", 300, 200);
    frames(&mut app, &window);
    let mut s = std::os::unix::net::UnixStream::connect(session.ipc()).unwrap();
    s.write_all(b"{\"request\":\"frames\"}\n").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    let text = reply["message"].as_str().unwrap();
    let shown = text.split_once(" frames shown").unwrap().0;
    let shown: u32 = shown.rsplit(' ').next().unwrap().parse().unwrap();
    assert!(shown > 0, "{text}");
    assert!(text.contains("event loop: "), "{text}");
}
