//! Move to Trash, per the freedesktop.org trash spec, for files on the home
//! file system (`$XDG_DATA_HOME/Trash`): the `.trashinfo` file is created
//! first with `O_EXCL` (which reserves the name), then the file is renamed
//! into `files/`. Files on other file systems would need a copy; they are
//! refused, as the desktop folder is in the home directory.

use std::io::{self, Write};
#[cfg(not(target_os = "wasi"))]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub fn trash_dir() -> PathBuf {
    caelum_config::paths::data_home().join("Trash")
}

/// Moves `path` into the trash at `trash`; returns where it went.
pub fn trash(path: &Path, trash: &Path) -> io::Result<PathBuf> {
    let files = trash.join("files");
    let info = trash.join("info");
    for d in [&files, &info] {
        std::fs::create_dir_all(d)?;
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?
        .to_string_lossy()
        .into_owned();
    let abs = std::path::absolute(path)?;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    for n in 1..10_000 {
        let candidate = if n == 1 {
            name.clone()
        } else {
            format!("{stem}.{n}{ext}")
        };
        let info_path = info.join(format!("{candidate}.trashinfo"));
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(not(target_os = "wasi"))]
        o.mode(0o600);
        let mut f = match o.open(&info_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        write!(
            f,
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            encode(&abs.to_string_lossy()),
            now_local()
        )?;
        let dest = files.join(&candidate);
        if dest.symlink_metadata().is_ok() {
            // A stale file without info: keep looking.
            continue;
        }
        return match std::fs::rename(path, &dest) {
            Ok(()) => Ok(dest),
            Err(e) => {
                let _ = std::fs::remove_file(&info_path);
                Err(e)
            }
        };
    }
    Err(io::Error::other("no free name in the trash"))
}

/// Percent-encodes a path as the spec asks (RFC 2396 escaping, `/` kept).
fn encode(p: &str) -> String {
    let mut out = String::new();
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~!*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `YYYY-MM-DDThh:mm:ss` in local time.
#[cfg(target_os = "wasi")]
fn now_local() -> String {
    jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S").to_string()
}

/// As above.
#[cfg(not(target_os = "wasi"))]
fn now_local() -> String {
    // SAFETY: time(NULL) and localtime_r into a zeroed struct.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trashes_with_info_and_unique_names() {
        let d = crate::wallpaper::mailbox::tests::scratch("trash");
        let bin = d.join("Trash");
        std::fs::write(d.join("a b.txt"), "1").unwrap();
        let to = trash(&d.join("a b.txt"), &bin).unwrap();
        assert_eq!(to, bin.join("files/a b.txt"));
        let info = std::fs::read_to_string(bin.join("info/a b.txt.trashinfo")).unwrap();
        assert!(
            info.starts_with("[Trash Info]\nPath=") && info.contains("a%20b.txt\nDeletionDate=20"),
            "{info}"
        );
        std::fs::write(d.join("a b.txt"), "2").unwrap();
        assert_eq!(
            trash(&d.join("a b.txt"), &bin).unwrap(),
            bin.join("files/a b.2.txt")
        );
        assert!(!d.join("a b.txt").exists());
        std::fs::remove_dir_all(d).unwrap();
    }
}
