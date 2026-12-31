//! Where screenshots go and how they are named to the application.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The user's pictures directory: `XDG_PICTURES_DIR` from
/// `$XDG_CONFIG_HOME/user-dirs.dirs`, else `~/Pictures` (where KDE's portal
/// saves its screenshots too).
pub fn pictures_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| user_dir(&text, "XDG_PICTURES_DIR", &home))
        .unwrap_or_else(|| home.join("Pictures"))
}

/// One entry of a `user-dirs.dirs` file: `KEY="$HOME/…"` or `KEY="/…"`.
fn user_dir(text: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .find_map(|l| l.trim().strip_prefix(key)?.trim_start().strip_prefix('='))?;
    let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
    if let Some(rest) = value.strip_prefix("$HOME") {
        let rest = rest.trim_start_matches('/');
        // "$HOME/" alone means the home directory itself: the user turned the folder off.
        return (!rest.is_empty()).then(|| home.join(rest));
    }
    value.starts_with('/').then(|| PathBuf::from(value))
}

/// A path in `dir` named for local time `t` like KDE's portal names them,
/// `Screenshot_20261212_153000.png`, with `-2`, `-3`… while `taken` says
/// the name is in use.
pub fn screenshot_path(dir: &Path, t: libc::time_t, taken: impl Fn(&Path) -> bool) -> PathBuf {
    // SAFETY: a zeroed tm is a valid out-parameter; localtime_r fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::localtime_r(&t, &mut tm) };
    let stem = format!(
        "Screenshot_{:04}{:02}{:02}_{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let mut path = dir.join(format!("{stem}.png"));
    let mut n = 2;
    while taken(&path) {
        path = dir.join(format!("{stem}-{n}.png"));
        n += 1;
    }
    path
}

/// `file://` URI of an absolute path, bytes outside the unreserved set
/// percent-encoded (RFC 3986 and 8089).
pub fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/u");
        let text =
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_PICTURES_DIR=\"$HOME/Bilder\"\n";
        assert_eq!(
            user_dir(text, "XDG_PICTURES_DIR", home),
            Some(PathBuf::from("/home/u/Bilder"))
        );
        assert_eq!(
            user_dir("XDG_PICTURES_DIR=\"/data/pics\"", "XDG_PICTURES_DIR", home),
            Some(PathBuf::from("/data/pics"))
        );
        assert_eq!(
            user_dir("XDG_PICTURES_DIR=\"$HOME/\"", "XDG_PICTURES_DIR", home),
            None
        );
        assert_eq!(
            user_dir("XDG_PICTURES_DIR=\"relative\"", "XDG_PICTURES_DIR", home),
            None
        );
        assert_eq!(user_dir(text, "XDG_MUSIC_DIR", home), None);
    }

    #[test]
    fn names_and_uris() {
        // Beside the test binary, in the target directory.
        let exe = std::env::current_exe().unwrap();
        let dir = exe
            .parent()
            .unwrap()
            .join(format!("caelum-portal-files-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = screenshot_path(&dir, 0, Path::exists);
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        // The epoch in local time: 1969-12-31 or 1970-01-01.
        assert!(name.starts_with("Screenshot_19"), "{name}");
        assert_eq!(name.len(), "Screenshot_19700101_000000.png".len());
        std::fs::write(&p, b"x").unwrap();
        let q = screenshot_path(&dir, 0, Path::exists);
        assert!(q.to_str().unwrap().ends_with("-2.png"), "{q:?}");
        std::fs::remove_file(&p).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(
            file_uri(Path::new("/home/u/My Pictures/a#b%.png")),
            "file:///home/u/My%20Pictures/a%23b%25.png"
        );
        assert_eq!(file_uri(Path::new("/tmp/é")), "file:///tmp/%C3%A9");
    }
}
