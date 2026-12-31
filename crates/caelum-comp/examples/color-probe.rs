//! `color-probe`: a wp_color_management_v1 test client. Not shipped; run it against a headless test
//! compositor.
//!
//! ```text
//! color-probe info                  the manager's supported lists, then the
//!                                   first output's description and a surface's
//!                                   preferred one (get_information)
//! color-probe paint RRGGBB PRIM TF SECS
//!                                   a 64x64 overlay at the top-left corner
//!                                   filled with RRGGBB, described as named
//!                                   primaries PRIM (srgb, display_p3, bt2020,
//!                                   ...) and transfer function TF (gamma22,
//!                                   srgb = compound_power_2_4, linear, pq,
//!                                   bt1886, hlg), or PRIM `none` for no
//!                                   description; kept SECS seconds
//! color-probe twice                 get_surface twice on one surface (the
//!                                   protocol error surface_exists)
//! color-probe tf-twice              set_tf_named twice (already_set)
//! ```
//!
//! Every line printed is `<ms since start> <event>`.

use std::os::fd::{AsFd, FromRawFd};
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1, wp_color_management_surface_feedback_v1,
    wp_color_management_surface_v1, wp_color_manager_v1, wp_image_description_creator_params_v1,
    wp_image_description_info_v1, wp_image_description_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use wp_color_manager_v1::{Primaries, TransferFunction};

struct App {
    start: Instant,
    /// The last description's state: None pending, Some(Ok(id)), Some(Err(cause)).
    desc: Option<Result<u64, String>>,
    info_done: bool,
    configured: bool,
    framed: bool,
}

impl App {
    fn say(&self, s: &str) {
        println!("{} {s}", self.start.elapsed().as_millis());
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
        if Instant::now() > end {
            return false;
        }
        conn.flush().ok();
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut pfd = [libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(pfd.as_mut_ptr(), 1, 50) };
            if pfd[0].revents & libc::POLLIN != 0
                && let Err(e) = guard.read()
            {
                app.say(&format!("connection: {e}"));
                return false;
            }
        }
        if let Err(e) = queue.dispatch_pending(app) {
            app.say(&format!("dispatch: {e}"));
            if let Some(err) = conn.protocol_error() {
                app.say(&format!(
                    "protocol error {} on {}: {}",
                    err.code, err.object_interface, err.message
                ));
            }
            return false;
        }
    }
    true
}

/// A `w`×`h` XRGB8888 shm buffer filled with `color` (0xRRGGBB).
fn solid_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<App>,
    w: i32,
    h: i32,
    color: u32,
) -> wl_buffer::WlBuffer {
    let len = (w * h * 4) as usize;
    // SAFETY: plain memfd_create with a static name.
    let fd = unsafe { libc::memfd_create(c"color-probe".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create");
    // SAFETY: the fd was just created and is owned here.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut bytes = Vec::with_capacity(len);
    for _ in 0..(w * h) {
        bytes.extend_from_slice(&color.to_le_bytes());
    }
    std::io::Write::write_all(&mut &file, &bytes).expect("fill");
    let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
    pool.destroy();
    buffer
}

fn primaries(name: &str) -> Primaries {
    match name {
        "srgb" => Primaries::Srgb,
        "pal_m" => Primaries::PalM,
        "pal" => Primaries::Pal,
        "ntsc" => Primaries::Ntsc,
        "generic_film" => Primaries::GenericFilm,
        "bt2020" => Primaries::Bt2020,
        "cie1931_xyz" => Primaries::Cie1931Xyz,
        "dci_p3" => Primaries::DciP3,
        "display_p3" => Primaries::DisplayP3,
        "adobe_rgb" => Primaries::AdobeRgb,
        _ => panic!("unknown primaries {name}"),
    }
}

fn tf(name: &str) -> TransferFunction {
    match name {
        "gamma22" => TransferFunction::Gamma22,
        "srgb" => TransferFunction::CompoundPower24,
        "linear" => TransferFunction::ExtLinear,
        "pq" => TransferFunction::St2084Pq,
        "bt1886" => TransferFunction::Bt1886,
        "hlg" => TransferFunction::Hlg,
        _ => panic!("unknown transfer function {name}"),
    }
}

/// Waits for the current description to be ready or failed.
fn await_desc(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App) -> bool {
    app.desc = None;
    run_until(conn, queue, app, 3.0, |a| a.desc.is_some())
}

/// Prints the description's information.
fn print_info(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    what: &str,
    desc: &wp_image_description_v1::WpImageDescriptionV1,
) {
    if !await_desc(conn, queue, app) {
        app.say(&format!("{what}: no answer"));
        return;
    }
    match app.desc.clone() {
        Some(Ok(id)) => app.say(&format!("{what}: ready id={id}")),
        Some(Err(e)) => {
            app.say(&format!("{what}: failed {e}"));
            return;
        }
        None => {}
    }
    app.info_done = false;
    desc.get_information(&queue.handle(), what.to_owned());
    run_until(conn, queue, app, 3.0, |a| a.info_done);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY");
    let (globals, mut queue): (GlobalList, EventQueue<App>) =
        registry_queue_init(&conn).expect("registry");
    let qh = queue.handle();
    let mut app = App {
        start: Instant::now(),
        desc: None,
        info_done: false,
        configured: false,
        framed: false,
    };
    let cm: wp_color_manager_v1::WpColorManagerV1 =
        globals.bind(&qh, 1..=3, ()).expect("wp_color_manager_v1");
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
    // The supported lists arrive before `done`.
    queue.roundtrip(&mut app).expect("roundtrip");
    match args.first().map(String::as_str) {
        Some("info") => {
            let output: wl_output::WlOutput = globals.bind(&qh, 1..=4, ()).expect("wl_output");
            let cmo = cm.get_output(&output, &qh, ());
            let desc = cmo.get_image_description(&qh, ());
            print_info(&conn, &mut queue, &mut app, "output", &desc);
            let surface = compositor.create_surface(&qh, ());
            let fb = cm.get_surface_feedback(&surface, &qh, ());
            let desc = fb.get_preferred(&qh, ());
            print_info(&conn, &mut queue, &mut app, "preferred", &desc);
            let creator = cm.create_parametric_creator(&qh, ());
            creator.set_primaries_named(Primaries::DisplayP3);
            creator.set_tf_named(TransferFunction::Gamma22);
            creator.set_luminances(2000, 80, 80);
            let desc = creator.create(&qh, ());
            print_info(&conn, &mut queue, &mut app, "display_p3", &desc);
            let creator = cm.create_parametric_creator(&qh, ());
            creator.set_primaries(0, 0, 0, 0, 0, 0, 0, 0);
            creator.set_tf_named(TransferFunction::Gamma22);
            let desc = creator.create(&qh, ());
            print_info(&conn, &mut queue, &mut app, "zero-primaries", &desc);
        }
        Some("paint") => {
            let color = u32::from_str_radix(&args[1], 16).expect("RRGGBB");
            let prim = args[2].as_str();
            let tf_name = args.get(3).map_or("gamma22", String::as_str);
            let secs: f64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(3.0);
            let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
            let layers: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
                globals.bind(&qh, 1..=4, ()).expect("layer shell");
            let surface = compositor.create_surface(&qh, ());
            let layer = layers.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "color-probe".into(),
                &qh,
                (),
            );
            layer.set_size(64, 64);
            layer.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left,
            );
            layer.set_exclusive_zone(-1);
            if prim != "none" {
                let creator = cm.create_parametric_creator(&qh, ());
                creator.set_primaries_named(primaries(prim));
                creator.set_tf_named(tf(tf_name));
                let desc = creator.create(&qh, ());
                if !await_desc(&conn, &mut queue, &mut app) {
                    app.say("description: no answer");
                    return;
                }
                app.say(&format!("description {prim} {tf_name}: {:?}", app.desc));
                let cms = cm.get_surface(&surface, &qh, ());
                cms.set_image_description(&desc, wp_color_manager_v1::RenderIntent::Perceptual);
                desc.destroy();
            }
            surface.commit();
            if !run_until(&conn, &mut queue, &mut app, 3.0, |a| a.configured) {
                app.say("no configure");
                return;
            }
            surface.attach(Some(&solid_buffer(&shm, &qh, 64, 64, color)), 0, 0);
            surface.damage_buffer(0, 0, 64, 64);
            surface.frame(&qh, ());
            surface.commit();
            if run_until(&conn, &mut queue, &mut app, 3.0, |a| a.framed) {
                app.say("painted");
            }
            run_until(&conn, &mut queue, &mut app, secs, |_| false);
            app.say("done");
        }
        Some("twice") => {
            let surface = compositor.create_surface(&qh, ());
            let _a = cm.get_surface(&surface, &qh, ());
            let _b = cm.get_surface(&surface, &qh, ());
            run_until(&conn, &mut queue, &mut app, 1.0, |_| false);
        }
        Some("tf-twice") => {
            let creator = cm.create_parametric_creator(&qh, ());
            creator.set_tf_named(TransferFunction::Gamma22);
            creator.set_tf_named(TransferFunction::Gamma22);
            run_until(&conn, &mut queue, &mut app, 1.0, |_| false);
        }
        _ => eprintln!("usage: color-probe info | paint RRGGBB PRIM TF SECS | twice | tf-twice"),
    }
}

impl Dispatch<wp_color_manager_v1::WpColorManagerV1, ()> for App {
    fn event(
        app: &mut App,
        _: &wp_color_manager_v1::WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use wp_color_manager_v1::Event;
        let line = match event {
            Event::SupportedIntent { render_intent } => format!("intent {render_intent:?}"),
            Event::SupportedFeature { feature } => format!("feature {feature:?}"),
            Event::SupportedTfNamed { tf } => format!("tf {tf:?}"),
            Event::SupportedPrimariesNamed { primaries } => format!("primaries {primaries:?}"),
            Event::Done => "manager done".into(),
            _ => return,
        };
        app.say(&line);
    }
}

impl Dispatch<wp_image_description_v1::WpImageDescriptionV1, ()> for App {
    fn event(
        app: &mut App,
        _: &wp_image_description_v1::WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use wp_image_description_v1::Event;
        app.desc = match event {
            Event::Ready2 {
                identity_hi,
                identity_lo,
            } => Some(Ok((u64::from(identity_hi) << 32) | u64::from(identity_lo))),
            Event::Ready { identity } => Some(Ok(u64::from(identity))),
            Event::Failed { cause, msg } => Some(Err(format!("{cause:?}: {msg}"))),
            _ => return,
        };
    }
}

impl Dispatch<wp_image_description_info_v1::WpImageDescriptionInfoV1, String> for App {
    fn event(
        app: &mut App,
        _: &wp_image_description_info_v1::WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        what: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use wp_image_description_info_v1::Event;
        let line = match event {
            Event::Primaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => format!("primaries {r_x},{r_y} {g_x},{g_y} {b_x},{b_y} {w_x},{w_y}"),
            Event::PrimariesNamed { primaries } => format!("primaries_named {primaries:?}"),
            Event::TargetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => format!("target_primaries {r_x},{r_y} {g_x},{g_y} {b_x},{b_y} {w_x},{w_y}"),
            Event::TfNamed { tf } => format!("tf_named {tf:?}"),
            Event::Luminances {
                min_lum,
                max_lum,
                reference_lum,
            } => format!("luminances {min_lum} {max_lum} {reference_lum}"),
            Event::TargetLuminance { min_lum, max_lum } => {
                format!("target_luminance {min_lum} {max_lum}")
            }
            Event::TargetMaxCll { max_cll } => format!("target_max_cll {max_cll}"),
            Event::TargetMaxFall { max_fall } => format!("target_max_fall {max_fall}"),
            Event::Done => {
                app.info_done = true;
                "info done".into()
            }
            _ => return,
        };
        app.say(&format!("{what}: {line}"));
    }
}

impl Dispatch<wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1, ()>
    for App
{
    fn event(
        app: &mut App,
        _: &wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
        event: wp_color_management_surface_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_color_management_surface_feedback_v1::Event::PreferredChanged2 {
            identity_hi,
            identity_lo,
        } = event
        {
            app.say(&format!(
                "preferred_changed2 {}",
                (u64::from(identity_hi) << 32) | u64::from(identity_lo)
            ));
        }
    }
}

impl Dispatch<wp_color_management_output_v1::WpColorManagementOutputV1, ()> for App {
    fn event(
        app: &mut App,
        _: &wp_color_management_output_v1::WpColorManagementOutputV1,
        event: wp_color_management_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_color_management_output_v1::Event::ImageDescriptionChanged = event {
            app.say("output image_description_changed");
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        app: &mut App,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            app.configured = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut App,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            app.framed = true;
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

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_output::WlOutput);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(App: wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1);
delegate_noop!(App: wp_color_management_surface_v1::WpColorManagementSurfaceV1);
