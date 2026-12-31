//! The processed wallpaper on disk, so a lock after the first shows the
//! sharp and blurred keyframes at once instead of decoding the picture
//! again (about a second for Fedora's 4096² JXL).
//!
//! One file per key under `~/.cache/caelum/lock/`. The key is the source
//! file's identity (its resolved path, device, inode, size and
//! modification time), the output size, the fill mode, the fader's light
//! flag, the keyframe count and a format version: anything that changes
//! the frames changes the key. The file holds the key itself, checked on
//! reading, so a name collision or a stale or damaged file is a miss. Only
//! the newest few files are kept.

use crate::blur::Keyframes;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Bumped whenever the frames for the same key would differ.
const VERSION: u32 = 1;
const MAGIC: &[u8] = b"caelum-lock keyframes\n";
const SUFFIX: &str = "frames";
/// Enough for a few outputs and the previous wallpaper.
const KEEP: usize = 4;

/// `~/.cache/caelum/lock`.
pub fn dir() -> PathBuf {
    caelum_config::paths::cache_home()
        .join("caelum")
        .join("lock")
}

/// The key for `path` drawn at `size` (`None` when the file is gone).
pub fn key(
    path: &Path,
    size: (u32, u32),
    fill: caelum_config::Fill,
    light: bool,
    n: u32,
) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    let m = std::fs::metadata(&real).ok()?;
    Some(format!(
        "v{VERSION} {} dev={} ino={} len={} mtime={}.{:09} {}x{} {fill:?} light={light} n={n}",
        real.display(),
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        size.0,
        size.1
    ))
}

fn file(dir: &Path, key: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    key.hash(&mut h);
    dir.join(format!("{:016x}.{SUFFIX}", h.finish()))
}

/// The keyframes stored for `key`, if a complete file holds them.
pub fn load(dir: &Path, key: &str) -> Option<Keyframes> {
    let bytes = std::fs::read(file(dir, key)).ok()?;
    let rest = bytes.strip_prefix(MAGIC)?;
    let rest = rest.strip_prefix(key.as_bytes())?.strip_prefix(b"\n")?;
    let (head, body) = rest.split_at_checked(12)?;
    let word = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    let (w, h, count) = (word(0), word(4), word(8));
    let len = (w as usize).checked_mul(h as usize)?;
    if len == 0 || count < 2 || body.len() != len.checked_mul(count as usize)?.checked_mul(4)? {
        return None;
    }
    let frames = body
        .chunks_exact(len * 4)
        .map(|f| {
            f.chunks_exact(4)
                .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                .collect()
        })
        .collect();
    Keyframes::from_frames(w, h, frames)
}

/// Writes `k` for `key` (through a temporary file, so a reader never sees
/// half of it), then drops all but the newest few files.
pub fn store(dir: &Path, key: &str, k: &Keyframes) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = file(dir, key);
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut out = Vec::with_capacity(
        MAGIC.len() + key.len() + 13 + k.frames().iter().map(|f| f.len() * 4).sum::<usize>(),
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(key.as_bytes());
    out.push(b'\n');
    for v in [k.width, k.height, k.frames().len() as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for f in k.frames() {
        for p in f {
            out.extend_from_slice(&p.to_le_bytes());
        }
    }
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&out)?;
    drop(f);
    std::fs::rename(&tmp, &path)?;
    prune(dir);
    Ok(())
}

/// Keeps the [`KEEP`] newest cache files.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == SUFFIX))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, old) in files.into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallpaper::Pixels;

    fn scratch(name: &str) -> PathBuf {
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let d = home.join(format!(
            ".cache/caelum-test/lock-cache-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn round_trip_and_misses() {
        let d = scratch("rt");
        let src = d.join("a.png");
        std::fs::write(&src, b"picture").unwrap();
        let base = Pixels {
            width: 8,
            height: 4,
            data: (0..32).map(|i| 0xff00_0000 | (i * 0x0001_0307)).collect(),
        };
        let k = Keyframes::new(base, 2, false);
        let key = key(&src, (8, 4), caelum_config::Fill::Cover, false, 2).unwrap();
        assert!(load(&d, &key).is_none(), "empty cache");
        store(&d, &key, &k).unwrap();
        let back = load(&d, &key).expect("hit");
        assert_eq!((back.width, back.height), (8, 4));
        assert_eq!(back.frames(), k.frames());
        // Another output size, fill or flag is another key.
        let other = super::key(&src, (8, 5), caelum_config::Fill::Cover, false, 2).unwrap();
        assert!(load(&d, &other).is_none());
        // A changed source file is another key.
        std::fs::write(&src, b"another picture").unwrap();
        let changed = super::key(&src, (8, 4), caelum_config::Fill::Cover, false, 2).unwrap();
        assert_ne!(changed, key);
        // A damaged file is a miss, not a crash.
        let f = file(&d, &key);
        let bytes = std::fs::read(&f).unwrap();
        std::fs::write(&f, &bytes[..bytes.len() - 1]).unwrap();
        assert!(load(&d, &key).is_none());
        // Only the newest few stay.
        for i in 0..KEEP + 2 {
            store(&d, &format!("{key} extra {i}"), &k).unwrap();
        }
        let left = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == SUFFIX))
            .count();
        assert_eq!(left, KEEP);
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            std::fs::remove_file(e.path()).unwrap();
        }
        std::fs::remove_dir(&d).unwrap();
    }
}
