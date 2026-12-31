//! `kde-probe`: a test client for KWin's protocols. Not shipped; run it against a
//! headless test compositor, with `proto-probe screencopy` beside it to see
//! the result.
//!
//! ```text
//! kde-probe shadow SECS [ssd]       a 200x120 window (0x2060a0) and a 100x60 popup
//!                                   (0xa06020) at (50, 40) in it, each with a client
//!                                   shadow of opaque tiles: corners 20x20 in red,
//!                                   green, blue, yellow (TL, TR, BR, BL), edges in
//!                                   magenta (top 1x10, bottom 1x14) and cyan (left
//!                                   8x1, right 12x1), offsets 8/10/12/14; held SECS
//!                                   seconds. `ssd`: the window asks for server-side
//!                                   decorations (its client shadow must not show)
//! kde-probe palette SECS SCHEME [RELEASE_S]
//!                                   a 200x120 window with server-side decorations whose
//!                                   palette is SCHEME (a .colors path); after RELEASE_S
//!                                   seconds the palette is released; held SECS seconds
//! kde-probe tdrag SECS MODE         a 200x120 window titled `kde-probe tdrag`; a left
//!                                   press on it starts a drag (text/plain) with a
//!                                   toplevel drag. MODE `existing` attaches the window
//!                                   itself at the press spot; `new` maps a second
//!                                   window, `kde-probe torn off`, attached at (20, 20)
//!                                   once the drag is under way. Prints the data
//!                                   device's `enter`s and the source's end, then
//!                                   destroys the toplevel drag
//! kde-probe blur SECS [ssd]         a 400x300 window of 8 px black and white stripes
//!                                   (`kde-probe blur below`), then a fully transparent
//!                                   200x120 one (`kde-probe blur`) whose left half
//!                                   asks for background blur. After 1.5 s the top
//!                                   window commits 10 times (same content); after
//!                                   3 s the stripes shift by 4 px. Each phase prints
//!                                   the wall clock (`at UNIX_SECONDS`)
//! kde-probe warp                    a window `kde-probe warp`; once the pointer enters
//!                                   it, warps with a wrong serial, to a point outside
//!                                   the surface, then to (10, 20); prints the pointer
//!                                   motions after the first warp
//! kde-probe slide                   a window with a slide (top, offset 12), then one
//!                                   step each 0.3 s, each ended by a bare surface
//!                                   commit: an uncommitted set_location(bottom); the
//!                                   slide's commit; release; a new slide (left, -1);
//!                                   the manager's unset
//! kde-probe keystate SECS           binds org_kde_kwin_keystate v5, fetches the states
//!                                   and prints every `stateChanged` for SECS seconds
//! kde-probe pshell                  a 200x120 window `kde-probe pshell` with the plasma
//!                                   role OSD at (123, 77), skipping the switcher; after
//!                                   1 s it commits the position (300, 200); after 2 s
//!                                   the role normal; held 3 s more
//! kde-probe pskip NAME SKIP SECS    a 200x120 window `kde-probe NAME` with a plasma surface;
//!                                   SKIP 1 sets skip_taskbar and skip_switcher before its
//!                                   first commit, unsets them 1 s before the end, and
//!                                   draws it green; 0 draws it red; held SECS s
//! kde-probe ptransient SECS         a red 200x120 window `kde-probe main` and a green
//!                                   160x100 `kde-probe dialog` whose xdg parent it is;
//!                                   1 s before the end the dialog unsets its parent
//! kde-probe yuv NODE COEFF RANGE     a 64x64 window `kde-probe yuv` showing a linear NV12
//!                                   dmabuf (an R8 buffer from GBM on render node NODE), all
//!                                   Y 81, Cb 90, Cr 240, with colour representation
//!                                   COEFF (601, 709, 2020, or none for no object) and
//!                                   RANGE (full, limited); held 3 s
//! kde-probe fixes                   a second registry destroyed through wl_fixes, then
//!                                   a roundtrip; prints the delete_id it caused
//! kde-probe kdeco SECS MODE         a 200x120 window `kde-probe kdeco` with an
//!                                   org_kde_kwin_server_decoration that asks for MODE
//!                                   (server, client or none) before the first commit;
//!                                   prints the manager's default mode and every mode
//!                                   the window is told (`mode server`); held SECS s
//! ```
//!
//! Every line printed is `<ms since start> <event>`.

use std::os::fd::{AsFd, FromRawFd};
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_fixes;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1, ext_background_effect_surface_v1,
};
use wayland_protocols::wp::color_representation::v1::client::{
    wp_color_representation_manager_v1, wp_color_representation_surface_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1;
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols::xdg::toplevel_drag::v1::client::{
    xdg_toplevel_drag_manager_v1, xdg_toplevel_drag_v1,
};
use wayland_protocols_plasma::keystate::client::org_kde_kwin_keystate;
use wayland_protocols_plasma::plasma_shell::client::{
    org_kde_plasma_shell, org_kde_plasma_surface,
};
use wayland_protocols_plasma::server_decoration::client::{
    org_kde_kwin_server_decoration, org_kde_kwin_server_decoration_manager,
};
use wayland_protocols_plasma::server_decoration_palette::client::{
    org_kde_kwin_server_decoration_palette, org_kde_kwin_server_decoration_palette_manager,
};
use wayland_protocols_plasma::shadow::client::{org_kde_kwin_shadow, org_kde_kwin_shadow_manager};
use wayland_protocols_plasma::slide::client::{org_kde_kwin_slide, org_kde_kwin_slide_manager};

struct App {
    start: Instant,
    /// Per xdg_surface (by its index): configured yet, and the buffer to
    /// attach on configure.
    surfaces: Vec<(wl_surface::WlSurface, wl_buffer::WlBuffer, bool)>,
    /// The pointer in the focused surface, and the first left press there.
    pointer: (f64, f64),
    press: Option<(u32, (f64, f64))>,
    /// The drag's source was cancelled or finished.
    drag_done: bool,
    /// The buffer the next `map_toplevel` maps (else a 200x120 solid).
    next_buffer: Option<wl_buffer::WlBuffer>,
    /// The serial of the pointer's last enter, and whether to print motion.
    enter: Option<u32>,
    log_motion: bool,
}

impl App {
    fn say(&self, what: &str) {
        println!("{} {what}", self.start.elapsed().as_millis());
    }
}

/// A `w`×`h` ARGB8888 shm buffer filled with `color` (0xAARRGGBB).
fn solid(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<App>,
    w: i32,
    h: i32,
    color: u32,
) -> wl_buffer::WlBuffer {
    filled(shm, qh, w, h, |_, _| color)
}

/// A `w`×`h` ARGB buffer with pixel (x, y) = `f(x, y)`.
fn filled(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<App>,
    w: i32,
    h: i32,
    f: impl Fn(i32, i32) -> u32,
) -> wl_buffer::WlBuffer {
    let len = (w * h * 4) as usize;
    // SAFETY: plain memfd_create with a static name.
    let fd = unsafe { libc::memfd_create(c"kde-probe".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create");
    // SAFETY: the fd was just created and is owned here.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut bytes = Vec::with_capacity(len);
    for y in 0..h {
        for x in 0..w {
            bytes.extend_from_slice(&f(x, y).to_le_bytes());
        }
    }
    std::io::Write::write_all(&mut &file, &bytes).expect("fill");
    let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    buffer
}

fn run_for(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    loop {
        queue.dispatch_pending(app).expect("dispatch");
        conn.flush().expect("flush");
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Some(guard) = queue.prepare_read() {
            let fd = conn.as_fd();
            let mut pfd = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().min(50) as i32;
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut pfd, 1, ms) } > 0 {
                let _ = guard.read();
            }
        }
    }
}

fn run_until(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    secs: f64,
    done: impl Fn(&App) -> bool,
) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !done(app) {
        if Instant::now() >= end {
            return false;
        }
        run_for(conn, queue, app, 0.01);
    }
    true
}

fn arg<T: std::str::FromStr>(args: &[String], i: usize, name: &str) -> T {
    args.get(i)
        .and_then(|a| a.parse().ok())
        .unwrap_or_else(|| panic!("argument {i} ({name}) missing or invalid"))
}

/// Attaches the test shadow to `surface` (a new shadow object, as
/// KWindowShadow does on every update).
fn attach_shadow(
    manager: &org_kde_kwin_shadow_manager::OrgKdeKwinShadowManager,
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<App>,
    surface: &wl_surface::WlSurface,
) -> org_kde_kwin_shadow::OrgKdeKwinShadow {
    let shadow = manager.create(surface, qh, ());
    shadow.attach_top_left(&solid(shm, qh, 20, 20, 0xffff0000));
    shadow.attach_top_right(&solid(shm, qh, 20, 20, 0xff00ff00));
    shadow.attach_bottom_right(&solid(shm, qh, 20, 20, 0xff0000ff));
    shadow.attach_bottom_left(&solid(shm, qh, 20, 20, 0xffffff00));
    shadow.attach_top(&solid(shm, qh, 1, 10, 0xffff00ff));
    shadow.attach_bottom(&solid(shm, qh, 1, 14, 0xffff00ff));
    shadow.attach_left(&solid(shm, qh, 8, 1, 0xff00ffff));
    shadow.attach_right(&solid(shm, qh, 12, 1, 0xff00ffff));
    shadow.set_left_offset(8.0);
    shadow.set_top_offset(10.0);
    shadow.set_right_offset(12.0);
    shadow.set_bottom_offset(14.0);
    shadow.commit();
    shadow
}

fn shadow(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let ssd = args.get(2).is_some_and(|a| a == "ssd");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
    let manager: org_kde_kwin_shadow_manager::OrgKdeKwinShadowManager = globals
        .bind(&qh, 2..=2, ())
        .expect("org_kde_kwin_shadow_manager");

    let surface = compositor.create_surface(&qh, ());
    let xdg = base.get_xdg_surface(&surface, &qh, 0);
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("kde-probe shadow".into());
    if ssd {
        let deco: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .expect("zxdg_decoration_manager_v1");
        let d = deco.get_toplevel_decoration(&toplevel, &qh, ());
        d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    app.surfaces.push((
        surface.clone(),
        solid(&shm, &qh, 200, 120, 0xff2060a0),
        false,
    ));
    attach_shadow(&manager, &shm, &qh, &surface);
    surface.commit();
    if !run_until(conn, queue, app, 3.0, |a| a.surfaces[0].2) {
        app.say("toplevel not configured");
        return;
    }

    let popup_surface = compositor.create_surface(&qh, ());
    let pxdg = base.get_xdg_surface(&popup_surface, &qh, 1);
    let positioner = base.create_positioner(&qh, ());
    positioner.set_size(100, 60);
    positioner.set_anchor_rect(50, 40, 1, 1);
    positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    let _popup = pxdg.get_popup(Some(&xdg), &positioner, &qh, ());
    app.surfaces.push((
        popup_surface.clone(),
        solid(&shm, &qh, 100, 60, 0xffa06020),
        false,
    ));
    attach_shadow(&manager, &shm, &qh, &popup_surface);
    popup_surface.commit();
    if !run_until(conn, queue, app, 3.0, |a| a.surfaces[1].2) {
        app.say("popup not configured");
        return;
    }
    app.say("mapped");
    run_for(conn, queue, app, secs);
    app.say("done");
}

/// Maps a 200x120 window titled `title`, server-side decorated if `ssd`;
/// returns its surface, xdg_surface and toplevel once configured.
fn map_toplevel(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    title: &str,
    ssd: bool,
    before_commit: impl FnOnce(&wl_surface::WlSurface, &xdg_toplevel::XdgToplevel),
) -> Option<(
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_toplevel::XdgToplevel,
)> {
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
    let surface = compositor.create_surface(&qh, ());
    let index = app.surfaces.len();
    let xdg = base.get_xdg_surface(&surface, &qh, index);
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title(title.into());
    if ssd {
        let deco: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .expect("zxdg_decoration_manager_v1");
        let d = deco.get_toplevel_decoration(&toplevel, &qh, ());
        d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    let buffer = app
        .next_buffer
        .take()
        .unwrap_or_else(|| solid(&shm, &qh, 200, 120, 0xff2060a0));
    app.surfaces.push((surface.clone(), buffer, false));
    before_commit(&surface, &toplevel);
    surface.commit();
    if !run_until(conn, queue, app, 3.0, |a| a.surfaces[index].2) {
        app.say("toplevel not configured");
        return None;
    }
    Some((surface, xdg, toplevel))
}

fn blur(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let ssd = args.get(2).is_some_and(|a| a == "ssd");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let manager: ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .expect("ext_background_effect_manager_v1");
    let stripes = |shift: i32| {
        move |x: i32, _: i32| {
            if ((x + shift) / 8) % 2 == 0 {
                0xff000000
            } else {
                0xffffffff
            }
        }
    };
    let at = |app: &App, what: &str| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64();
        app.say(&format!("{what} at {now:.3}"));
    };
    app.next_buffer = Some(filled(&shm, &qh, 400, 300, stripes(0)));
    let Some((below, _below_xdg, _below_top)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe blur below",
        false,
        |_, _| {},
    ) else {
        return;
    };
    app.next_buffer = Some(solid(&shm, &qh, 200, 120, 0));
    let Some((top, _xdg, _toplevel)) =
        map_toplevel(conn, queue, app, globals, "kde-probe blur", ssd, |s, _| {
            let effect = manager.get_background_effect(s, &qh, ());
            let region = compositor.create_region(&qh, ());
            region.add(0, 0, 100, 120);
            effect.set_blur_region(Some(&region));
            region.destroy();
        })
    else {
        return;
    };
    at(app, "mapped");
    run_for(conn, queue, app, 1.5);
    at(app, "top redraws");
    for _ in 0..10 {
        let b = solid(&shm, &qh, 200, 120, 0);
        top.attach(Some(&b), 0, 0);
        top.damage_buffer(0, 0, 200, 120);
        top.commit();
        run_for(conn, queue, app, 0.1);
    }
    run_for(conn, queue, app, 0.5);
    at(app, "stripes shift");
    let b = filled(&shm, &qh, 400, 300, stripes(4));
    below.attach(Some(&b), 0, 0);
    below.damage_buffer(0, 0, 400, 300);
    below.commit();
    run_for(conn, queue, app, secs);
    at(app, "done");
}

fn warp(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, globals: &GlobalList) {
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).expect("wl_seat");
    let pointer = seat.get_pointer(&qh, ());
    let warp: wp_pointer_warp_v1::WpPointerWarpV1 =
        globals.bind(&qh, 1..=1, ()).expect("wp_pointer_warp_v1");
    let Some((surface, _xdg, _toplevel)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe warp",
        false,
        |_, _| {},
    ) else {
        return;
    };
    app.say("mapped");
    if !run_until(conn, queue, app, 8.0, |a| a.enter.is_some()) {
        app.say("no enter");
        return;
    }
    let serial = app.enter.expect("entered");
    app.log_motion = true;
    app.say("warp with a wrong serial");
    warp.warp_pointer(&surface, &pointer, 10.0, 20.0, serial.wrapping_add(1000));
    run_for(conn, queue, app, 0.3);
    app.say("warp outside the surface");
    warp.warp_pointer(&surface, &pointer, 500.0, 20.0, serial);
    run_for(conn, queue, app, 0.3);
    app.say("warp to 10 20");
    warp.warp_pointer(&surface, &pointer, 10.0, 20.0, serial);
    run_for(conn, queue, app, 0.3);
    app.say("done");
}

fn keystate(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let qh = queue.handle();
    let k: org_kde_kwin_keystate::OrgKdeKwinKeystate = globals
        .bind(&qh, 5..=5, ())
        .expect("org_kde_kwin_keystate v5");
    app.say("fetch");
    k.fetchStates();
    run_for(conn, queue, app, secs);
    app.say("done");
}

fn pshell(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, globals: &GlobalList) {
    let qh = queue.handle();
    let shell: org_kde_plasma_shell::OrgKdePlasmaShell = globals
        .bind(&qh, 8..=8, ())
        .expect("org_kde_plasma_shell v8");
    let mut ps = None;
    let Some((surface, _xdg, _toplevel)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe pshell",
        false,
        |s, _| {
            let p = shell.get_surface(s, &qh, ());
            p.set_role(3);
            p.set_position(123, 77);
            p.set_skip_switcher(1);
            ps = Some(p);
        },
    ) else {
        return;
    };
    let ps = ps.expect("plasma surface");
    app.say("mapped");
    run_for(conn, queue, app, 1.0);
    ps.set_position(300, 200);
    app.say("position uncommitted");
    run_for(conn, queue, app, 0.3);
    surface.commit();
    app.say("position committed");
    run_for(conn, queue, app, 0.7);
    ps.set_role(0);
    app.say("role normal");
    run_for(conn, queue, app, 3.0);
    app.say("done");
}

fn pskip(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let name: String = arg(args, 1, "NAME");
    let skip: u32 = arg(args, 2, "SKIP");
    let secs: f64 = arg(args, 3, "SECS");
    let qh = queue.handle();
    let shell: org_kde_plasma_shell::OrgKdePlasmaShell = globals
        .bind(&qh, 8..=8, ())
        .expect("org_kde_plasma_shell v8");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let color = if skip == 1 { 0xff00c000 } else { 0xffc00000 };
    app.next_buffer = Some(solid(&shm, &qh, 200, 120, color));
    let title = format!("kde-probe {name}");
    let mut ps = None;
    let mapped = map_toplevel(conn, queue, app, globals, &title, false, |s, _| {
        let p = shell.get_surface(s, &qh, ());
        if skip == 1 {
            p.set_skip_taskbar(1);
            p.set_skip_switcher(1);
        }
        ps = Some(p);
    });
    let (Some(_), Some(ps)) = (mapped, ps) else {
        return;
    };
    app.say("mapped");
    if skip == 1 {
        // Shown again for its last second.
        run_for(conn, queue, app, secs - 1.0);
        ps.set_skip_taskbar(0);
        ps.set_skip_switcher(0);
        app.say("unskipped");
        run_for(conn, queue, app, 1.0);
    } else {
        run_for(conn, queue, app, secs);
    }
    app.say("done");
}

fn ptransient(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    app.next_buffer = Some(solid(&shm, &qh, 200, 120, 0xffc00000));
    let Some((_, _, main)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe main",
        false,
        |_, _| {},
    ) else {
        return;
    };
    app.say("mapped");
    app.next_buffer = Some(solid(&shm, &qh, 160, 100, 0xff00c000));
    let dialog = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe dialog",
        false,
        |_, t| t.set_parent(Some(&main)),
    );
    let Some((_, _, dialog)) = dialog else {
        return;
    };
    app.say("mapped");
    run_for(conn, queue, app, secs - 1.0);
    dialog.set_parent(None);
    app.say("untransient");
    run_for(conn, queue, app, 1.0);
    app.say("done");
}

/// Fills one plane of a linear dmabuf through a CPU mapping of its fd.
fn fill_plane(fd: std::os::fd::BorrowedFd<'_>, offset: u32, stride: u32, rows: u32, row: &[u8]) {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    // DMA_BUF_IOCTL_SYNC with DMA_BUF_SYNC_{START,END} | DMA_BUF_SYNC_WRITE.
    const SYNC: libc::c_ulong = 0x4008_6200;
    unsafe {
        let len = libc::lseek(raw, 0, libc::SEEK_END) as usize;
        let p = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            raw,
            0,
        );
        assert!(p != libc::MAP_FAILED, "mmap of the dmabuf");
        let mut flags: u64 = 2;
        libc::ioctl(raw, SYNC, &mut flags);
        for r in 0..rows {
            let at = (p as *mut u8).add((offset + r * stride) as usize);
            std::ptr::copy_nonoverlapping(row.as_ptr(), at, row.len());
        }
        flags = 4 | 2;
        libc::ioctl(raw, SYNC, &mut flags);
        libc::munmap(p, len);
    }
}

fn yuv(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    use smithay::backend::allocator::dmabuf::AsDmabuf;
    use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
    use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
    let node: String = arg(args, 1, "NODE");
    let coeff: String = arg(args, 2, "COEFF");
    let range: String = arg(args, 3, "RANGE");
    let qh = queue.handle();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&node)
        .expect("render node");
    let gbm = GbmDevice::new(smithay::utils::DeviceFd::from(std::os::fd::OwnedFd::from(
        file,
    )))
    .expect("GBM");
    // GBM allocates no NV12 on every driver; one linear R8 buffer holding
    // both planes (Y rows, then CbCr rows, the CbCr plane page-aligned at
    // 64 rows of a 64-byte-multiple stride) imports as NV12 everywhere.
    let mut alloc = GbmAllocator::new(gbm, GbmBufferFlags::LINEAR);
    let bo = alloc
        .create_buffer(64, 96, Fourcc::R8, &[Modifier::Linear])
        .expect("R8 buffer");
    let dmabuf = bo.export().expect("dmabuf export");
    let fd = dmabuf.handles().next().expect("a plane");
    let stride = dmabuf.strides().next().expect("a stride");
    let uv = stride * 64;
    app.say(&format!(
        "R8 64x96 stride {stride}, NV12 planes at 0 and {uv}"
    ));
    fill_plane(fd, 0, stride, 64, &[81u8; 64]);
    fill_plane(fd, uv, stride, 32, &[90u8, 240].repeat(32));
    let dm: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 =
        globals.bind(&qh, 3..=3, ()).expect("zwp_linux_dmabuf_v1");
    let params = dm.create_params(&qh, ());
    params.add(fd, 0, 0, stride, 0, 0);
    params.add(fd, 1, uv, stride, 0, 0);
    let buffer = params.create_immed(
        64,
        64,
        Fourcc::Nv12 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
        &qh,
        (),
    );
    app.next_buffer = Some(buffer);
    let repr = (coeff != "none").then(|| {
        use wp_color_representation_surface_v1::{Coefficients, Range};
        let m: wp_color_representation_manager_v1::WpColorRepresentationManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .expect("wp_color_representation_manager_v1");
        let c = match coeff.as_str() {
            "601" => Coefficients::Bt601,
            "709" => Coefficients::Bt709,
            _ => Coefficients::Bt2020,
        };
        let r = if range == "full" {
            Range::Full
        } else {
            Range::Limited
        };
        (m, c, r)
    });
    if map_toplevel(conn, queue, app, globals, "kde-probe yuv", false, |s, _| {
        if let Some((m, c, r)) = &repr {
            m.get_surface(s, &qh, ()).set_coefficients_and_range(*c, *r);
        }
    })
    .is_none()
    {
        return;
    }
    app.say("mapped");
    run_for(conn, queue, app, 3.0);
    app.say("done");
}

fn fixes(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, globals: &GlobalList) {
    let qh = queue.handle();
    let fixes: wl_fixes::WlFixes = globals.bind(&qh, 1..=1, ()).expect("wl_fixes");
    let second = conn.display().get_registry(&qh, ());
    queue.roundtrip(app).expect("roundtrip");
    app.say(&format!("second registry {}", second.id()));
    fixes.destroy_registry(&second);
    match queue.roundtrip(app) {
        Ok(_) => app.say("roundtrip after destroy_registry ok"),
        Err(e) => app.say(&format!("roundtrip failed: {e}")),
    }
    let third = conn.display().get_registry(&qh, ());
    match queue.roundtrip(app) {
        Ok(_) => app.say(&format!("new registry {} ok", third.id())),
        Err(e) => app.say(&format!("roundtrip failed: {e}")),
    }
}

fn slide(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, globals: &GlobalList) {
    let qh = queue.handle();
    let manager: org_kde_kwin_slide_manager::OrgKdeKwinSlideManager = globals
        .bind(&qh, 1..=1, ())
        .expect("org_kde_kwin_slide_manager");
    let mut slide = None;
    let Some((surface, _xdg, _toplevel)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe slide",
        false,
        |s, _| {
            let sl = manager.create(s, &qh, ());
            sl.set_location(org_kde_kwin_slide::Location::Top.into());
            sl.set_offset(12);
            sl.commit();
            slide = Some(sl);
        },
    ) else {
        return;
    };
    let slide = slide.expect("created");
    app.say("mapped");
    run_for(conn, queue, app, 0.3);
    let mut step = |app: &mut App, name: &str| {
        surface.commit();
        app.say(name);
        run_for(conn, queue, app, 0.3);
    };
    slide.set_location(org_kde_kwin_slide::Location::Bottom.into());
    step(app, "set_location bottom, no slide commit");
    slide.commit();
    step(app, "slide commit");
    slide.release();
    step(app, "release");
    let again = manager.create(&surface, &qh, ());
    again.set_location(org_kde_kwin_slide::Location::Left.into());
    again.set_offset(-1);
    again.commit();
    step(app, "new slide left -1");
    manager.unset(&surface);
    step(app, "unset");
    app.say("done");
}

fn palette(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let scheme: String = arg(args, 2, "SCHEME");
    let release: Option<f64> = args.get(3).and_then(|a| a.parse().ok());
    let qh = queue.handle();
    let manager: org_kde_kwin_server_decoration_palette_manager::OrgKdeKwinServerDecorationPaletteManager =
        globals.bind(&qh, 1..=1, ()).expect("org_kde_kwin_server_decoration_palette_manager");
    let mut palette = None;
    let mapped = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe palette",
        true,
        |surface, _| {
            let p = manager.create(surface, &qh, ());
            p.set_palette(scheme.clone());
            palette = Some(p);
        },
    );
    if mapped.is_none() {
        return;
    }
    app.say("mapped");
    let start = Instant::now();
    if let (Some(r), Some(p)) = (release, palette.take()) {
        run_for(conn, queue, app, r);
        p.release();
        app.say("released");
    }
    let left = secs - start.elapsed().as_secs_f64();
    run_for(conn, queue, app, left.max(0.0));
    app.say("done");
}

fn kdeco(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    use org_kde_kwin_server_decoration::Mode;
    let secs: f64 = arg(args, 1, "SECS");
    let mode = match arg::<String>(args, 2, "MODE").as_str() {
        "server" => Mode::Server,
        "client" => Mode::Client,
        _ => Mode::None,
    };
    let qh = queue.handle();
    let manager: org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager =
        globals
            .bind(&qh, 1..=1, ())
            .expect("org_kde_kwin_server_decoration_manager");
    let mut decoration = None;
    let mapped = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe kdeco",
        false,
        |surface, _| {
            let d = manager.create(surface, &qh, ());
            d.request_mode(mode.into());
            decoration = Some(d);
        },
    );
    if mapped.is_none() {
        return;
    }
    app.say("mapped");
    run_for(conn, queue, app, secs);
    if let Some(d) = decoration {
        d.release();
    }
    app.say("done");
}

fn tdrag(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let secs: f64 = arg(args, 1, "SECS");
    let mode: String = arg(args, 2, "MODE");
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).expect("wl_seat");
    let _pointer = seat.get_pointer(&qh, ());
    let ddm: wl_data_device_manager::WlDataDeviceManager = globals
        .bind(&qh, 3..=3, ())
        .expect("wl_data_device_manager");
    let device = ddm.get_data_device(&seat, &qh, ());
    let tdm: xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .expect("xdg_toplevel_drag_manager_v1");
    let Some((surface, _xdg, toplevel)) = map_toplevel(
        conn,
        queue,
        app,
        globals,
        "kde-probe tdrag",
        false,
        |_, _| {},
    ) else {
        return;
    };
    app.say("mapped");
    if !run_until(conn, queue, app, secs, |a| a.press.is_some()) {
        app.say("no press");
        return;
    }
    let Some((serial, (x, y))) = app.press else {
        return;
    };
    let source = ddm.create_data_source(&qh, ());
    source.offer("text/plain".into());
    source.set_actions(DndAction::Copy | DndAction::Move);
    let drag = tdm.get_xdg_toplevel_drag(&source, &qh, ());
    let mut _torn = None;
    if mode == "existing" {
        drag.attach(&toplevel, x as i32, y as i32);
        device.start_drag(Some(&source), &surface, None, serial);
    } else {
        device.start_drag(Some(&source), &surface, None, serial);
        run_for(conn, queue, app, 0.1);
        _torn = map_toplevel(
            conn,
            queue,
            app,
            globals,
            "kde-probe torn off",
            false,
            |_, t| drag.attach(t, 20, 20),
        );
    }
    app.say("dragging");
    if !run_until(conn, queue, app, secs, |a| a.drag_done) {
        app.say("drag never ended");
    }
    drag.destroy();
    app.say("drag destroyed");
    run_for(conn, queue, app, 1.0);
    app.say("done");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let conn = Connection::connect_to_env().expect("connect");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let mut app = App {
        start: Instant::now(),
        surfaces: Vec::new(),
        pointer: (0.0, 0.0),
        press: None,
        drag_done: false,
        next_buffer: None,
        enter: None,
        log_motion: false,
    };
    match args.first().map(String::as_str) {
        Some("shadow") => shadow(&conn, &mut queue, &mut app, &globals, &args),
        Some("palette") => palette(&conn, &mut queue, &mut app, &globals, &args),
        Some("tdrag") => tdrag(&conn, &mut queue, &mut app, &globals, &args),
        Some("slide") => slide(&conn, &mut queue, &mut app, &globals),
        Some("blur") => blur(&conn, &mut queue, &mut app, &globals, &args),
        Some("warp") => warp(&conn, &mut queue, &mut app, &globals),
        Some("keystate") => keystate(&conn, &mut queue, &mut app, &globals, &args),
        Some("pshell") => pshell(&conn, &mut queue, &mut app, &globals),
        Some("pskip") => pskip(&conn, &mut queue, &mut app, &globals, &args),
        Some("ptransient") => ptransient(&conn, &mut queue, &mut app, &globals, &args),
        Some("fixes") => fixes(&conn, &mut queue, &mut app, &globals),
        Some("yuv") => yuv(&conn, &mut queue, &mut app, &globals, &args),
        Some("kdeco") => kdeco(&conn, &mut queue, &mut app, &globals, &args),
        _ => {
            eprintln!("usage: see the header of examples/kde-probe.rs");
            std::process::exit(2);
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

delegate_noop!(App: wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(App: ignore xdg_popup::XdgPopup);
delegate_noop!(App: xdg_positioner::XdgPositioner);
delegate_noop!(App: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
delegate_noop!(App: org_kde_kwin_shadow_manager::OrgKdeKwinShadowManager);
delegate_noop!(App: org_kde_kwin_shadow::OrgKdeKwinShadow);
delegate_noop!(App: org_kde_kwin_slide_manager::OrgKdeKwinSlideManager);
delegate_noop!(App: org_kde_kwin_slide::OrgKdeKwinSlide);
delegate_noop!(App: ignore ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1);
delegate_noop!(App: ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1);
delegate_noop!(App: wl_region::WlRegion);
delegate_noop!(App: wp_pointer_warp_v1::WpPointerWarpV1);
delegate_noop!(App: org_kde_plasma_shell::OrgKdePlasmaShell);
delegate_noop!(App: ignore org_kde_plasma_surface::OrgKdePlasmaSurface);
delegate_noop!(App: wl_fixes::WlFixes);
delegate_noop!(App: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(App: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(App: ignore wp_color_representation_manager_v1::WpColorRepresentationManagerV1);
delegate_noop!(App: wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1);

impl Dispatch<org_kde_kwin_keystate::OrgKdeKwinKeystate, ()> for App {
    fn event(
        app: &mut App,
        _: &org_kde_kwin_keystate::OrgKdeKwinKeystate,
        event: org_kde_kwin_keystate::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let org_kde_kwin_keystate::Event::StateChanged { key, state } = event {
            app.say(&format!("key {key} state {state}"));
        }
    }
}

/// The second registry of `fixes`: counts the globals it announces.
impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        _: &mut App,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}
/// The protocol's modes come as plain numbers (its XML names no enum).
fn mode_name(mode: u32) -> &'static str {
    use org_kde_kwin_server_decoration::Mode;
    match Mode::try_from(mode) {
        Ok(Mode::Server) => "server",
        Ok(Mode::Client) => "client",
        Ok(Mode::None) => "none",
        _ => "unknown",
    }
}

impl Dispatch<org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager, ()>
    for App
{
    fn event(
        app: &mut App,
        _: &org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager,
        event: org_kde_kwin_server_decoration_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let org_kde_kwin_server_decoration_manager::Event::DefaultMode { mode } = event {
            // The manager's modes have the same values as the decoration's.
            app.say(&format!("default {}", mode_name(mode)));
        }
    }
}

impl Dispatch<org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration, ()> for App {
    fn event(
        app: &mut App,
        _: &org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
        event: org_kde_kwin_server_decoration::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let org_kde_kwin_server_decoration::Event::Mode { mode } = event {
            app.say(&format!("mode {}", mode_name(mode)));
        }
    }
}

delegate_noop!(App: org_kde_kwin_server_decoration_palette_manager::OrgKdeKwinServerDecorationPaletteManager);
delegate_noop!(App: org_kde_kwin_server_decoration_palette::OrgKdeKwinServerDecorationPalette);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore wl_data_offer::WlDataOffer);
delegate_noop!(App: xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1);
delegate_noop!(App: xdg_toplevel_drag_v1::XdgToplevelDragV1);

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
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                app.enter = Some(serial);
                app.pointer = (surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } if app.log_motion => {
                app.pointer = (surface_x, surface_y);
                app.say(&format!("motion {surface_x:.0} {surface_y:.0}"));
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => app.pointer = (surface_x, surface_y),
            wl_pointer::Event::Button {
                serial,
                button: 0x110,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if app.press.is_none() => {
                app.press = Some((serial, app.pointer));
                app.say(&format!(
                    "pressed {:.0} {:.0}",
                    app.pointer.0, app.pointer.1
                ));
            }
            _ => {}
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
        if let wl_data_device::Event::Enter { x, y, .. } = event {
            app.say(&format!("enter {x:.0} {y:.0}"));
        }
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_data_source::Event::Cancelled => {
                app.say("cancelled");
                app.drag_done = true;
            }
            wl_data_source::Event::DndDropPerformed => app.say("dropped"),
            wl_data_source::Event::DndFinished => {
                app.say("finished");
                app.drag_done = true;
            }
            _ => {}
        }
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

impl Dispatch<xdg_surface::XdgSurface, usize> for App {
    fn event(
        app: &mut App,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            let (surface, buffer, configured) = &mut app.surfaces[*index];
            surface.attach(Some(buffer), 0, 0);
            surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            surface.commit();
            *configured = true;
            app.say(&format!("configured {index}"));
        }
    }
}
