//! What is on the desktop: one entry per visible file of the folder, with
//! the label, icon and way to open it that Plasma's folder view shows.

use super::mime::MimeDb;
use crate::apps::{DesktopEntry, Locale};
#[cfg(not(target_os = "wasi"))]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// How an entry opens.
#[derive(Clone, Debug, PartialEq)]
pub enum Open {
    /// A trusted application launcher.
    App(Box<DesktopEntry>),
    /// A launcher that is neither executable nor installed: KIO asks before
    /// running such a file; Caelum refuses it.
    Untrusted,
    /// A file, folder or URL, through its default application.
    Uri(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The file name: the key for saved cells.
    pub name: String,
    pub path: PathBuf,
    pub label: String,
    /// Icon name or absolute path.
    pub icon: String,
    pub open: Open,
    pub mime: String,
    /// A symbolic link (Plasma sets the label in italics).
    pub link: bool,
    pub dir: bool,
}

/// Where installed launchers live: a `.desktop` file linked from here is
/// trusted even though the link itself is not executable.
fn installed(target: &Path) -> bool {
    let home = caelum_config::paths::data_home();
    [
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
        home.join("applications"),
        home.join("flatpak/exports/share/applications"),
    ]
    .iter()
    .any(|d| target.starts_with(d))
}

/// Reads the folder: hidden files are left out (Plasma's default), and the
/// rest come sorted by name (unsaved entries fill cells in this order).
/// `icon_ok` says whether the icon theme has a name, to pick the first of
/// a type's icon names that exists.
pub fn scan(
    dir: &Path,
    db: &MimeDb,
    locale: &Locale,
    icon_ok: &dyn Fn(&str) -> bool,
) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = read
        .filter_map(Result::ok)
        .filter_map(|d| {
            let name = d.file_name().into_string().ok()?;
            (!name.starts_with('.')).then(|| entry(&d.path(), name, db, locale, icon_ok))
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn entry(
    path: &Path,
    name: String,
    db: &MimeDb,
    locale: &Locale,
    icon_ok: &dyn Fn(&str) -> bool,
) -> Entry {
    let link = path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink());
    let meta = path.metadata().ok();
    let dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let pick = |names: Vec<String>| {
        names
            .iter()
            .find(|n| icon_ok(n))
            .cloned()
            .unwrap_or_else(|| "unknown".into())
    };
    if dir {
        return Entry {
            label: name.clone(),
            icon: pick(vec!["folder".into()]),
            open: Open::Uri(path.to_string_lossy().into_owned()),
            mime: "inode/directory".into(),
            name,
            path: path.to_owned(),
            link,
            dir,
        };
    }
    if let Some(stem) = name.strip_suffix(".desktop")
        && let Some(e) = DesktopEntry::load(&name, path, locale)
    {
        let target = path.canonicalize().unwrap_or_else(|_| path.to_owned());
#[cfg(target_os = "wasi")]
        let executable = false;
        #[cfg(not(target_os = "wasi"))]
        let executable = meta
            .as_ref()
            .is_some_and(|m| m.permissions().mode() & 0o111 != 0);
        let open = if e.url.is_some() || executable || installed(&target) {
            Open::App(Box::new(e.clone()))
        } else {
            Open::Untrusted
        };
        let label = if e.name.is_empty() {
            stem.to_owned()
        } else {
            e.name.clone()
        };
        let icon = if e.icon.is_empty() {
            "application-x-executable".to_owned()
        } else {
            e.icon.clone()
        };
        return Entry {
            label,
            icon,
            open,
            mime: "application/x-desktop".into(),
            name,
            path: path.to_owned(),
            link,
            dir,
        };
    }
    let mime = db.for_name(&name);
    Entry {
        label: name.clone(),
        icon: pick(db.icons(&mime)),
        open: Open::Uri(path.to_string_lossy().into_owned()),
        mime,
        name,
        path: path.to_owned(),
        link,
        dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_like_the_folder_view() {
        let d = crate::wallpaper::mailbox::tests::scratch("icons-scan");
        std::fs::write(d.join(".directory"), "[Desktop Entry]\n").unwrap();
        std::fs::write(d.join("notes.md"), "# hi\n").unwrap();
        std::fs::create_dir(d.join("Folder")).unwrap();
        let app = "[Desktop Entry]\nType=Application\nName=My App\nIcon=my-app\nExec=true\n";
        std::fs::write(d.join("mine.desktop"), app).unwrap();
        std::fs::set_permissions(
            d.join("mine.desktop"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(d.join("strange.desktop"), app.replace("My App", "Strange")).unwrap();
        std::os::unix::fs::symlink(d.join("Folder"), d.join("Link")).unwrap();
        let mut db = MimeDb::default();
        db.add_globs("50:text/markdown:*.md\n");
        let entries = scan(&d, &db, &Locale::parse("C"), &|n| n != "text-markdown");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Folder",
                "Link",
                "mine.desktop",
                "notes.md",
                "strange.desktop"
            ],
            "hidden files left out, sorted"
        );
        let by = |n: &str| entries.iter().find(|e| e.name == n).unwrap();
        assert!(by("Folder").dir && !by("Folder").link);
        assert!(by("Link").dir && by("Link").link);
        assert_eq!(
            (
                by("mine.desktop").label.as_str(),
                by("mine.desktop").icon.as_str()
            ),
            ("My App", "my-app")
        );
        assert!(matches!(by("mine.desktop").open, Open::App(_)));
        assert_eq!(
            by("strange.desktop").open,
            Open::Untrusted,
            "not executable, not installed"
        );
        assert_eq!(by("notes.md").mime, "text/markdown");
        assert_eq!(
            by("notes.md").icon,
            "text-x-generic",
            "the first icon name the theme has"
        );
        std::fs::remove_dir_all(d).unwrap();
    }
}
