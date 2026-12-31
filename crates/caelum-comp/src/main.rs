//! `caelum-comp`: Caelum's Wayland compositor.

mod action;
mod backend;
mod background;
mod color;
mod cursor;
mod custom_modes;
mod frame_clock;
mod handoff;
mod icc;
mod input;
mod ipc;
mod kwin;
mod logging;
mod mirror;
mod night_light;
mod nofile;
mod output;
mod output_toggle;
mod overscan;
mod power;
mod protocols;
mod realtime;
mod render;
mod seat;
mod shell;
mod state;
mod stats;
mod tearing;
mod watchdog;
mod wm;
mod xwayland;

use caelum_config::Config;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::Display;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

pub use state::State;

/// Which backend drives the outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// Offscreen rendering on a GPU render node, for automated tests.
    Headless,
    /// A window inside another Wayland or X11 session, for manual checks.
    Winit,
    /// DRM/KMS with libseat and libinput: the real session.
    Udev,
}

/// Command-line options.
#[derive(Debug)]
pub struct Args {
    /// Winit unless given: the udev backend only ever starts when asked
    /// for by name (caelum-session passes `--backend udev`).
    pub backend: BackendKind,
    /// Read this config file instead of `~/.config/caelum/caelum.toml`.
    pub config: Option<PathBuf>,
    /// Wayland socket name (e.g. `caelum-test-1`); picked automatically if unset.
    pub socket: Option<String>,
    /// Render node for the headless backend; chosen from the config if unset.
    pub render_node: Option<PathBuf>,
    /// Report the DRM devices read-only and exit.
    pub check: bool,
}

/// How much one client may leave unread before it is disconnected, KWin's
/// 1 MiB. The default 4 KiB, and the socket under it, fill up in a quarter
/// second of mouse motion over an app that is busy, and the app then dies.
const CLIENT_BUFFER: usize = 1 << 20;

const USAGE: &str = "usage: caelum-comp [--backend udev|winit|headless] [--config PATH] [--socket NAME] [--render-node PATH]
       caelum-comp --check [--config PATH]    report DRM devices, connectors, modes and planes (read-only)";

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        backend: BackendKind::Winit,
        config: None,
        socket: None,
        render_node: None,
        check: false,
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        let a = a.to_string_lossy().into_owned();
        let mut value = |name: &str| {
            it.next()
                .ok_or_else(|| format!("{name} needs a value\n{USAGE}"))
        };
        match a.as_str() {
            "--backend" => {
                args.backend = match value("--backend")?.to_str() {
                    Some("headless") => BackendKind::Headless,
                    Some("winit") => BackendKind::Winit,
                    Some("udev") => BackendKind::Udev,
                    other => return Err(format!("unknown backend {other:?}\n{USAGE}")),
                }
            }
            "--config" => args.config = Some(value("--config")?.into()),
            "--socket" => args.socket = Some(value("--socket")?.to_string_lossy().into_owned()),
            "--render-node" => args.render_node = Some(value("--render-node")?.into()),
            "--check" => args.check = true,
            "-h" | "--help" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    Ok(args)
}

/// Loads the config named on the command line, or the user's (importing
/// Plasma's settings on first start).
pub fn load_config(path: Option<&std::path::Path>) -> Result<Config, String> {
    let mut config = match path {
        Some(path) => Config::load_from(path).map_err(|e| e.to_string())?,
        None => {
            let (config, notes) = Config::load_or_import().map_err(|e| e.to_string())?;
            for note in notes {
                tracing::info!("config import: {note}");
            }
            config
        }
    };
    shell::decoration::BreezeSizes::fill_in(&mut config);
    Ok(config)
}

/// Errors of the event loop, each within 10 s of the last, that end it.
const MAX_ERRORS: u32 = 100;

fn run(args: Args, mut handoff: handoff::Handoff) -> Result<(), String> {
    let config = load_config(args.config.as_deref())?;
    let x11 = handoff.adopted();
    let mut event_loop: EventLoop<'static, State> =
        EventLoop::try_new().map_err(|e| format!("event loop: {e}"))?;
    let display: Display<State> = Display::new().map_err(|e| format!("wayland display: {e}"))?;
    display.handle().set_default_max_buffer_size(CLIENT_BUFFER);
    tracing::info!(backend = ?args.backend, "starting");
    let backend = backend::Backend::new(args.backend, &args, &config, &event_loop.handle())?;
    let own_socket = handoff.listener.is_none();
    let mut state = State::new(
        display,
        &mut event_loop,
        backend,
        config,
        args.config.clone(),
        args.socket.as_deref(),
        handoff.listener,
    )?;
    state.ready = handoff.ready;
    state.wm.xwayland.reserved = x11;
    if own_socket {
        handoff::quit_on_signals(&event_loop.handle())?;
    }
    // With an inherited socket, the clients that wait on it are served as
    // soon as the loop runs.
    let announced = format!("WAYLAND_DISPLAY={}", state.socket_name);
    state.announce(&announced);
    backend::init_outputs(&mut state)?;
    state.wm_start_xwayland();
    state.start_ipc()?;
    // Before any client is dispatched: what the last compositor of this
    // login left (`wm/restore.rs`).
    state.wm_restore_load();
    // The [idle] stages count from now; nothing else arms their timer
    // until an idle notification, a reload or a resume.
    state.idle_rearm();
    // KWin's screenshot and window-query names (Spectacle) and the idle
    // inhibition names; a nested compositor leaves them to the desktop it
    // runs in.
    if args.backend != BackendKind::Winit {
        state.kwin_start();
        // kscreenlocker's and powerdevil's inhibition names (Chrome, the
        // KDE portal's Inhibit, media players).
        state.power_start();
        // Plasma's activity manager (`kwin/activities.rs`), as KWin.
        state.kamd_start();
    }
    // KWin's Night Light, with its D-Bus name under the same rule.
    state.night_light_start(args.backend != BackendKind::Winit);

    state.wm_prepare();

    // The socket name is the one line a launcher needs; everything else is
    // logged. `READY` follows `DISPLAY` while Xwayland starts.
    if state.ready.is_some() {
        state.announce_ready();
    } else {
        println!("{announced}");
    }
    tracing::info!(socket = %state.socket_name, ipc = %state.ipc.path().display(), "ready");
    // Real-time priority once start-up's long stretches (shader compiles,
    // the first modeset) are over.
    if realtime::wanted(args.backend) {
        realtime::start();
    }
    watchdog::watch_loop(&event_loop.handle());

    let _log = logging::Background::start();
    // An error of one event source ends `run`, but should not end the
    // session: go on, unless the errors do too.
    let (mut errors, mut last) = (0, Instant::now());
    while let Err(e) = event_loop.run(None, &mut state, |state| state.after_dispatch()) {
        if last.elapsed() > Duration::from_secs(10) {
            errors = 0;
        }
        (errors, last) = (errors + 1, Instant::now());
        if errors > MAX_ERRORS {
            return Err(format!("event loop: {e}"));
        }
        tracing::error!("event loop: {e}");
        state.after_dispatch();
    }
    state.shutdown();
    Ok(())
}

fn main() -> ExitCode {
    // Freed large buffers go back to the system. Left alone, glibc raises
    // its mmap threshold to the largest block ever freed (32 MB at most),
    // and later big buffers then stay in its heap: 7 MB after a few
    // windows and an overview.
    // SAFETY: only sets a parameter of glibc's allocator.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024) };
    // First, while this is the only thread: it edits the environment.
    let handoff = match handoff::Handoff::take_from_env() {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("caelum-comp: {msg}");
            return ExitCode::FAILURE;
        }
    };
    logging::init(handoff.ready.is_some());
    nofile::raise();

    let mut child = std::env::args_os().skip(1);
    if child.next().is_some_and(|a| a == backend::shaders::OPTION) {
        let node = child.next().unwrap_or_default();
        return match backend::shaders::compile(node.as_ref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("caelum-comp: compiling shaders: {msg}");
                ExitCode::FAILURE
            }
        };
    }

    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    if args.check {
        return match load_config(args.config.as_deref()).and_then(|c| backend::kms::check(&c)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("caelum-comp --check: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    match run(args, handoff) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("caelum-comp: {msg}");
            ExitCode::FAILURE
        }
    }
}
