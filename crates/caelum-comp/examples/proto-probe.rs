//! `proto-probe`: a Wayland test client for the protocols in
//! `src/protocols/` that no installed tool exercises. Not shipped; run it
//! against a headless test compositor.
//!
//! ```text
//! proto-probe globals               print every global's interface and version, sorted
//! proto-probe idle MS SECS          print idled/resumed of an idle notification
//! proto-probe input-idle MS SECS    the same with get_input_idle_notification
//! proto-probe lock SECS unlock|die  lock (red lock surfaces), hold, then unlock or exit
//! proto-probe toplevels SECS [VERB TITLE]
//!                                   print both window lists; VERB (activate, close,
//!                                   maximize, minimize, fullscreen) the wlr handle
//!                                   titled TITLE once it is known
//! proto-probe screencopy OUT.ppm N [cursor]
//!                                   wlr-screencopy of the first output into shm: frame 0
//!                                   written to OUT.ppm, then N-1 copy_with_damage frames,
//!                                   each printed with its damage; the last one written
//!                                   to OUT-last.ppm; both with their alpha range
//! proto-probe constrain SECS lock|confine|none
//!                                   map a 400x300 window, lock or confine the pointer
//!                                   on it, print pointer, relative and constraint events
//! proto-probe token SECS FILE [nowindow]
//!                                   map window "probe-a", create an activation token once
//!                                   it has the keyboard, write it to FILE
//! proto-probe activate SECS FILE WAIT
//!                                   map window "probe-b", after WAIT s activate it with the
//!                                   token in FILE
//! proto-probe heads [KEY=VALUE...] print the wlr-output-management heads; with
//!                                   scale=, x=, y=, transform=0|90|180|270|flipped[-90|-180|-270], mode=WxH@mHz
//!                                   or disable, apply that to the first head, then print
//!                                   the result and the heads again
//! proto-probe fifo N                map a window, commit N updates at once, each with
//!                                   set_barrier + wait_barrier, print their presentation
//! proto-probe ime SECS              be the seat's input method (input-method-v2) for SECS
//! proto-probe inhibit SECS          map window "probe-inhibit", inhibit the compositor's
//!                                   shortcuts on it, print the inhibitor's and key events
//! proto-probe cursor SECS SHAPE     map window "probe-cursor" and set the cursor-shape-v1
//!                                   SHAPE (wait, progress, default) whenever the pointer
//!                                   enters it
//! proto-probe dialog SECS           map "probe-parent", then its xdg-dialog child
//!                                   "probe-dialog", modal for SECS, then not modal for SECS
//! proto-probe tearing N MS [vsync]  map a fullscreen window asking for async presentation
//!                                   (tearing-control; `vsync`: no hint), commit N updates
//!                                   MS ms apart, each with presentation feedback; print
//!                                   each update's flags and commit-to-feedback time, and
//!                                   a summary line
//! proto-probe commit-timing N OFFSET_US [queued|hidden|invalid|tearing]
//!                                   commit-timing: map a window, learn the vblank grid
//!                                   from 40 updates, then commit N updates 20 ms apart,
//!                                   each timed for a vblank at least two refreshes ahead
//!                                   plus OFFSET_US (0: exactly on it), waiting for each;
//!                                   print target, presentation and whether it was the
//!                                   first vblank at or after the target. `queued`: all N
//!                                   at once, 2 refreshes apart. `hidden`: an unmapped
//!                                   surface, N updates due 1 ms apart, print the gaps
//!                                   between their buffers' releases. `invalid`:
//!                                   tv_nsec = 10⁹. `tearing`: fullscreen with the async
//!                                   hint, presentation checked to be after the target
//! ```
//!
//! Every line printed is `<ms since start> <event>`, so a test can check
//! both order and timing.

use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1, ext_idle_notifier_v1,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};

use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1, ext_foreign_toplevel_list_v1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};

use wayland_client::protocol::wl_pointer;
use wayland_protocols::wp::commit_timing::v1::client::{
    wp_commit_timer_v1, wp_commit_timing_manager_v1,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fifo::v1::client::{wp_fifo_manager_v1, wp_fifo_v1};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::wp::tearing_control::v1::client::{
    wp_tearing_control_manager_v1, wp_tearing_control_v1,
};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1, xdg_wm_dialog_v1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1, zwlr_output_configuration_v1, zwlr_output_head_v1,
    zwlr_output_manager_v1, zwlr_output_mode_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

type LockSurface = ext_session_lock_surface_v1::ExtSessionLockSurfaceV1;
type WlrHandle = zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1;
type ExtHandle = ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;

/// What a window-list handle has reported so far.
#[derive(Default, Clone)]
struct Listed {
    title: String,
    app_id: String,
    states: Vec<u32>,
    outputs: i32,
    identifier: String,
}

struct App {
    start: Instant,
    shm: Option<wl_shm::WlShm>,
    lock_surfaces: Vec<(LockSurface, wl_surface::WlSurface)>,
    wlr: Vec<(WlrHandle, Listed)>,
    ext: Vec<(ExtHandle, Listed)>,
    /// (verb, title) to apply to a wlr handle once.
    pending: Option<(String, String)>,
    seat: Option<wl_seat::WlSeat>,
    shot: Shot,
    /// The window's surface and the buffer to attach at its first configure.
    window: Option<(wl_surface::WlSurface, wl_buffer::WlBuffer)>,
    keyboard_entered: bool,
    configured: bool,
    token: Option<String>,
    heads: Vec<zwlr_output_head_v1::ZwlrOutputHeadV1>,
    modes: Vec<(zwlr_output_mode_v1::ZwlrOutputModeV1, i32, i32, i32)>,
    serial: Option<u32>,
    outcome: Option<&'static str>,
    /// The shape to set when the pointer enters (`cursor`).
    cursor: Option<(
        wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
        wp_cursor_shape_device_v1::Shape,
    )>,
    /// When each presentation-feedback update (numbered from 1) was committed.
    committed: Vec<Instant>,
    /// Updates presented, presented with the vsync flag, discarded.
    presented: u32,
    vsync: u32,
    discarded: u32,
    feedback: Vec<Feedback>,
    /// Tagged buffers released, and when.
    released: Vec<(u32, Instant)>,
}

/// A feedback event: update, presentation time and refresh (`None`:
/// discarded), when it arrived.
type Feedback = (u32, Option<(Duration, u32)>, Instant);

/// One screencopy frame's events.
#[derive(Default)]
struct Shot {
    /// (format, width, height, stride) of the shm buffer offered.
    shm: Option<(wl_shm::Format, u32, u32, u32)>,
    dmabuf: bool,
    buffer_done: bool,
    damage: Vec<(u32, u32, u32, u32)>,
    ready: bool,
    failed: bool,
}

impl App {
    fn wlr_entry(&mut self, h: &WlrHandle) -> &mut Listed {
        if let Some(i) = self.wlr.iter().position(|(x, _)| x == h) {
            return &mut self.wlr[i].1;
        }
        self.wlr.push((h.clone(), Listed::default()));
        &mut self.wlr.last_mut().expect("pushed").1
    }

    fn ext_entry(&mut self, h: &ExtHandle) -> &mut Listed {
        if let Some(i) = self.ext.iter().position(|(x, _)| x == h) {
            return &mut self.ext[i].1;
        }
        self.ext.push((h.clone(), Listed::default()));
        &mut self.ext.last_mut().expect("pushed").1
    }
}

impl Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                app.wlr_entry(&toplevel);
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => app.say("wlr finished"),
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (WlrHandle, ()),
    ]);
}

impl Dispatch<WlrHandle, ()> for App {
    fn event(
        app: &mut Self,
        h: &WlrHandle,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event as E;
        match event {
            E::Title { title } => app.wlr_entry(h).title = title,
            E::AppId { app_id } => app.wlr_entry(h).app_id = app_id,
            E::OutputEnter { .. } => app.wlr_entry(h).outputs += 1,
            E::OutputLeave { .. } => app.wlr_entry(h).outputs -= 1,
            E::State { state } => {
                app.wlr_entry(h).states = state
                    .chunks_exact(4)
                    .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
            }
            E::Done => {
                let l = app.wlr_entry(h).clone();
                app.say(&format!(
                    "wlr done title={:?} app_id={:?} states={:?} outputs={}",
                    l.title, l.app_id, l.states, l.outputs
                ));
                if app.pending.as_ref().is_some_and(|(_, t)| *t == l.title) {
                    let (verb, _) = app.pending.take().expect("checked");
                    match verb.as_str() {
                        "close" => h.close(),
                        "activate" => h.activate(app.seat.as_ref().expect("seat")),
                        "maximize" => h.set_maximized(),
                        "minimize" => h.set_minimized(),
                        "fullscreen" => h.set_fullscreen(None),
                        _ => {}
                    }
                    app.say(&format!("sent {verb}"));
                }
            }
            E::Closed => {
                let title = app.wlr_entry(h).title.clone();
                app.wlr.retain(|(x, _)| x != h);
                app.say(&format!("wlr closed title={title:?}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            app.ext_entry(&toplevel);
        }
    }

    wayland_client::event_created_child!(App, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtHandle, ()),
    ]);
}

impl Dispatch<ExtHandle, ()> for App {
    fn event(
        app: &mut Self,
        h: &ExtHandle,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_foreign_toplevel_handle_v1::Event as E;
        match event {
            E::Title { title } => app.ext_entry(h).title = title,
            E::AppId { app_id } => app.ext_entry(h).app_id = app_id,
            E::Identifier { identifier } => app.ext_entry(h).identifier = identifier,
            E::Done => {
                let l = app.ext_entry(h).clone();
                app.say(&format!(
                    "ext done title={:?} app_id={:?} identifier={}",
                    l.title, l.app_id, l.identifier
                ));
            }
            E::Closed => {
                let title = app.ext_entry(h).title.clone();
                app.ext.retain(|(x, _)| x != h);
                app.say(&format!("ext closed title={title:?}"));
            }
            _ => {}
        }
    }
}

impl App {
    fn say(&self, what: &str) {
        println!("{} {what}", self.start.elapsed().as_millis());
    }
}

/// A `w`×`h` XRGB8888 shm buffer filled with `color` (0xRRGGBB).
fn solid_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<App>,
    w: i32,
    h: i32,
    color: u32,
) -> wl_buffer::WlBuffer {
    use std::os::fd::FromRawFd;
    let len = (w * h * 4) as usize;
    // SAFETY: plain memfd_create with a static name.
    let fd = unsafe { libc::memfd_create(c"probe".as_ptr(), libc::MFD_CLOEXEC) };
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

/// Binds every advertised `wl_output`.
fn outputs(globals: &GlobalList, qh: &QueueHandle<App>) -> Vec<wl_output::WlOutput> {
    globals
        .contents()
        .clone_list()
        .into_iter()
        .filter(|g| g.interface == "wl_output")
        .map(|g| globals.registry().bind(g.name, 1, qh, ()))
        .collect()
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

delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer);

impl Dispatch<wl_buffer::WlBuffer, u32> for App {
    fn event(
        app: &mut App,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_buffer::Event::Release = event {
            app.released.push((*tag, Instant::now()));
        }
    }
}
delegate_noop!(App: wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_output::WlOutput);
delegate_noop!(App: ext_idle_notifier_v1::ExtIdleNotifierV1);
delegate_noop!(App: ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(App: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(App: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(App: xdg_activation_v1::XdgActivationV1);
delegate_noop!(App: zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1);

impl Dispatch<zwlr_output_manager_v1::ZwlrOutputManagerV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwlr_output_manager_v1::ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => app.heads.push(head),
            zwlr_output_manager_v1::Event::Done { serial } => {
                app.say(&format!("done serial={serial}"));
                app.serial = Some(serial);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwlr_output_manager_v1::ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (zwlr_output_head_v1::ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<zwlr_output_head_v1::ZwlrOutputHeadV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwlr_output_head_v1::ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use zwlr_output_head_v1::Event as E;
        match event {
            E::Name { name } => app.say(&format!("head name={name}")),
            E::Description { description } => app.say(&format!("head description={description}")),
            E::Mode { mode } => app.modes.push((mode, 0, 0, 0)),
            E::Enabled { enabled } => app.say(&format!("head enabled={enabled}")),
            E::CurrentMode { mode } => {
                if let Some((_, w, h, r)) = app.modes.iter().find(|(m, ..)| m == &mode) {
                    app.say(&format!("head current_mode={w}x{h}@{r}"));
                }
            }
            E::Position { x, y } => app.say(&format!("head position={x},{y}")),
            E::Transform { transform } => app.say(&format!("head transform={transform:?}")),
            E::Scale { scale } => app.say(&format!("head scale={scale}")),
            E::AdaptiveSync { state } => app.say(&format!("head adaptive_sync={state:?}")),
            E::Finished => app.say("head finished"),
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwlr_output_head_v1::ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (zwlr_output_mode_v1::ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<zwlr_output_mode_v1::ZwlrOutputModeV1, ()> for App {
    fn event(
        app: &mut App,
        mode: &zwlr_output_mode_v1::ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let Some(entry) = app.modes.iter_mut().find(|(m, ..)| m == mode) else {
            return;
        };
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                entry.1 = width;
                entry.2 = height;
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => {
                entry.3 = refresh;
                let (w, h, r) = (entry.1, entry.2, entry.3);
                app.say(&format!("mode {w}x{h}@{r}"));
            }
            zwlr_output_mode_v1::Event::Preferred => app.say("mode preferred"),
            _ => {}
        }
    }
}

impl Dispatch<zwlr_output_configuration_v1::ZwlrOutputConfigurationV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwlr_output_configuration_v1::ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let outcome = match event {
            zwlr_output_configuration_v1::Event::Succeeded => "succeeded",
            zwlr_output_configuration_v1::Event::Failed => "failed",
            zwlr_output_configuration_v1::Event::Cancelled => "cancelled",
            _ => return,
        };
        app.say(&format!("configuration {outcome}"));
        app.outcome = Some(outcome);
    }
}
delegate_noop!(App: wp_fifo_manager_v1::WpFifoManagerV1);
delegate_noop!(App: wp_tearing_control_manager_v1::WpTearingControlManagerV1);
delegate_noop!(App: wp_tearing_control_v1::WpTearingControlV1);
delegate_noop!(App: wp_fifo_v1::WpFifoV1);
delegate_noop!(App: zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(App: ignore zwp_input_method_v2::ZwpInputMethodV2);
delegate_noop!(App: wp_commit_timing_manager_v1::WpCommitTimingManagerV1);
delegate_noop!(App: wp_commit_timer_v1::WpCommitTimerV1);
delegate_noop!(App: ignore wp_presentation::WpPresentation);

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
            app.say(&format!("token {token}"));
            app.token = Some(token);
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, u32> for App {
    fn event(
        app: &mut App,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        n: &u32,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        // Time since the update's commit, when the caller recorded it.
        let since = app
            .committed
            .get(*n as usize - 1)
            .map(|c| format!(" {:.2} ms after commit", c.elapsed().as_secs_f64() * 1000.0))
            .unwrap_or_default();
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                flags,
                ..
            } => {
                let flags = match flags {
                    wayland_client::WEnum::Value(k) => k,
                    wayland_client::WEnum::Unknown(_) => wp_presentation_feedback::Kind::empty(),
                };
                app.presented += 1;
                if flags.contains(wp_presentation_feedback::Kind::Vsync) {
                    app.vsync += 1;
                }
                let at =
                    Duration::new((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo), tv_nsec);
                app.feedback.push((*n, Some((at, refresh)), Instant::now()));
                app.say(&format!(
                    "update {n} presented at {}.{:06} flags {flags:?}{since}",
                    tv_sec_lo,
                    tv_nsec / 1000
                ))
            }
            wp_presentation_feedback::Event::Discarded => {
                app.discarded += 1;
                app.feedback.push((*n, None, Instant::now()));
                app.say(&format!("update {n} discarded{since}"))
            }
            _ => {}
        }
    }
}

/// Maps a 400x300 window titled `title` and waits for its first configure.
fn map_window(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    title: &str,
    color: u32,
) -> (wl_surface::WlSurface, wl_shm::WlShm) {
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
    let surface = compositor.create_surface(&qh, ());
    let xdg = base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title(title.into());
    app.window = Some((surface.clone(), solid_buffer(&shm, &qh, 400, 300, color)));
    surface.commit();
    run_until(conn, queue, app, 3.0, |a| a.configured);
    (surface, shm)
}
delegate_noop!(App: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(App: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: xdg_wm_dialog_v1::XdgWmDialogV1);
delegate_noop!(App: xdg_dialog_v1::XdgDialogV1);
delegate_noop!(App: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(App: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);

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

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        app: &mut App,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            if let Some((surface, buffer)) = &app.window {
                surface.attach(Some(buffer), 0, 0);
                surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
                surface.commit();
            }
            app.configured = true;
            app.say("configured");
        }
    }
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
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some((device, shape)) = &app.cursor {
                    device.set_shape(serial, *shape);
                }
                app.say(&format!("pointer-enter {surface_x:.0},{surface_y:.0}"))
            }
            wl_pointer::Event::Leave { .. } => app.say("pointer-leave"),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => app.say(&format!("motion {surface_x:.0},{surface_y:.0}")),
            wl_pointer::Event::Button { button, state, .. } => {
                app.say(&format!("button {button} {state:?}"))
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event {
            app.say(&format!("relative {dx:.0},{dy:.0}"));
        }
    }
}

delegate_noop!(App: zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);

impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => app.say("inhibitor active"),
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => app.say("inhibitor inactive"),
            _ => {}
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => app.say("locked"),
            zwp_locked_pointer_v1::Event::Unlocked => app.say("unlocked"),
            _ => {}
        }
    }
}

impl Dispatch<zwp_confined_pointer_v1::ZwpConfinedPointerV1, ()> for App {
    fn event(
        app: &mut App,
        _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => app.say("confined"),
            zwp_confined_pointer_v1::Event::Unconfined => app.say("unconfined"),
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event as E;
        match event {
            E::Buffer {
                format: wayland_client::WEnum::Value(f),
                width,
                height,
                stride,
            } => {
                app.shot.shm.get_or_insert((f, width, height, stride));
            }
            E::LinuxDmabuf { .. } => app.shot.dmabuf = true,
            E::BufferDone => app.shot.buffer_done = true,
            E::Damage {
                x,
                y,
                width,
                height,
            } => app.shot.damage.push((x, y, width, height)),
            E::Ready { .. } => app.shot.ready = true,
            E::Failed => app.shot.failed = true,
            _ => {}
        }
    }
}

/// Dispatches until `done(app)` or `secs` pass; false on timeout.
fn run_until(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    secs: f64,
    done: fn(&App) -> bool,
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

/// `CLOCK_MONOTONIC` now, the presentation clock.
fn monotonic() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write into.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn set_target(timer: &wp_commit_timer_v1::WpCommitTimerV1, t: Duration) {
    let secs = t.as_secs();
    timer.set_timestamp((secs >> 32) as u32, secs as u32, t.subsec_nanos());
}

/// The first vblank at or after `t` on the grid through `last`.
fn vblank_at_or_after(last: Duration, refresh: u32, t: Duration) -> Duration {
    let p = u128::from(refresh.max(1));
    let k = t.saturating_sub(last).as_nanos().div_ceil(p);
    last + Duration::from_nanos((k * p) as u64)
}

fn ms_since(base: Duration, t: Duration) -> f64 {
    (t.as_nanos() as f64 - base.as_nanos() as f64) / 1e6
}

/// commit-timing test: see the module comment.
fn commit_timing(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    let n: u32 = arg(args, 1, "N");
    let offset_us: i64 = arg(args, 2, "OFFSET_US");
    let mode = args.get(3).map(String::as_str).unwrap_or("");
    let qh = queue.handle();
    let presentation: wp_presentation::WpPresentation =
        globals.bind(&qh, 1..=2, ()).expect("wp_presentation");
    let timing: wp_commit_timing_manager_v1::WpCommitTimingManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .expect("wp_commit_timing_manager_v1");
    let (surface, shm) = if mode == "hidden" || mode == "invalid" {
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        (compositor.create_surface(&qh, ()), shm)
    } else if mode == "tearing" {
        // Fullscreen with the async hint: shown when composed, no grid.
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
        let tearing: wp_tearing_control_manager_v1::WpTearingControlManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .expect("wp_tearing_control_manager_v1");
        let surface = compositor.create_surface(&qh, ());
        let xdg = base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_title("probe-commit-timing".into());
        toplevel.set_fullscreen(None);
        app.window = Some((surface.clone(), solid_buffer(&shm, &qh, 400, 300, 0x304050)));
        let control = tearing.get_tearing_control(&surface, &qh, ());
        control.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
        surface.commit();
        run_until(conn, queue, app, 3.0, |a| a.configured);
        (surface, shm)
    } else {
        map_window(conn, queue, app, globals, "probe-commit-timing", 0x304050)
    };
    let timer = timing.get_timer(&surface, &qh, ());
    let buffers: Vec<_> = (0..4)
        .map(|i| solid_buffer(&shm, &qh, 400, 300, 0x405060 + 0x101010 * i))
        .collect();
    let update = |i: u32, t: Option<Duration>| {
        if let Some(t) = t {
            set_target(&timer, t);
        }
        surface.attach(Some(&buffers[i as usize % buffers.len()]), 0, 0);
        surface.damage_buffer(0, 0, 400, 300);
        presentation.feedback(&surface, &qh, i);
        surface.commit();
    };
    let offset = |t: Duration| {
        if offset_us >= 0 {
            t + Duration::from_micros(offset_us as u64)
        } else {
            t - Duration::from_micros(offset_us.unsigned_abs())
        }
    };
    match mode {
        "invalid" => {
            timer.set_timestamp(0, 1, 1_000_000_000);
            surface.commit();
            match conn.roundtrip() {
                Ok(_) => app.say("no error"),
                Err(e) => app.say(&format!("protocol error: {e}")),
            }
            return;
        }
        "hidden" => {
            // All due at once; the compositor paces their release. A
            // buffer is released when the next update replaces it.
            let tagged: Vec<_> = (1..=n)
                .map(|i| {
                    use std::os::fd::FromRawFd;
                    // SAFETY: plain memfd_create with a static name.
                    let fd = unsafe { libc::memfd_create(c"probe".as_ptr(), libc::MFD_CLOEXEC) };
                    assert!(fd >= 0, "memfd_create");
                    // SAFETY: the fd was just created and is owned here.
                    let file = unsafe { std::fs::File::from_raw_fd(fd) };
                    file.set_len(64).expect("size");
                    let pool = shm.create_pool(file.as_fd(), 64, &qh, ());
                    let b = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Xrgb8888, &qh, i);
                    pool.destroy();
                    b
                })
                .collect();
            // A client running ahead: targets 1 ms apart, all due soon.
            let now = monotonic();
            for (i, b) in (0u32..).zip(&tagged) {
                set_target(&timer, now + Duration::from_millis(u64::from(i)));
                surface.attach(Some(b), 0, 0);
                surface.commit();
            }
            conn.flush().expect("flush");
            app.say(&format!("{n} hidden updates committed"));
            run_for(conn, queue, app, 0.2 + f64::from(n) * 0.05);
            let mut gaps: Vec<f64> = app
                .released
                .windows(2)
                .map(|w| (w[1].1 - w[0].1).as_secs_f64() * 1000.0)
                .collect();
            gaps.sort_by(f64::total_cmp);
            let median = gaps.get(gaps.len() / 2).copied().unwrap_or(0.0);
            app.say(&format!(
                "summary hidden updates={n} buffers_released={} gap_min={:.2} ms gap_median={median:.2} ms",
                app.released.len(),
                gaps.first().copied().unwrap_or(0.0),
            ));
            return;
        }
        _ => {}
    }
    // Warm up (the frame clock's r̂ remembers the slow first frames for
    // 32 frames) and learn the grid from untimed updates.
    run_for(conn, queue, app, 0.3);
    for _ in 0..40 {
        app.feedback.clear();
        update(1, None);
        conn.flush().expect("flush");
        run_until(conn, queue, app, 2.0, |a| {
            a.feedback.iter().any(|f| f.0 == 1)
        });
    }
    let Some((_, Some((mut last, refresh)), _)) = app.feedback.iter().find(|f| f.0 == 1).copied()
    else {
        app.say("summary no presentation for the first update");
        return;
    };
    let base = last;
    let period = Duration::from_nanos(u64::from(refresh));
    let mut targets = Vec::new();
    if mode == "queued" {
        let first = vblank_at_or_after(last, refresh, monotonic() + period * 2);
        for i in 0..n {
            let t = offset(first + period * (2 * i));
            targets.push((i + 2, t, last));
            update(i + 2, Some(t));
        }
        conn.flush().expect("flush");
        let want = n as usize + 1;
        let end = Instant::now() + Duration::from_secs(3);
        while app.feedback.len() < want && Instant::now() < end {
            run_for(conn, queue, app, 0.01);
        }
    } else {
        for i in 0..n {
            // An idle output: nothing else draws between the updates.
            run_for(conn, queue, app, 0.02);
            let t = offset(vblank_at_or_after(last, refresh, monotonic() + period * 2));
            targets.push((i + 2, t, last));
            update(i + 2, Some(t));
            conn.flush().expect("flush");
            let id = i + 2;
            let end = Instant::now() + Duration::from_secs(1);
            while !app.feedback.iter().any(|f| f.0 == id) && Instant::now() < end {
                run_for(conn, queue, app, 0.002);
            }
            if let Some((_, Some((at, _)), _)) = app.feedback.iter().find(|f| f.0 == id) {
                last = *at;
            }
        }
    }
    let (mut exact, mut early, mut late, mut missing) = (0, 0, 0, 0);
    for (id, t, grid) in targets {
        let Some(fb) = app.feedback.iter().find(|f| f.0 == id) else {
            missing += 1;
            app.say(&format!(
                "update {id} target {:.3} ms: no feedback",
                ms_since(base, t)
            ));
            continue;
        };
        let Some((at, _)) = fb.1 else {
            missing += 1;
            app.say(&format!("update {id} discarded"));
            continue;
        };
        let want = vblank_at_or_after(grid, refresh, t);
        let verdict = if at < t {
            early += 1;
            "EARLY"
        } else if mode == "tearing" {
            // No grid: as soon as composed after the target.
            if at - t < period {
                exact += 1;
                "within a refresh after the target"
            } else {
                late += 1;
                "LATE"
            }
        } else if at == want {
            exact += 1;
            "first vblank at or after target"
        } else {
            late += 1;
            "LATE"
        };
        app.say(&format!(
            "update {id} target {:.3} ms presented {:.3} ms ({:+.3} ms): {verdict}",
            ms_since(base, t),
            ms_since(base, at),
            ms_since(t, at),
        ));
    }
    app.say(&format!(
        "summary updates={n} offset_us={offset_us} exact={exact} early={early} late={late} missing={missing} refresh_ns={refresh}"
    ));
}

/// wlr-screencopy test: see the module comment.
fn screencopy(
    conn: &Connection,
    queue: &mut EventQueue<App>,
    app: &mut App,
    globals: &GlobalList,
    args: &[String],
) {
    use std::os::fd::FromRawFd;
    let qh = queue.handle();
    let out: String = arg(args, 1, "OUT");
    let n: u32 = arg(args, 2, "N");
    let cursor = i32::from(args.get(3).is_some_and(|a| a == "cursor"));
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .expect("zwlr_screencopy_manager_v1");
    let output = outputs(globals, &qh).into_iter().next().expect("an output");
    let mut buffer = None;
    for k in 0..n {
        app.shot = Shot::default();
        let frame = manager.capture_output(cursor, &output, &qh, ());
        if !run_until(conn, queue, app, 2.0, |a| {
            a.shot.buffer_done || a.shot.failed
        }) {
            app.say("no buffer_done");
            return;
        }
        let Some((format, w, h, stride)) = app.shot.shm else {
            app.say("no shm buffer offered");
            return;
        };
        if k == 0 {
            app.say(&format!(
                "buffer {format:?} {w}x{h} stride {stride} dmabuf={}",
                app.shot.dmabuf
            ));
        }
        let len = (stride * h) as usize;
        let (buf, file) = buffer.get_or_insert_with(|| {
            // SAFETY: plain memfd_create with a static name.
            let fd = unsafe { libc::memfd_create(c"shot".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(fd >= 0, "memfd_create");
            // SAFETY: the fd was just created and is owned here.
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            file.set_len(len as u64).expect("size");
            let pool = shm.create_pool(file.as_fd(), len as i32, &qh, ());
            let buf = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, &qh, ());
            pool.destroy();
            (buf, file)
        });
        let started = Instant::now();
        frame.copy_with_damage(buf);
        if !run_until(conn, queue, app, 3.0, |a| a.shot.ready || a.shot.failed) {
            app.say(&format!("frame {k}: nothing within 3 s"));
            frame.destroy();
            continue;
        }
        app.say(&format!(
            "frame {k}: {} after {} ms, damage {:?}",
            if app.shot.ready { "ready" } else { "failed" },
            started.elapsed().as_millis(),
            app.shot.damage
        ));
        frame.destroy();
        if (k == 0 || k + 1 == n) && app.shot.ready {
            let mut bytes = vec![0u8; len];
            std::os::unix::fs::FileExt::read_exact_at(&*file, &mut bytes, 0).expect("read");
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            let mut alpha = (u8::MAX, u8::MIN);
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let p = y * stride as usize + x * 4;
                    // XRGB8888 little-endian: B G R X.
                    ppm.extend_from_slice(&[bytes[p + 2], bytes[p + 1], bytes[p]]);
                    alpha = (alpha.0.min(bytes[p + 3]), alpha.1.max(bytes[p + 3]));
                }
            }
            app.say(&format!("frame {k}: alpha {}..{}", alpha.0, alpha.1));
            // The last frame (copy_with_damage, served at a repaint) beside
            // the first.
            let path = if k == 0 {
                out.clone()
            } else {
                out.replace(".ppm", "-last.ppm")
            };
            std::fs::write(&path, ppm).expect("write ppm");
        }
    }
}

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, ()> for App {
    fn event(
        app: &mut App,
        _: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => app.say("idled"),
            ext_idle_notification_v1::Event::Resumed => app.say("resumed"),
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
                app.keyboard_entered = true;
                let lock = app.lock_surfaces.iter().any(|(_, s)| s == &surface);
                app.say(if lock {
                    "keyboard-enter lock-surface"
                } else {
                    "keyboard-enter other"
                });
            }
            wl_keyboard::Event::Leave { .. } => app.say("keyboard-leave"),
            wl_keyboard::Event::Key { key, state, .. } => app.say(&format!("key {key} {state:?}")),
            _ => {}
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
        match event {
            ext_session_lock_v1::Event::Locked => app.say("locked"),
            ext_session_lock_v1::Event::Finished => app.say("finished"),
            _ => {}
        }
    }
}

impl Dispatch<LockSurface, ()> for App {
    fn event(
        app: &mut App,
        ls: &LockSurface,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<App>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            app.say(&format!("configure {width}x{height}"));
            ls.ack_configure(serial);
            let Some((_, surface)) = app.lock_surfaces.iter().find(|(l, _)| l == ls) else {
                return;
            };
            let shm = app.shm.as_ref().expect("wl_shm");
            let buffer = solid_buffer(shm, qh, width as i32, height as i32, 0xc02020);
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, width as i32, height as i32);
            surface.commit();
        }
    }
}

/// Dispatches events until `secs` have passed.
fn run_for(conn: &Connection, queue: &mut EventQueue<App>, app: &mut App, secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    loop {
        queue.dispatch_pending(app).expect("dispatch");
        queue.flush().expect("flush");
        let now = Instant::now();
        if now >= end {
            return;
        }
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let mut fds = [libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd().as_fd()),
            events: libc::POLLIN,
            revents: 0,
        }];
        let ms = (end - now).as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd for the duration of the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
        if n > 0 {
            if guard.read().is_err() {
                app.say("disconnected");
                return;
            }
        } else {
            drop(guard);
        }
    }
}

fn arg<T: std::str::FromStr>(args: &[String], i: usize, name: &str) -> T {
    args.get(i)
        .and_then(|a| a.parse().ok())
        .unwrap_or_else(|| panic!("missing or bad {name}"))
}

const USAGE: &str = "usage: proto-probe idle|input-idle MS SECS | lock SECS unlock|die | toplevels SECS [VERB TITLE] | screencopy OUT.ppm N [cursor]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let conn = Connection::connect_to_env().expect("connect");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    if args.first().map(String::as_str) == Some("globals") {
        let mut list = globals.contents().clone_list();
        list.sort_by(|a, b| a.interface.cmp(&b.interface));
        for g in list {
            println!("{} {}", g.interface, g.version);
        }
        return;
    }
    let qh = queue.handle();
    let mut app = App {
        start: Instant::now(),
        shm: None,
        lock_surfaces: Vec::new(),
        wlr: Vec::new(),
        ext: Vec::new(),
        pending: None,
        seat: None,
        shot: Shot::default(),
        window: None,
        keyboard_entered: false,
        configured: false,
        token: None,
        heads: Vec::new(),
        modes: Vec::new(),
        serial: None,
        outcome: None,
        cursor: None,
        committed: Vec::new(),
        presented: 0,
        vsync: 0,
        discarded: 0,
        feedback: Vec::new(),
        released: Vec::new(),
    };
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).expect("wl_seat");
    app.seat = Some(seat.clone());
    match args.first().map(String::as_str) {
        Some(cmd @ ("idle" | "input-idle")) => {
            let ms: u32 = arg(&args, 1, "MS");
            let secs: f64 = arg(&args, 2, "SECS");
            let notifier: ext_idle_notifier_v1::ExtIdleNotifierV1 =
                globals.bind(&qh, 1..=2, ()).expect("ext_idle_notifier_v1");
            if cmd == "idle" {
                notifier.get_idle_notification(ms, &seat, &qh, ());
            } else {
                notifier.get_input_idle_notification(ms, &seat, &qh, ());
            }
            app.say("armed");
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("lock") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let then = args.get(2).map(String::as_str).unwrap_or("unlock");
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
            app.shm = Some(globals.bind(&qh, 1..=1, ()).expect("wl_shm"));
            let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("ext_session_lock_manager_v1");
            let _keyboard = seat.get_keyboard(&qh, ());
            let outs = outputs(&globals, &qh);
            let lock = manager.lock(&qh, ());
            for o in &outs {
                let surface = compositor.create_surface(&qh, ());
                let ls = lock.get_lock_surface(&surface, o, &qh, ());
                app.lock_surfaces.push((ls, surface));
            }
            app.say(&format!("lock requested on {} outputs", outs.len()));
            run_for(&conn, &mut queue, &mut app, secs);
            if then == "unlock" {
                lock.unlock_and_destroy();
                match conn.roundtrip() {
                    Ok(_) => app.say("unlocked"),
                    Err(e) => app.say(&format!("unlock refused: {e}")),
                }
            } else {
                app.say("dying");
                std::process::exit(0);
            }
        }
        Some("token") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let file: String = arg(&args, 2, "FILE");
            let activation: xdg_activation_v1::XdgActivationV1 =
                globals.bind(&qh, 1..=1, ()).expect("xdg_activation_v1");
            let token = activation.get_activation_token(&qh, ());
            if args.get(3).is_none_or(|a| a != "nowindow") {
                let _keyboard = seat.get_keyboard(&qh, ());
                let (surface, _shm) =
                    map_window(&conn, &mut queue, &mut app, &globals, "probe-a", 0x30a030);
                run_until(&conn, &mut queue, &mut app, 3.0, |a| a.keyboard_entered);
                token.set_surface(&surface);
            }
            token.commit();
            run_until(&conn, &mut queue, &mut app, 3.0, |a| a.token.is_some());
            std::fs::write(&file, app.token.clone().unwrap_or_default()).expect("write token");
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("activate") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let file: String = arg(&args, 2, "FILE");
            let wait: f64 = arg(&args, 3, "WAIT");
            let activation: xdg_activation_v1::XdgActivationV1 =
                globals.bind(&qh, 1..=1, ()).expect("xdg_activation_v1");
            let (surface, _shm) =
                map_window(&conn, &mut queue, &mut app, &globals, "probe-b", 0xa03030);
            run_for(&conn, &mut queue, &mut app, wait);
            let token = std::fs::read_to_string(&file).unwrap_or_default();
            activation.activate(token.trim().to_owned(), &surface);
            app.say("activate sent");
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("heads") => {
            use wayland_client::protocol::wl_output::Transform;
            let manager: zwlr_output_manager_v1::ZwlrOutputManagerV1 = globals
                .bind(&qh, 1..=4, ())
                .expect("zwlr_output_manager_v1");
            run_until(&conn, &mut queue, &mut app, 3.0, |a| a.serial.is_some());
            let sets: Vec<(String, String)> = args[1..]
                .iter()
                .map(|a| {
                    let (k, v) = a.split_once('=').unwrap_or((a, ""));
                    (k.to_owned(), v.to_owned())
                })
                .collect();
            if !sets.is_empty() {
                let serial = app.serial.take().expect("serial");
                let config = manager.create_configuration(serial, &qh, ());
                for (i, head) in app.heads.iter().enumerate() {
                    if i > 0 || sets.iter().any(|(k, _)| k == "disable") {
                        config.disable_head(head);
                        continue;
                    }
                    let ch = config.enable_head(head, &qh, ());
                    let (mut x, mut y) = (None, None);
                    for (k, v) in &sets {
                        match k.as_str() {
                            "scale" => ch.set_scale(v.parse().expect("scale")),
                            "x" => x = v.parse().ok(),
                            "y" => y = v.parse().ok(),
                            "transform" => ch.set_transform(match v.as_str() {
                                "90" => Transform::_90,
                                "180" => Transform::_180,
                                "270" => Transform::_270,
                                "flipped" => Transform::Flipped,
                                "flipped-90" => Transform::Flipped90,
                                "flipped-180" => Transform::Flipped180,
                                "flipped-270" => Transform::Flipped270,
                                _ => Transform::Normal,
                            }),
                            "mode" => {
                                let (wh, r) = v.split_once('@').expect("WxH@mHz");
                                let (w, h) = wh.split_once('x').expect("WxH");
                                ch.set_custom_mode(
                                    w.parse().expect("w"),
                                    h.parse().expect("h"),
                                    r.parse().expect("mHz"),
                                );
                            }
                            _ => {}
                        }
                    }
                    if x.is_some() || y.is_some() {
                        ch.set_position(x.unwrap_or(0), y.unwrap_or(0));
                    }
                }
                config.apply();
                run_until(&conn, &mut queue, &mut app, 3.0, |a| a.outcome.is_some());
                config.destroy();
                run_until(&conn, &mut queue, &mut app, 1.0, |a| a.serial.is_some());
            }
        }
        Some("ime") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 = globals
                .bind(&qh, 1..=1, ())
                .expect("zwp_input_method_manager_v2");
            let _ime = manager.get_input_method(&seat, &qh, ());
            queue.roundtrip(&mut app).expect("roundtrip");
            app.say("input method");
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("inhibit") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let manager: zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 =
                globals
                    .bind(&qh, 1..=1, ())
                    .expect("zwp_keyboard_shortcuts_inhibit_manager_v1");
            let _keyboard = seat.get_keyboard(&qh, ());
            let (surface, _shm) = map_window(
                &conn,
                &mut queue,
                &mut app,
                &globals,
                "probe-inhibit",
                0x60a020,
            );
            let _inhibitor = manager.inhibit_shortcuts(&surface, &seat, &qh, ());
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("fifo") => {
            let n: u32 = arg(&args, 1, "N");
            let fifo_manager: wp_fifo_manager_v1::WpFifoManagerV1 =
                globals.bind(&qh, 1..=1, ()).expect("wp_fifo_manager_v1");
            let presentation: wp_presentation::WpPresentation =
                globals.bind(&qh, 1..=2, ()).expect("wp_presentation");
            let (surface, shm) = map_window(
                &conn,
                &mut queue,
                &mut app,
                &globals,
                "probe-fifo",
                0x303030,
            );
            // FIFO_WAIT: seconds before the updates (time to minimize it).
            let wait = std::env::var("FIFO_WAIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.5);
            run_for(&conn, &mut queue, &mut app, wait);
            let fifo = fifo_manager.get_fifo(&surface, &qh, ());
            let buffers: Vec<_> = (0..n)
                .map(|i| solid_buffer(&shm, &qh, 400, 300, 0x101010 * (i % 15 + 1)))
                .collect();
            for (i, b) in buffers.iter().enumerate() {
                surface.attach(Some(b), 0, 0);
                surface.damage_buffer(0, 0, 400, 300);
                fifo.wait_barrier();
                fifo.set_barrier();
                presentation.feedback(&surface, &qh, i as u32 + 1);
                surface.commit();
            }
            app.say(&format!("{n} updates committed"));
            run_for(&conn, &mut queue, &mut app, 1.5);
        }
        Some("cursor") => {
            use wp_cursor_shape_device_v1::Shape;
            let secs: f64 = arg(&args, 1, "SECS");
            let shape = match args.get(2).map(String::as_str) {
                Some("progress") => Shape::Progress,
                Some("default") => Shape::Default,
                _ => Shape::Wait,
            };
            let manager: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("wp_cursor_shape_manager_v1");
            let pointer = seat.get_pointer(&qh, ());
            app.cursor = Some((manager.get_pointer(&pointer, &qh, ()), shape));
            map_window(
                &conn,
                &mut queue,
                &mut app,
                &globals,
                "probe-cursor",
                0x406080,
            );
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("dialog") => {
            let secs: f64 = arg(&args, 1, "SECS");
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
            let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
            let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
            let dialogs: xdg_wm_dialog_v1::XdgWmDialogV1 =
                globals.bind(&qh, 1..=1, ()).expect("xdg_wm_dialog_v1");
            let parent = compositor.create_surface(&qh, ());
            let parent_top = base.get_xdg_surface(&parent, &qh, ()).get_toplevel(&qh, ());
            parent_top.set_title("probe-parent".into());
            app.window = Some((parent.clone(), solid_buffer(&shm, &qh, 640, 420, 0xc08040)));
            parent.commit();
            run_until(&conn, &mut queue, &mut app, 3.0, |a| a.configured);
            run_for(&conn, &mut queue, &mut app, 1.0);
            // The configure handler now commits the child's buffer.
            app.configured = false;
            let child = compositor.create_surface(&qh, ());
            let child_top = base.get_xdg_surface(&child, &qh, ()).get_toplevel(&qh, ());
            child_top.set_title("probe-dialog".into());
            child_top.set_parent(Some(&parent_top));
            let dialog = dialogs.get_xdg_dialog(&child_top, &qh, ());
            dialog.set_modal();
            app.window = Some((child.clone(), solid_buffer(&shm, &qh, 300, 160, 0x40a060)));
            child.commit();
            run_until(&conn, &mut queue, &mut app, 3.0, |a| a.configured);
            app.say("modal");
            run_for(&conn, &mut queue, &mut app, secs);
            dialog.unset_modal();
            child.commit();
            app.say("not modal");
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("tearing") => {
            let n: u32 = arg(&args, 1, "N");
            let ms: f64 = arg(&args, 2, "MS");
            let vsync = args.get(3).map(String::as_str) == Some("vsync");
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
            let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
            let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
            let presentation: wp_presentation::WpPresentation =
                globals.bind(&qh, 1..=2, ()).expect("wp_presentation");
            let tearing: wp_tearing_control_manager_v1::WpTearingControlManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("wp_tearing_control_manager_v1");
            let surface = compositor.create_surface(&qh, ());
            let xdg = base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            toplevel.set_title("probe-tearing".into());
            toplevel.set_fullscreen(None);
            app.window = Some((surface.clone(), solid_buffer(&shm, &qh, 400, 300, 0x203040)));
            if !vsync {
                let control = tearing.get_tearing_control(&surface, &qh, ());
                control.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
            }
            surface.commit();
            run_until(&conn, &mut queue, &mut app, 3.0, |a| a.configured);
            // Settle: the fullscreen configure, and a frame that decides tearing.
            run_for(&conn, &mut queue, &mut app, 0.5);
            let buffers: Vec<_> = (0..4)
                .map(|i| solid_buffer(&shm, &qh, 400, 300, 0x204060 + 0x202020 * i))
                .collect();
            let gap = Duration::from_secs_f64(ms / 1000.0);
            let first = Instant::now();
            for i in 0..n {
                surface.attach(Some(&buffers[i as usize % buffers.len()]), 0, 0);
                surface.damage_buffer(0, 0, 400, 300);
                presentation.feedback(&surface, &qh, i + 1);
                app.committed.push(Instant::now());
                surface.commit();
                conn.flush().expect("flush");
                // Keep reading events while waiting for the next commit time.
                let next = first + gap * (i + 1);
                while Instant::now() < next {
                    let left = next.saturating_duration_since(Instant::now());
                    run_for(&conn, &mut queue, &mut app, left.as_secs_f64().min(0.001));
                }
            }
            run_for(&conn, &mut queue, &mut app, 0.5);
            app.say(&format!(
                "summary updates={n} presented={} vsync={} discarded={}",
                app.presented, app.vsync, app.discarded
            ));
        }
        Some("commit-timing") => commit_timing(&conn, &mut queue, &mut app, &globals, &args),
        Some("constrain") => {
            use zwp_pointer_constraints_v1::Lifetime;
            let secs: f64 = arg(&args, 1, "SECS");
            let compositor: wl_compositor::WlCompositor =
                globals.bind(&qh, 1..=5, ()).expect("wl_compositor");
            let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
            let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).expect("xdg_wm_base");
            let constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("zwp_pointer_constraints_v1");
            let relative: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("zwp_relative_pointer_manager_v1");
            let surface = compositor.create_surface(&qh, ());
            let xdg = base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            toplevel.set_title("probe-constrain".into());
            app.window = Some((surface.clone(), solid_buffer(&shm, &qh, 400, 300, 0x2060c0)));
            surface.commit();
            let pointer = seat.get_pointer(&qh, ());
            let _keyboard = seat.get_keyboard(&qh, ());
            let _rel = relative.get_relative_pointer(&pointer, &qh, ());
            match args.get(2).map(String::as_str) {
                Some("confine") => {
                    constraints.confine_pointer(
                        &surface,
                        &pointer,
                        None,
                        Lifetime::Persistent,
                        &qh,
                        (),
                    );
                }
                Some("none") => {}
                _ => {
                    constraints.lock_pointer(
                        &surface,
                        &pointer,
                        None,
                        Lifetime::Persistent,
                        &qh,
                        (),
                    );
                }
            }
            run_for(&conn, &mut queue, &mut app, secs);
        }
        Some("screencopy") => screencopy(&conn, &mut queue, &mut app, &globals, &args),
        Some("toplevels") => {
            let secs: f64 = arg(&args, 1, "SECS");
            if let (Some(verb), Some(title)) = (args.get(2), args.get(3)) {
                app.pending = Some((verb.clone(), title.clone()));
            }
            let _wlr: zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1 = globals
                .bind(&qh, 1..=3, ())
                .expect("zwlr_foreign_toplevel_manager_v1");
            let _ext: ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1 = globals
                .bind(&qh, 1..=1, ())
                .expect("ext_foreign_toplevel_list_v1");
            // Outputs after the lists: their output_enter must still arrive.
            let _outs = outputs(&globals, &qh);
            run_for(&conn, &mut queue, &mut app, secs);
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}
