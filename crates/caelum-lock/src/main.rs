//! `caelum-lock`: Caelum's lock screen.
//!
//! Locks the session with ext-session-lock (a lock surface on every output,
//! drawn with wisp) and unlocks when PAM accepts the password, or when the
//! session sends SIGUSR1. Started by `caelum-session` on logind's Lock and
//! before sleep. If this process dies while locked, the compositor keeps
//! the session locked and the session starts it again; nothing but a
//! successful check or the session's request unlocks.
//!
//! Exit status: 0 unlocked, 2 the compositor refused the lock, anything
//! else a failure (the session restarts the locker).

use caelum_lock::{signals, ui};
use std::ffi::CStr;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: caelum-lock [--pam-service NAME] [--config FILE]";

/// The PAM stack lock screens use here (`/etc/pam.d/login`: system-auth,
/// with fingerprint readers when present); `--pam-service` picks another.
const DEFAULT_SERVICE: &str = "login";

fn main() -> ExitCode {
    signals::block_unlock();
    let mut service = DEFAULT_SERVICE.to_owned();
    let mut confdir = None;
    let mut config = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or(USAGE);
        let r = match a.to_str() {
            Some("--pam-service") => value().map(|v| service = v.to_string_lossy().into_owned()),
            // For tests: read the PAM service from this directory instead of /etc/pam.d.
            Some("--pam-confdir") => value().map(|v| confdir = Some(PathBuf::from(v))),
            Some("--config") => value().map(|v| config = Some(PathBuf::from(v))),
            _ => Err(USAGE),
        };
        if let Err(u) = r {
            eprintln!("{u}");
            return ExitCode::from(64);
        }
    }
    // Caelum's surfaces exist only on Wayland. Never fall back to an X11
    // display (a stray DISPLAY would put them on another desktop).
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none()
    {
        eprintln!("caelum-lock: needs a Wayland session (WAYLAND_DISPLAY is not set)");
        return ExitCode::from(ui::EXIT_NOT_LOCKED as u8);
    }
    let config = load(config);
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("WISP_BACKEND", "wayland") };
    // The configured UI font (Plasma draws the greeter in it); wisp reads
    // this once, when it loads fonts.
    if !config.theme.font.is_empty() && std::env::var_os("WISP_FONT_FAMILY").is_none() {
        // SAFETY: still no other thread.
        unsafe { std::env::set_var("WISP_FONT_FAMILY", &config.theme.font) };
    }

    let Some((login, display_name)) = user() else {
        eprintln!("caelum-lock: cannot look up the current user");
        return ExitCode::FAILURE;
    };
    let settings = ui::Settings {
        service,
        confdir,
        login,
        display_name,
        theme: wisp_theme(&config.theme),
        ready: ready_fd(),
        look: ui::Look::from_config(&config),
        grace: std::env::var("CAELUM_LOCK_GRACE_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .map(std::time::Duration::from_millis),
    };
    if let Err(e) = wisp::run_until_quit(ui::Lock::new(settings)) {
        eprintln!("caelum-lock: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::from(ui::EXIT.load(std::sync::atomic::Ordering::SeqCst) as u8)
}

/// The login name and the name to show (the account's full name if set).
fn user() -> Option<(String, String)> {
    // SAFETY: passwd is plain data; all-zero is a valid (empty) value.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwuid_r fills `pw` with pointers into `buf`, which outlives
    // their use here.
    unsafe {
        let r = libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut out,
        );
        if r != 0 || out.is_null() || pw.pw_name.is_null() {
            return None;
        }
        let login = CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned();
        let gecos = if pw.pw_gecos.is_null() {
            String::new()
        } else {
            CStr::from_ptr(pw.pw_gecos).to_string_lossy().into_owned()
        };
        let full = gecos.split(',').next().unwrap_or("").trim().to_owned();
        Some((login.clone(), if full.is_empty() { login } else { full }))
    }
}

/// The inherited readiness pipe, if the session passed one.
fn ready_fd() -> Option<File> {
    let fd: i32 = std::env::var("CAELUM_READY_FD").ok()?.parse().ok()?;
    // SAFETY: fcntl on a number only checks that it is an open descriptor;
    // the session passed it for this process to own.
    unsafe {
        if fd < 3 || libc::fcntl(fd, libc::F_GETFD) == -1 {
            return None;
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        Some(File::from_raw_fd(fd))
    }
}

/// The configuration, read without writing or importing anything.
fn load(path: Option<PathBuf>) -> caelum_config::Config {
    let path = path.unwrap_or_else(caelum_config::paths::config_file);
    caelum_config::Config::load_from(&path).unwrap_or_else(|e| {
        if path.exists() {
            eprintln!("caelum-lock: {e}; using the defaults");
        }
        caelum_config::Config::default()
    })
}

fn wisp_theme(t: &caelum_config::Theme) -> wisp::ui::Theme {
    let c = |x: caelum_config::Color| wisp::Color::rgba(x.r, x.g, x.b, x.a);
    let luma =
        (u32::from(t.window.r) * 299 + u32::from(t.window.g) * 587 + u32::from(t.window.b) * 114)
            / 1000;
    let base = if luma < 128 {
        wisp::ui::Theme::dark()
    } else {
        wisp::ui::Theme::light()
    };
    wisp::ui::Theme {
        dark: luma < 128,
        background: c(t.window),
        surface: c(t.view),
        muted: c(t.button),
        text: c(t.text),
        text_muted: c(t.text_inactive),
        primary: c(t.accent),
        on_primary: c(t.selection_text),
        danger: c(t.negative),
        success: c(t.positive),
        focus: c(t.accent).with_alpha(0.55),
        selection: c(t.selection).with_alpha(0.35),
        radius: (t.corner_radius * 0.75).max(2.0),
        font_size: (t.font_size * 96.0 / 72.0).round(),
        ..base
    }
}
