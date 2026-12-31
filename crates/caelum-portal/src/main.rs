//! `caelum-portal`: Caelum's xdg-desktop-portal backend for Screenshot,
//! ScreenCast, RemoteDesktop and its Clipboard.
//!
//! `caelum-portal --input-prompt NAME` is the compositor's question for an
//! X11 program that asks to control input (see [`caelum_portal::input_prompt`]);
//! `caelum-portal --not-responding …` its kill prompt for a window that does
//! not answer (see [`caelum_portal::not_responding`]).
//!
//! xdg-desktop-portal starts it on demand (D-Bus activation) when an
//! application asks for a screenshot or a screen cast in a Caelum session.
//! One thread; no window until a request needs the user to choose.

use caelum_portal::chooser::PortalApp;
use caelum_portal::portal::{BUS_NAME, Portal};
use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use wisp::dbus::Connection;

fn start() -> Result<PortalApp, String> {
    let address = caelum_sysui::bus::session_address();
    // ConnectToEIS answers with a file descriptor.
    let conn = Connection::open_with_fds(&address)
        .map_err(|e| format!("cannot connect to the session bus at {address}: {e}"))?;
    let socket = caelum_config::paths::ipc_socket();
    let mut portal = Portal::new(conn, socket, caelum_portal::files::pictures_dir())
        .map_err(|e| format!("cannot set up on the session bus: {e}"))?;
    if let Some(wayland) = caelum_portal::portal::clipboard::wayland_socket() {
        portal.set_wayland(wayland);
    }
    portal.set_notifications(address);
    match portal.claim() {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{BUS_NAME} is taken: is another caelum-portal running?"
            ));
        }
        Err(e) => return Err(format!("cannot take {BUS_NAME}: {e}")),
    }
    Ok(PortalApp::new(
        Rc::new(RefCell::new(portal)),
        caelum_sysui::theme::load(),
    ))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--help" || a == "-h") {
        println!(
            "caelum-portal: the Screenshot, ScreenCast, RemoteDesktop and Clipboard backend of xdg-desktop-portal in the Caelum session. \
             xdg-desktop-portal starts it.\n\
             caelum-portal --input-prompt NAME: asks whether X11 program NAME may control input; \
             exits 0 (allow), 10 (always allow) or 1 (deny).\n\
             caelum-portal --not-responding --pid PID --windowname CAPTION --applicationname NAME: \
             asks whether to terminate an application that does not respond, and does it; \
             exits 0 (terminated), 1 (waited) or 2 (bad arguments)."
        );
        return ExitCode::SUCCESS;
    }
    // Caelum's surfaces exist only on Wayland. Never fall back to an X11
    // display (a stray DISPLAY would put them on another desktop).
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none() {
        eprintln!("caelum-portal: needs a Wayland session (WAYLAND_DISPLAY is not set)");
        return ExitCode::FAILURE;
    }
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("WISP_BACKEND", "wayland") };
    if args.first().is_some_and(|a| a == "--not-responding") {
        return ExitCode::from(caelum_portal::not_responding::run(&args[1..]));
    }
    if args.first().is_some_and(|a| a == "--input-prompt") {
        let name = args.get(1).map_or("", String::as_str);
        return ExitCode::from(caelum_portal::input_prompt::run(name));
    }
    let app = match start() {
        Ok(app) => app,
        Err(e) => {
            eprintln!("caelum-portal: {e}");
            return ExitCode::FAILURE;
        }
    };
    match wisp::run_until_quit(app) {
        // Only a lost bus ends the loop.
        Ok(()) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("caelum-portal: {e}");
            ExitCode::FAILURE
        }
    }
}
