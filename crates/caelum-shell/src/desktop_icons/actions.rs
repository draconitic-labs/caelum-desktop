//! What the desktop's items and menu do. Every function here may block on
//! the file system or D-Bus, so the shell runs them on a thread. With
//! `CAELUM_LAUNCHER_DRY_RUN=1` (as for the launcher) launches and D-Bus
//! calls are printed instead of made; file operations still happen.

use super::model::{Entry, Open};
use crate::apps::{self, DesktopEntry, Launch};
#[cfg(not(target_os = "wasi"))]
use std::ffi::CString;
#[cfg(not(target_os = "wasi"))]
use std::os::unix::ffi::OsStrExt;
#[cfg(not(target_os = "wasi"))]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn dry_run() -> bool {
    std::env::var_os("CAELUM_LAUNCHER_DRY_RUN").is_some_and(|v| v != "0")
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A `file://` URL with the path percent-encoded.
pub fn file_url(p: &Path) -> String {
    let mut out = String::from("file://");
    for b in p.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~!*'()".contains(b) {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Opens an item: launches a trusted launcher, opens anything else with
/// its default application.
pub fn open(e: &Entry) -> Result<(), String> {
    match &e.open {
        Open::Untrusted => Err(format!(
            "{}: not executable and not an installed application; refusing to run it",
            e.name
        )),
        Open::App(app) if dry_run() => {
            println!("caelum-shell: launch {}", app.id);
            Ok(())
        }
        Open::App(app) => apps::launch(app, &Launch::default()).map_err(err),
        Open::Uri(_) if dry_run() => {
            println!("caelum-shell: open {}", file_url(&e.path));
            Ok(())
        }
        Open::Uri(uri) => apps::open_uri(uri).map_err(err),
    }
}

/// Opens `paths` with the application `app`.
pub fn open_with(app: &DesktopEntry, paths: &[PathBuf]) -> Result<(), String> {
    let uris: Vec<String> = paths.iter().map(|p| file_url(p)).collect();
    if dry_run() {
        println!("caelum-shell: launch {} {}", app.id, uris.join(" "));
        return Ok(());
    }
    apps::launch(
        app,
        &Launch {
            uris: &uris,
            ..Launch::default()
        },
    )
    .map_err(err)
}

/// Applications that open `mime`, the default first, then by name (at
/// most `max`): `(id, name, icon)`. Empty until the index is loaded.
pub fn handlers(mime: &str, max: usize) -> Vec<(String, String, String)> {
    let Some(idx) = apps::try_index() else {
        return Vec::new();
    };
    let desktops = apps::desktop_names();
    let default = apps::default_for(mime, &idx, &desktops);
    let mut list: Vec<&DesktopEntry> = idx
        .apps
        .iter()
        .map(|a| &**a)
        .filter(|a| !a.hidden && a.shown_in(&desktops) && a.mime_types.iter().any(|m| m == mime))
        .collect();
    list.sort_by_key(|a| (Some(&a.id) != default.as_ref(), a.name.to_lowercase()));
    list.into_iter()
        .take(max)
        .map(|a| (a.id.clone(), a.name.clone(), a.icon.clone()))
        .collect()
}

/// A name for a new item in `dir` that is free: `base`, then `base 2`, ...
/// (before the extension).
fn create_unique(
    dir: &Path,
    base: &str,
    ext: &str,
    make: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<String, String> {
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{base}{ext}")
        } else {
            format!("{base} {n}{ext}")
        };
        match make(&dir.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(err(e)),
        }
    }
    Err("no free name".into())
}

/// Creates "New Folder" (or "Text File.txt") in `dir`; returns its name.
pub fn create(dir: &Path, folder: bool) -> Result<String, String> {
    if folder {
        create_unique(dir, "New Folder", "", |p| std::fs::create_dir(p))
    } else {
        create_unique(dir, "Text File", ".txt", |p| {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(not(target_os = "wasi"))]
            o.mode(0o644);
            o.open(p)
                .map(|_| ())
        })
    }
}

/// `text` with `Name=` set to `name` in the `[Desktop Entry]` group and
/// its translations dropped (they would hide the new name).
pub fn set_desktop_name(text: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len() + name.len());
    let mut in_main = false;
    let mut done = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            if in_main && !done {
                out.push_str(&format!("Name={name}\n"));
                done = true;
            }
            in_main = t.trim_end() == "[Desktop Entry]";
        } else if in_main {
            let key = t.split('=').next().unwrap_or("").trim_end();
            if key == "Name" {
                if !done {
                    out.push_str(&format!("Name={name}\n"));
                    done = true;
                }
                continue;
            }
            if key.starts_with("Name[") {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if in_main && !done {
        out.push_str(&format!("Name={name}\n"));
    }
    out
}

#[cfg(target_os = "wasi")]
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.symlink_metadata().is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

#[cfg(not(target_os = "wasi"))]
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    let (a, b) = (
        CString::new(from.as_os_str().as_bytes())?,
        CString::new(to.as_os_str().as_bytes())?,
    );
    // SAFETY: NUL-terminated paths; AT_FDCWD for both.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Renames an item, returning its new file name. A launcher keeps its file
/// and gets a new `Name=`, as in Plasma; a linked launcher (an installed
/// application) becomes a copy of its own, executable so it stays trusted.
/// Anything else is renamed, never over an existing file.
pub fn rename(e: &Entry, new: &str) -> Result<String, String> {
    let new = new.trim();
    if new.is_empty() || new == "." || new == ".." || new.contains('/') {
        return Err(format!("{new:?} is not a file name"));
    }
    if e.name.ends_with(".desktop") && !matches!(e.open, Open::Uri(_)) {
        if new == e.label {
            return Ok(e.name.clone());
        }
        let text = std::fs::read_to_string(&e.path).map_err(err)?;
        let out = set_desktop_name(&text, new);
        #[cfg(not(target_os = "wasi"))]
        // The copy of a link is as trusted as the link was, no more.
        let mode = match (e.link, &e.open) {
            (true, Open::App(_)) => 0o755,
            (true, _) => 0o644,
            (false, _) => e.path.metadata().map_err(err)?.permissions().mode() & 0o7777,
        };
        let dir = e.path.parent().ok_or("no folder")?;
        let tmp = dir.join(format!(".{}.caelum-tmp", e.name));
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(not(target_os = "wasi"))]
        o.mode(mode);
        o.open(&tmp)
            .and_then(|mut f| std::io::Write::write_all(&mut f, out.as_bytes()))
            .map_err(err)?;
        #[cfg(not(target_os = "wasi"))]
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(err)?;
        return std::fs::rename(&tmp, &e.path)
            .map(|()| e.name.clone())
            .map_err(err);
    }
    if new == e.name {
        return Ok(new.to_owned());
    }
    let to = e.path.with_file_name(new);
    rename_noreplace(&e.path, &to)
        .map(|()| new.to_owned())
        .map_err(|x| format!("{new}: {x}"))
}

/// The terminal KDE is set to use (`kdeglobals [General] TerminalService`),
/// else Konsole.
fn terminal_id() -> String {
    let path = caelum_config::paths::config_home().join("kdeglobals");
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut general = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            general = t == "[General]";
        } else if general && let Some(v) = t.strip_prefix("TerminalService=") {
            return v.trim().to_owned();
        }
    }
    "org.kde.konsole.desktop".into()
}

/// Starts the terminal in `dir`, as its own transient service.
pub fn terminal(dir: &Path) -> Result<(), String> {
    let idx = apps::index();
    let id = terminal_id();
    let entry = idx
        .get(&id)
        .or_else(|| idx.get("org.kde.konsole.desktop"))
        .ok_or_else(|| format!("no terminal ({id})"))?;
    let mut req = apps::unit_request(entry, &Launch::default()).map_err(err)?;
    req.working_dir = dir.to_string_lossy().into_owned();
    if dry_run() {
        println!("caelum-shell: launch {} in {}", entry.id, req.working_dir);
        return Ok(());
    }
    #[cfg(target_os = "wasi")]
    {
        crate::web::launch_app(&entry.id, &[req.working_dir]);
        Ok(())
    }
    #[cfg(not(target_os = "wasi"))]
    {
    let started = async_io::block_on(async {
        apps::start_unit(&zbus::Connection::session().await?, &req).await
    });
    match started {
        Ok(_) => Ok(()),
        Err(_) => apps::spawn(&req).map_err(err),
    }
    }
}

/// The file manager's properties dialog for `paths`
/// (`org.freedesktop.FileManager1.ShowItemProperties`, which Dolphin
/// implements).
pub fn properties(paths: &[PathBuf]) -> Result<(), String> {
    let uris: Vec<String> = paths.iter().map(|p| file_url(p)).collect();
    if dry_run() {
        println!("caelum-shell: properties {}", uris.join(" "));
        return Ok(());
    }
    #[cfg(target_os = "wasi")]
    {
        Err("no properties here".into())
    }
    #[cfg(not(target_os = "wasi"))]
    async_io::block_on(async {
        let c = zbus::Connection::session().await?;
        c.call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItemProperties",
            &(uris, ""),
        )
        .await
        .map(|_| ())
    })
    .map_err(err)
}

/// Deskloop's picker when it is the wallpaper and installed, else the
/// config file the shell reads, in its default editor.
pub fn configure_wallpaper(deskloop: bool) -> Result<(), String> {
    #[cfg(target_os = "wasi")]
    if let Some(e) = apps::index().get("diorama.desktop") {
        return apps::launch(e, &Launch::default()).map_err(err);
    }
    if deskloop && let Some(e) = apps::index().get("deskloop.desktop") {
        if dry_run() {
            println!("caelum-shell: launch {}", e.id);
            return Ok(());
        }
        return apps::launch(e, &Launch::default()).map_err(err);
    }
    let file = std::env::var_os("CAELUM_CONFIG")
        .map_or_else(caelum_config::paths::config_file, PathBuf::from);
    if dry_run() {
        println!("caelum-shell: open {}", file_url(&file));
        return Ok(());
    }
    apps::open_uri(&file.to_string_lossy()).map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::Locale;

    #[test]
    fn launcher_names_replace_their_translations() {
        let t = "[Desktop Entry]\nType=Application\nName=Old\nName[de]=Alt\nExec=x\n\n[Desktop Action new]\nName=New Window\n";
        assert_eq!(
            set_desktop_name(t, "Mine"),
            "[Desktop Entry]\nType=Application\nName=Mine\nExec=x\n\n[Desktop Action new]\nName=New Window\n"
        );
        assert_eq!(
            set_desktop_name("[Desktop Entry]\nExec=x\n", "A"),
            "[Desktop Entry]\nExec=x\nName=A\n"
        );
    }

    #[test]
    fn creates_renames_and_never_overwrites() {
        let d = crate::wallpaper::mailbox::tests::scratch("icons-actions");
        assert_eq!(create(&d, true).unwrap(), "New Folder");
        assert_eq!(create(&d, true).unwrap(), "New Folder 2");
        assert_eq!(create(&d, false).unwrap(), "Text File.txt");
        assert_eq!(create(&d, false).unwrap(), "Text File 2.txt");
        let db = super::super::mime::MimeDb::default();
        let locale = Locale::parse("C");
        let entry =
            |n: &str| super::super::model::entry(&d.join(n), n.to_owned(), &db, &locale, &|_| true);
        assert!(
            rename(&entry("Text File.txt"), "Text File 2.txt").is_err(),
            "taken"
        );
        assert_eq!(
            rename(&entry("Text File.txt"), "notes.txt").unwrap(),
            "notes.txt"
        );
        assert!(d.join("notes.txt").exists() && d.join("Text File 2.txt").exists());
        assert!(rename(&entry("notes.txt"), "a/b").is_err());
        // A launcher keeps its file name and mode, with a new Name=.
        std::fs::write(
            d.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nName=App\nExec=true\n",
        )
        .unwrap();
        std::fs::set_permissions(
            d.join("app.desktop"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            rename(&entry("app.desktop"), "My App").unwrap(),
            "app.desktop"
        );
        let after = entry("app.desktop");
        assert_eq!(after.label, "My App");
        assert!(matches!(after.open, Open::App(_)), "still trusted");
        assert_eq!(
            std::fs::metadata(d.join("app.desktop"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn urls_are_percent_encoded() {
        assert_eq!(
            file_url(Path::new("/home/u/Desktop/Web Sites - 2 TB SSD")),
            "file:///home/u/Desktop/Web%20Sites%20-%202%20TB%20SSD"
        );
    }
}
