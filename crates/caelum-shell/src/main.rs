//! `caelum-shell [--config PATH] [--socket PATH | --no-ipc] [--no-desktop]`

use caelum_config::Config;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: caelum-shell [--config PATH] [--socket PATH | --no-ipc] [--no-desktop]

Runs Caelum's panel and widgets on a Wayland compositor with layer-shell.
  --config PATH  read this config (default ~/.config/caelum/caelum.toml,
                 imported from Plasma the first time)
  --socket PATH  the compositor's IPC socket (default $CAELUM_SOCKET, or
                 $XDG_RUNTIME_DIR/caelum-<display>.sock)
  --no-ipc       run without the Caelum compositor (windows, desktops and
                 shortcuts stay empty)
  --no-desktop   no wallpaper and no desktop icons, only the panels";

fn main() -> ExitCode {
    caelum_sysui::memory::tune();
    let mut config_path: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut ipc = true;
    let mut desktop = true;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => config_path = args.next().map(PathBuf::from),
            "--socket" => socket = args.next().map(PathBuf::from),
            "--no-ipc" => ipc = false,
            "--no-desktop" => desktop = false,
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("caelum-shell: unknown argument {other}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    // Caelum's surfaces exist only on Wayland. Never fall back to an X11
    // display (a stray DISPLAY would put them on another desktop).
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none()
    {
        eprintln!("caelum-shell: needs a Wayland session (WAYLAND_DISPLAY is not set)");
        return ExitCode::FAILURE;
    }
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("WISP_BACKEND", "wayland") };
    let file = config_path
        .clone()
        .unwrap_or_else(caelum_config::paths::config_file);
    let config = match config_path {
        Some(p) => Config::load_from(&p),
        None => Config::load_or_import().map(|(c, notes)| {
            for n in notes {
                eprintln!("caelum-shell: {n}");
            }
            c
        }),
    };
    let config = match config {
        Ok(c) => c,
        Err(e) => {
            eprintln!("caelum-shell: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Before wisp starts and before any thread exists.
    caelum_shell::theme::export_fonts(&config.theme);
    // SAFETY: as above, no other thread exists yet. Widgets that write
    // settings back (the launcher's favourites) find the file here.
    unsafe { std::env::set_var("CAELUM_CONFIG", &file) };
    // SAFETY: still one thread. systemd's NOTIFY_SOCKET is for the shell
    // alone (Type=notify); the applications it starts must not inherit it.
    unsafe { caelum_shell::ready::take_env() };
    let socket = ipc.then(|| socket.unwrap_or_else(caelum_config::paths::ipc_socket));
    let mut shell = caelum_shell::Shell::new(config, socket)
        .with_session_files(caelum_shell::ending::SessionFiles::from_env());
    if desktop {
        shell = shell.with_desktop().with_brightness_devices();
    }
    let ended = wisp::run_until_quit(shell);
    // What the last clicks changed may still be on its way to the disk.
    caelum_shell::files::saved();
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("caelum-shell: {e}");
            ExitCode::FAILURE
        }
    }
}
