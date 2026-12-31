//! The KDE settings that decide which sounds play, read as Plasma reads them:
//!
//! - `kdeglobals [Sounds]`: `Theme` (default `ocean`) and `Enable` (default
//!   true; only KNotification events check it);
//! - per event, KNotifyConfig: `[Event/<id>]` of `<component>.notifyrc` in
//!   the config dirs (the user's file first; a key that is present wins even
//!   when empty), else of `knotifications6/<component>.notifyrc` in the data
//!   dirs; the event sounds when `Action` lists `Sound`, and `Sound` names
//!   a theme sound, else a file;
//! - `kaccessrc [Bell]` for the system bell (KWin's `systembell` effect).

use caelum_config::kconfig::{Cascade, KConfig};
use std::path::PathBuf;

/// Config and data directories, the user's first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Places {
    pub config: Vec<PathBuf>,
    pub data: Vec<PathBuf>,
}

impl Places {
    pub fn from_env() -> Places {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let home = var("HOME").map(PathBuf::from);
        let config_home = var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));
        let config_dirs = var("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
        let config = config_home
            .into_iter()
            .chain(
                config_dirs
                    .split(':')
                    .filter(|d| d.starts_with('/'))
                    .map(PathBuf::from),
            )
            .collect();
        Places {
            config,
            data: super::theme::Dirs::from_env().data,
        }
    }

    fn cascade(dirs: &[PathBuf], rel: &str) -> Cascade {
        Cascade(dirs.iter().map(|d| KConfig::open(&d.join(rel))).collect())
    }

    /// `kdeglobals` in the config dirs.
    pub fn globals(&self) -> Cascade {
        Places::cascade(&self.config, "kdeglobals")
    }
}

/// `kdeglobals [Sounds]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundSettings {
    pub theme: String,
    pub enable: bool,
}

impl SoundSettings {
    pub fn read(globals: &Cascade) -> SoundSettings {
        let get = |k| globals.get(&["Sounds"], k).map(str::trim);
        SoundSettings {
            theme: get("Theme")
                .filter(|t| !t.is_empty())
                .unwrap_or("ocean")
                .to_owned(),
            enable: get("Enable").is_none_or(|v| v != "false"),
        }
    }
}

/// The `Sound` of event `event` of `component` when its `Action` includes
/// `Sound` (KNotifyConfig and `NotifyByAudio`), else `None`.
pub fn event_sound(p: &Places, component: &str, event: &str) -> Option<String> {
    let read = reader(p, component, event);
    if !has_sound(read("Action")?) {
        return None;
    }
    read("Sound").filter(|s| !s.is_empty())
}

/// Whether the event's `Action` (the user's file over the installed
/// default) includes `Sound`; `None` when neither file sets `Action`.
/// A present but empty `Action=` is `Some(false)`: no sound, as
/// KNotifyConfig reads it.
pub fn event_plays(p: &Places, component: &str, event: &str) -> Option<bool> {
    reader(p, component, event)("Action").map(has_sound)
}

fn has_sound(action: String) -> bool {
    action.split('|').any(|a| a.trim() == "Sound")
}

/// KNotifyConfig's `readEntry`: a key of `[Event/<event>]` from the
/// user's `<component>.notifyrc` if present there (even empty), else from
/// the installed `knotifications6/` default.
fn reader(p: &Places, component: &str, event: &str) -> impl Fn(&str) -> Option<String> {
    let user = Places::cascade(&p.config, &format!("{component}.notifyrc"));
    let defaults = Places::cascade(&p.data, &format!("knotifications6/{component}.notifyrc"));
    let group = format!("Event/{event}");
    move |key| {
        user.get(&[group.as_str()], key)
            .or_else(|| defaults.get(&[group.as_str()], key))
            .map(|v| v.trim().to_owned())
    }
}

/// `NotifyByAudio`'s fallback file for a `Sound` value: an absolute path or
/// `file:` URL, or a file under `<data dir>/sounds/`, if it exists.
pub fn sound_file(p: &Places, sound: &str) -> Option<PathBuf> {
    if let Some(path) = local_path(sound) {
        return path.is_file().then_some(path);
    }
    p.data
        .iter()
        .map(|d| d.join("sounds").join(sound))
        .find(|f| f.is_file())
}

/// A local path from an absolute path or a `file:` URL (percent-decoded).
pub fn local_path(s: &str) -> Option<PathBuf> {
    if s.starts_with('/') {
        return Some(PathBuf::from(s));
    }
    let rest = s.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    path.starts_with('/')
        .then(|| PathBuf::from(percent_decode(path)))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the system bell plays (`kaccessrc [Bell]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bell {
    /// `SystemBell=false`.
    Off,
    /// The theme's `bell`.
    Theme,
    /// `ArtsBell=true`: `ArtsBellFile` (a URL).
    File(PathBuf),
}

pub fn bell(p: &Places) -> Bell {
    let rc = Places::cascade(&p.config, "kaccessrc");
    let get = |k| rc.get(&["Bell"], k).map(str::trim);
    if get("SystemBell") == Some("false") {
        return Bell::Off;
    }
    if get("ArtsBell") == Some("true") {
        // KWin plays `QUrl(file).toLocalFile()`; anything else plays nothing.
        return match get("ArtsBellFile").and_then(local_path) {
            Some(f) => Bell::File(f),
            None => Bell::Off,
        };
    }
    Bell::Theme
}

/// The modification time of the first existing `kdeglobals`, to notice a
/// theme change with one `stat`.
pub fn globals_stamp(p: &Places) -> Option<std::time::SystemTime> {
    p.config
        .iter()
        .find_map(|d| std::fs::metadata(d.join("kdeglobals")).ok())
        .and_then(|m| m.modified().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(tag: &str) -> (Places, PathBuf) {
        let root = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join(".cache/caelum-test")
            .join(format!("sound-kde-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["config", "etc", "data", "usr"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let p = Places {
            config: vec![root.join("config"), root.join("etc")],
            data: vec![root.join("data"), root.join("usr")],
        };
        (p, root)
    }

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn notifyrc_defaults_overrides_and_empty_actions() {
        let (p, root) = places("notifyrc");
        write(
            root.join("usr/knotifications6/polkit-kde-authentication-agent-1.notifyrc"),
            "[Global]\nName=Authentication System\n\n[Event/authenticate]\nName=Authenticate\nAction=Sound\nSound=dialog-warning-auth\n",
        );
        write(
            root.join("usr/knotifications6/plasma_workspace.notifyrc"),
            "[Event/startkde]\nSound=desktop-login\nAction=\n\n[Event/deviceAdded]\nSound=device-added\nAction=Popup|Sound\n\n[Event/notification]\nAction=\n",
        );
        assert_eq!(
            event_sound(&p, "polkit-kde-authentication-agent-1", "authenticate").as_deref(),
            Some("dialog-warning-auth")
        );
        assert_eq!(event_sound(&p, "plasma_workspace", "startkde"), None);
        assert_eq!(
            event_sound(&p, "plasma_workspace", "deviceAdded").as_deref(),
            Some("device-added")
        );
        assert_eq!(event_sound(&p, "plasma_workspace", "nothing"), None);
        // The user turns the login sound on, and a popup-only override
        // silences device events: a present key wins even when empty.
        write(
            root.join("config/plasma_workspace.notifyrc"),
            "[Event/startkde]\nAction=Sound\n\n[Event/deviceAdded]\nAction=Popup\n",
        );
        assert_eq!(
            event_sound(&p, "plasma_workspace", "startkde").as_deref(),
            Some("desktop-login")
        );
        assert_eq!(event_sound(&p, "plasma_workspace", "deviceAdded"), None);
        write(
            root.join("config/polkit-kde-authentication-agent-1.notifyrc"),
            "[Event/authenticate]\nAction=\n",
        );
        assert_eq!(
            event_sound(&p, "polkit-kde-authentication-agent-1", "authenticate"),
            None
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn globals_bell_and_files() {
        let (p, root) = places("globals");
        assert_eq!(
            SoundSettings::read(&p.globals()),
            SoundSettings {
                theme: "ocean".into(),
                enable: true
            }
        );
        write(root.join("etc/kdeglobals"), "[Sounds]\nTheme=freedesktop\n");
        write(
            root.join("config/kdeglobals"),
            "[General]\nX=1\n[Sounds]\nEnable=false\n",
        );
        assert_eq!(
            SoundSettings::read(&p.globals()),
            SoundSettings {
                theme: "freedesktop".into(),
                enable: false
            }
        );
        assert_eq!(bell(&p), Bell::Theme);
        write(
            root.join("config/kaccessrc"),
            "[Bell]\nArtsBell=true\nArtsBellFile=file:///home/x/My%20Bell.ogg\n",
        );
        assert_eq!(bell(&p), Bell::File(PathBuf::from("/home/x/My Bell.ogg")));
        write(root.join("config/kaccessrc"), "[Bell]\nSystemBell=false\n");
        assert_eq!(bell(&p), Bell::Off);
        let legacy = root.join("usr/sounds/Oxygen-Sys-App-Error.ogg");
        write(legacy.clone(), "x");
        assert_eq!(
            sound_file(&p, "Oxygen-Sys-App-Error.ogg"),
            Some(legacy.clone())
        );
        assert_eq!(sound_file(&p, legacy.to_str().unwrap()), Some(legacy));
        assert_eq!(sound_file(&p, "device-added"), None);
        let _ = std::fs::remove_dir_all(root);
    }
}
