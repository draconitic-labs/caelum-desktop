//! Where Caelum keeps its files, following the XDG base directory rules.

use std::env;
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match env::var_os(var) {
        Some(v) if Path::new(&v).is_absolute() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

/// `$XDG_CONFIG_HOME` (usually `~/.config`).
pub fn config_home() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

/// `$XDG_DATA_HOME` (usually `~/.local/share`).
pub fn data_home() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

/// `$XDG_STATE_HOME` (usually `~/.local/state`).
pub fn state_home() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state")
}

/// `$XDG_CACHE_HOME` (usually `~/.cache`).
pub fn cache_home() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

/// Caelum's config directory, `~/.config/caelum`.
pub fn config_dir() -> PathBuf {
    config_home().join("caelum")
}

/// The main config file, `~/.config/caelum/caelum.toml`.
pub fn config_file() -> PathBuf {
    config_dir().join("caelum.toml")
}

/// Logs and other state that should survive a restart, `~/.local/state/caelum`.
pub fn state_dir() -> PathBuf {
    state_home().join("caelum")
}

/// `$XDG_RUNTIME_DIR`, or `/run/user/<uid>` read from `/proc/self` when unset.
pub fn runtime_dir() -> PathBuf {
    if let Some(v) = env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(v);
    }
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Uid:").and_then(|r| r.split_whitespace().next().map(str::to_owned))))
        .unwrap_or_else(|| "0".to_owned());
    PathBuf::from(format!("/run/user/{uid}"))
}

/// The compositor's IPC socket. `$CAELUM_SOCKET` wins; otherwise it is named
/// after the Wayland display, so a nested test compositor gets its own.
pub fn ipc_socket() -> PathBuf {
    if let Some(v) = env::var_os("CAELUM_SOCKET") {
        return PathBuf::from(v);
    }
    let display = env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".to_owned());
    ipc_socket_for(&display)
}

/// The IPC socket of the compositor serving Wayland display `display`
/// (a socket name such as `wayland-1`, or a path). `$CAELUM_SOCKET` wins.
/// The compositor uses this with its own socket name, which its process
/// environment does not hold.
pub fn ipc_socket_for(display: &str) -> PathBuf {
    if let Some(v) = env::var_os("CAELUM_SOCKET") {
        return PathBuf::from(v);
    }
    let display = Path::new(display).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| display.to_owned());
    runtime_dir().join(format!("caelum-{display}.sock"))
}

/// Expands a leading `~/` (or a lone `~`) to the home directory.
pub fn expand_tilde(p: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => p.to_path_buf(),
    }
}
