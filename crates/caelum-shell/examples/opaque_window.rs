//! An opaque fullscreen window that covers the desktop, for checking that
//! the wallpaper does no work while covered (compositors withhold frame
//! callbacks from hidden surfaces).
//!
//! `opaque_window [--seconds S]` on the compositor in `WAYLAND_DISPLAY`.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

#[derive(Default)]
struct State {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    wm: Option<XdgWmBase>,
    surface: Option<WlSurface>,
    size: (i32, i32),
    configured: Option<u32>,
}

fn main() {
    let mut seconds = 20u64;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seconds" => seconds = args.next().and_then(|s| s.parse().ok()).expect("seconds"),
            other => panic!("unknown argument {other}"),
        }
    }
    let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY");
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state).expect("globals");
    let compositor = state.compositor.clone().expect("wl_compositor");
    let wm = state.wm.clone().expect("xdg_wm_base");
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let top = xdg.get_toplevel(&qh, ());
    top.set_title("opaque".into());
    top.set_fullscreen(None);
    surface.commit();
    state.surface = Some(surface.clone());
    // Covered surfaces get no events, so the loop below may block forever.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        std::process::exit(0);
    });
    let mut drawn = (0, 0);
    loop {
        queue.blocking_dispatch(&mut state).expect("dispatch");
        if let Some(serial) = state.configured.take() {
            xdg.ack_configure(serial);
            let (w, h) = if state.size.0 > 0 {
                state.size
            } else {
                (1920, 1080)
            };
            if drawn != (w, h) {
                let buffer = solid(&state, &qh, w, h, 0xff40_4048);
                surface.attach(Some(&buffer), 0, 0);
                surface.damage_buffer(0, 0, w, h);
                let region = compositor.create_region(&qh, ());
                region.add(0, 0, w, h);
                surface.set_opaque_region(Some(&region));
                region.destroy();
                drawn = (w, h);
            }
            surface.commit();
        }
    }
}

fn solid(state: &State, qh: &QueueHandle<State>, w: i32, h: i32, color: u32) -> WlBuffer {
    let len = (w * h * 4) as usize;
    // SAFETY: a fresh memfd, sized and filled within its length.
    let fd = unsafe {
        let fd = OwnedFd::from_raw_fd(libc::memfd_create(c"opaque".as_ptr(), libc::MFD_CLOEXEC));
        assert_eq!(libc::ftruncate(fd.as_raw_fd(), len as libc::off_t), 0);
        let map = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        );
        assert_ne!(map, libc::MAP_FAILED);
        std::slice::from_raw_parts_mut(map.cast::<u32>(), len / 4).fill(color);
        libc::munmap(map, len);
        fd
    };
    let pool = state
        .shm
        .as_ref()
        .expect("wl_shm")
        .create_pool(fd.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, Format::Xrgb8888, qh, ());
    pool.destroy();
    buffer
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
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => state.wm = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut State,
        wm: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut State,
        _: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configured = Some(serial);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut State,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            state.size = (width, height);
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: wayland_client::protocol::wl_region::WlRegion);
