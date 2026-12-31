//! `caelum-polkit`: Caelum's polkit authentication agent.
//!
//! Registers with polkitd on the system bus for this login session and shows
//! a password dialog whenever polkitd asks (pkexec, systemctl, package
//! managers). One thread; no window until a request arrives.

use caelum_polkit::agent::{Agent, find_session, locale_from_env};
use caelum_polkit::dialog::PolkitApp;
use caelum_polkit::helper::Launch;
use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use wisp::dbus::Connection;

fn start() -> Result<PolkitApp, String> {
    let address = caelum_sysui::bus::system_address();
    let mut conn = Connection::open(&address)
        .map_err(|e| format!("cannot connect to the system bus at {address}: {e}"))?;
    let session = find_session(&mut conn).ok_or(
        "cannot tell which login session this is (no logind session and no XDG_SESSION_ID)",
    )?;
    let launch = Launch::detect();
    if launch.is_none() {
        eprintln!(
            "caelum-polkit: polkit-agent-helper-1 not found; requests will fail until it is installed"
        );
    }
    let agent = Agent::new(conn, launch, session.clone(), locale_from_env()).map_err(|e| {
        format!("cannot register for session {session} (is another polkit agent running?): {e}")
    })?;
    let mut app = PolkitApp::new(Rc::new(RefCell::new(agent)), caelum_sysui::theme::load());
    app.sound_bus = Some(caelum_sysui::bus::session_address());
    Ok(app)
}

fn main() -> ExitCode {
    caelum_sysui::memory::tune();
    if std::env::args()
        .nth(1)
        .is_some_and(|a| a == "--help" || a == "-h")
    {
        println!(
            "caelum-polkit: the polkit authentication agent of the Caelum session. Takes no options."
        );
        return ExitCode::SUCCESS;
    }
    // Caelum's surfaces exist only on Wayland. Never fall back to an X11
    // display (a stray DISPLAY would put them on another desktop).
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none() {
        eprintln!("caelum-polkit: needs a Wayland session (WAYLAND_DISPLAY is not set)");
        return ExitCode::FAILURE;
    }
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("WISP_BACKEND", "wayland") };
    let app = match start() {
        Ok(app) => app,
        Err(e) => {
            eprintln!("caelum-polkit: {e}");
            return ExitCode::FAILURE;
        }
    };
    // The app is moved into the loop; a lost bus ends the loop through `cx.quit()`.
    match wisp::run_until_quit(app) {
        Ok(()) => ExitCode::FAILURE, // Only a lost bus ends the loop; let the session restart the agent.
        Err(e) => {
            eprintln!("caelum-polkit: {e}");
            ExitCode::FAILURE
        }
    }
}
