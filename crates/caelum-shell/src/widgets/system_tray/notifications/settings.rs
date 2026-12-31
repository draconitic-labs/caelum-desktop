//! The user's Notifications settings, kept live as plasmashell keeps them.
//!
//! System Settings' Notifications page writes `plasmanotifyrc` through
//! KConfig with the `Notify` flag, so every save emits
//! `org.kde.kconfig.notify.ConfigChanged` on the object path
//! `/plasmanotifyrc` (kconfig 6 `KConfigPrivate::notifyClients`). Like
//! plasmashell's `KConfigWatcher`, the tray item listens for exactly that
//! signal, reads the file again and applies it; it also writes the result
//! into `caelum.toml`'s `[notifications]` table, which stays the one place
//! the shell starts from.
//!
//! Like plasmashell (`Settings::registerKnownApplication`), the item adds
//! `[Applications][<entry>] Seen=true` to `plasmanotifyrc` for an
//! application it showed a popup for, so the page lists it.

use crate::bus::{self, Bus, Task};
use caelum_config::notifications::{self, Notifications};
use caelum_config::paths;
use std::path::{Path, PathBuf};

/// `plasmanotifyrc` as it is now.
pub fn read_plasma() -> Notifications {
    notifications::read(&notifications::cascade(&paths::config_home(), &notifications::config_dirs()))
}

/// Calls `changed` after every save of `plasmanotifyrc` that notifies.
pub fn watch(changed: impl Fn() + Send + 'static) -> Task<()> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.kde.kconfig.notify")
        .and_then(|b| b.member("ConfigChanged"))
        .and_then(|b| b.path("/plasmanotifyrc"))
        .map(|b| b.build())
        .expect("valid match rule");
    bus::subscribe(Bus::Session, rule, |_| Some(()), move |()| changed())
}

/// The config file the shell runs from (`CAELUM_CONFIG`, set by `main`).
pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("CAELUM_CONFIG").map(PathBuf::from)
}

/// Whether the file has no `[notifications]` table yet (written before the
/// setting existed), so it should be imported once.
pub fn missing(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
        .is_some_and(|d| !d.contains_key("notifications"))
}

/// Writes `n` as the file's `[notifications]` table, keeping everything
/// else (comments, order) as it is.
pub fn store(path: &Path, n: &Notifications) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
    let ours: toml_edit::DocumentMut = toml::to_string(n)
        .map_err(|e| e.to_string())?
        .parse()
        .map_err(|e| format!("{e}"))?;
    let mut table = ours.as_table().clone();
    table.set_implicit(false);
    doc.remove("notifications");
    // toml_edit writes tables in the order of their positions; ours come
    // after every table the file has, in their own order.
    let mut next = last_position(doc.as_table()) + 1;
    renumber(&mut table, &mut next);
    doc["notifications"] = toml_edit::Item::Table(table);
    caelum_config::Config::write_text(path, &doc.to_string()).map_err(|e| e.to_string())
}

fn last_position(t: &toml_edit::Table) -> isize {
    let mut m = t.position().unwrap_or(0);
    for (_, item) in t.iter() {
        match item {
            toml_edit::Item::Table(s) => m = m.max(last_position(s)),
            toml_edit::Item::ArrayOfTables(a) => {
                for s in a.iter() {
                    m = m.max(last_position(s));
                }
            }
            _ => {}
        }
    }
    m
}

fn renumber(t: &mut toml_edit::Table, next: &mut isize) {
    t.set_position(Some(*next));
    *next += 1;
    for (_, item) in t.iter_mut() {
        if let toml_edit::Item::Table(s) = item {
            renumber(s, next);
        }
    }
}

/// Adds `[Applications][entry]` with `Seen=true` to the user's
/// `plasmanotifyrc` when no file of the cascade has that group yet
/// (`knownApplications` is every such group). Returns whether it wrote.
pub fn register_seen(config_home: &Path, config_dirs: &[PathBuf], entry: &str) -> std::io::Result<bool> {
    let c = notifications::cascade(config_home, config_dirs);
    let known = c.0.iter().any(|f| f.groups().any(|g| g.len() == 2 && g[0] == "Applications" && g[1] == entry));
    if known || entry.is_empty() || entry.contains(['[', ']', '\n']) {
        return Ok(false);
    }
    let file = config_home.join("plasmanotifyrc");
    let mut text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("[Applications][{entry}]\nSeen=true\n"));
    std::fs::create_dir_all(config_home)?;
    let tmp = file.with_extension("caelum-tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &file)?;
    Ok(true)
}

/// Whether KNotification component `name` has events to configure
/// (`configurableNotifyRc`: a `knotifications6/<name>.notifyrc` with an
/// `[Event/…]` group).
pub fn notifyrc_has_events(name: &str) -> bool {
    if name.is_empty() || name.contains('/') {
        return false;
    }
    let mut dirs = vec![paths::data_home()];
    let data = std::env::var("XDG_DATA_DIRS").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(data.split(':').filter(|d| d.starts_with('/')).map(PathBuf::from));
    dirs.iter()
        .find_map(|d| std::fs::read_to_string(d.join("knotifications6").join(format!("{name}.notifyrc"))).ok())
        .is_some_and(|t| t.lines().any(|l| l.trim_start().starts_with("[Event/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_the_table_and_keeps_the_rest() {
        let dir = crate::sensors::scratch_dir("notify-settings");
        let f = dir.join("caelum.toml");
        std::fs::write(&f, "# mine\n[windows]\ndesktops = [\"A\"]\n\n[lock]\n").unwrap();
        assert!(missing(&f));
        let mut n = Notifications::default();
        n.apps.insert("@other".into(), Default::default());
        n.jobs.permanent_popups = false;
        store(&f, &n).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.starts_with("# mine\n[windows]"), "{text}");
        // The file's own tables stay first, ours follow as one block.
        let lock = text.find("[lock]").unwrap();
        let ours = text.find("[notifications").unwrap();
        assert!(lock < ours, "{text}");
        assert!(!text[ours..].contains("[lock]"), "{text}");
        assert!(!missing(&f));
        let back = caelum_config::Config::from_toml(&text).unwrap();
        assert_eq!(back.notifications, n);
        assert_eq!(back.windows.desktops, ["A"]);
        // Storing again replaces the table rather than adding one.
        n.jobs.permanent_popups = true;
        store(&f, &n).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(text.matches("[notifications]").count(), 1, "{text}");
        assert_eq!(caelum_config::Config::from_toml(&text).unwrap().notifications, n);
    }

    #[test]
    fn seen_is_added_once_and_not_for_known_apps() {
        let dir = crate::sensors::scratch_dir("notify-seen");
        let home = dir.join("config");
        let sys = dir.join("xdg");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::write(home.join("plasmanotifyrc"), "[Applications][google-chrome]\nSeen=true").unwrap();
        std::fs::write(sys.join("plasmanotifyrc"), "[Applications][vlc]\nShowInHistory=false\n").unwrap();
        let dirs = [sys];
        assert!(!register_seen(&home, &dirs, "vlc").unwrap());
        assert!(!register_seen(&home, &dirs, "google-chrome").unwrap());
        assert!(register_seen(&home, &dirs, "org.kde.dolphin").unwrap());
        assert!(!register_seen(&home, &dirs, "org.kde.dolphin").unwrap());
        let text = std::fs::read_to_string(home.join("plasmanotifyrc")).unwrap();
        assert_eq!(text, "[Applications][google-chrome]\nSeen=true\n\n[Applications][org.kde.dolphin]\nSeen=true\n");
    }
}
