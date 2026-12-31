//! Tray icons: what an item shows, themed icons by name, and
//! StatusNotifierItem pixmaps.
//!
//! Names go to the shell's shared [`crate::icons`] (theme chain, colour
//! scheme, one cache, loaded off the UI thread); an item's own
//! `IconThemePath` is searched first. Pixmaps are the tray's own: a cache
//! keyed by a hash of the pixel bytes keeps one [`Image`] per distinct
//! frame, so an item that alternates icons (blinking for attention)
//! converts each frame once and hands wisp the same image again, which
//! wisp's diff recognises.

use crate::files::Soon;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::task::Poll;
use wisp::prelude::Image;

/// What the tray draws for an item.
#[derive(Clone, Debug, PartialEq)]
pub enum Icon {
    /// A freedesktop icon name, looked up in the user's icon theme.
    Name(String),
    /// A name looked up first in an item's own directory
    /// (StatusNotifierItem `IconThemePath`), then in the theme.
    NameIn(String, PathBuf),
    /// A ready image (a pixmap from an item, a drawn icon).
    Image(Image),
    /// Nothing to show.
    None,
}

impl Icon {
    pub fn name(name: impl Into<String>) -> Icon {
        Icon::Name(name.into())
    }

    /// The image to draw at `size` logical pixels (square), if any. A
    /// themed icon still loading draws nothing until the shell's
    /// `Msg::Redraw`.
    pub fn image(&self, size: u32) -> Option<Image> {
        match self {
            Icon::Name(n) => themed(n, size, None),
            Icon::NameIn(n, dir) => themed(n, size, Some(dir)),
            Icon::Image(i) => Some(i.clone()),
            Icon::None => None,
        }
    }
}

/// Icons from absolute paths and items' own directories, by name, size
/// and directory (the theme's icons are cached by [`crate::icons`]). An
/// AppImage's are on a mount that its own process answers for.
static LOCAL: Soon<(String, u32, Option<PathBuf>), Option<Image>> = Soon::new();

/// A themed icon by name at `size` px, never blocking on the theme: `None`
/// while [`crate::icons`] loads it, or while its file does not answer.
/// `dir` is searched first, as a flat directory and as a theme root.
pub fn themed(name: &str, size: u32, dir: Option<&Path>) -> Option<Image> {
    if name.is_empty() {
        return None;
    }
    if name.starts_with('/') || dir.is_some() {
        let key = (name.to_owned(), size, dir.map(Path::to_path_buf));
        let local = LOCAL.get(key, |(name, size, dir)| {
            let path = match dir {
                _ if name.starts_with('/') => Some(PathBuf::from(name)),
                Some(d) => in_dir(d, name, *size),
                None => None,
            };
            path.and_then(|p| crate::icons::rasterize(&p, *size, None))
        })?;
        if local.is_some() || name.starts_with('/') {
            return local;
        }
    }
    match crate::icons::poll(name, size) {
        Poll::Ready(img) => img,
        Poll::Pending => None,
    }
}

/// `name` in an item's own icon directory: `dir/name.ext`, else the file
/// of that name under it (a theme root such as `dir/hicolor/22x22/apps`)
/// whose size directory is closest to `size`, scalable counting as exact.
pub fn in_dir(dir: &Path, name: &str, size: u32) -> Option<PathBuf> {
    const EXTS: [&str; 3] = ["png", "svg", "svgz"];
    let flat = EXTS.iter().map(|e| dir.join(format!("{name}.{e}")));
    if let Some(p) = flat.into_iter().find(|p| p.is_file()) {
        return Some(p);
    }
    let mut best: Option<(u32, PathBuf)> = None;
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if depth < 4 {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            let stem_ext = p.file_stem().zip(p.extension());
            let Some((stem, ext)) = stem_ext else {
                continue;
            };
            if stem != name || !EXTS.iter().any(|x| ext == *x) {
                continue;
            }
            let dist = p
                .strip_prefix(dir)
                .ok()
                .and_then(|rel| {
                    rel.components().find_map(|c| {
                        let c = c.as_os_str().to_str()?;
                        if c == "scalable" {
                            return Some(0);
                        }
                        let n: u32 = c.split_once('x')?.0.parse().ok()?;
                        Some(n.abs_diff(size))
                    })
                })
                .unwrap_or(u32::MAX - 1);
            if best.as_ref().is_none_or(|b| dist < b.0) {
                best = Some((dist, p));
            }
        }
    }
    best.map(|b| b.1)
}

/// One frame of a StatusNotifierItem pixmap: ARGB32 in network byte order,
/// not premultiplied (the specification's `a(iiay)` element).
pub struct Pixmap<'a> {
    pub width: i32,
    pub height: i32,
    pub argb: &'a [u8],
}

/// Pixmaps by content hash. Bounded: an item that draws a new frame every
/// time (a progress ring in its icon) would otherwise grow it forever.
#[derive(Default)]
pub struct PixmapCache {
    map: HashMap<u64, Image>,
}

const PIXMAP_CACHE_MAX: usize = 64;

impl PixmapCache {
    /// The best of `frames` for `size` px: the smallest at least that big,
    /// else the largest. Converts it only on a cache miss.
    pub fn pick(&mut self, frames: &[Pixmap], size: i32) -> Option<Image> {
        let valid = frames.iter().filter(|f| {
            f.width > 0 && f.height > 0 && f.argb.len() >= f.width as usize * f.height as usize * 4
        });
        let best = valid
            .clone()
            .filter(|f| f.width.min(f.height) >= size)
            .min_by_key(|f| f.width * f.height)
            .or_else(|| valid.max_by_key(|f| f.width * f.height))?;
        let n = best.width as usize * best.height as usize * 4;
        let bytes = &best.argb[..n];
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (best.width, best.height).hash(&mut h);
        bytes.hash(&mut h);
        let key = h.finish();
        if let Some(img) = self.map.get(&key) {
            return Some(img.clone());
        }
        let px = bytes
            .chunks_exact(4)
            .map(|c| wisp::Color::rgba(c[1], c[2], c[3], c[0]).premul())
            .collect();
        let img = Image::from_premul(best.width as u32, best.height as u32, px);
        if self.map.len() >= PIXMAP_CACHE_MAX {
            self.map.clear();
        }
        self.map.insert(key, img.clone());
        Some(img)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmaps_pick_the_best_size_and_convert_each_frame_once() {
        let red = [255u8, 255, 0, 0].repeat(16 * 16);
        let big = [128u8, 0, 0, 255].repeat(32 * 32);
        let frames = [
            Pixmap {
                width: 16,
                height: 16,
                argb: &red,
            },
            Pixmap {
                width: 32,
                height: 32,
                argb: &big,
            },
        ];
        let mut c = PixmapCache::default();
        let a = c.pick(&frames, 22).unwrap();
        assert_eq!((a.width(), a.height()), (32, 32));
        // Half-transparent blue, premultiplied.
        assert_eq!(a.pixels()[0], 0x8000_0080);
        let b = c.pick(&frames, 22).unwrap();
        assert_eq!(a.id(), b.id(), "the same frame is the same image");
        let small = c.pick(&frames, 16).unwrap();
        assert_eq!(small.pixels()[0], 0xffff_0000);
        assert_eq!(c.len(), 2);
        // A frame with too few bytes is skipped.
        assert!(
            c.pick(
                &[Pixmap {
                    width: 8,
                    height: 8,
                    argb: &[0; 8]
                }],
                8
            )
            .is_none()
        );
    }
    #[test]
    fn item_directories_are_searched_flat_and_as_themes() {
        let root = PathBuf::from(std::env::var("HOME").unwrap()).join(format!(
            ".cache/caelum-tray-test/icons-{}",
            std::process::id()
        ));
        for d in ["hicolor/16x16/apps", "hicolor/48x48/apps", "flat"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "hicolor/16x16/apps/app.png",
            "hicolor/48x48/apps/app.png",
            "flat/other.svg",
        ] {
            std::fs::write(root.join(f), b"").unwrap();
        }
        assert_eq!(
            in_dir(&root, "app", 22),
            Some(root.join("hicolor/16x16/apps/app.png"))
        );
        assert_eq!(
            in_dir(&root, "app", 40),
            Some(root.join("hicolor/48x48/apps/app.png"))
        );
        assert_eq!(
            in_dir(&root.join("flat"), "other", 22),
            Some(root.join("flat/other.svg"))
        );
        assert_eq!(in_dir(&root, "missing", 22), None);
    }
}
