//! Weather icons: the icon theme's `weather-*` icons (through the shared
//! `crate::icons`) and the original widget's `wi-*` set and other files
//! read at run time from installed Plasma widgets, symbolic ones drawn in
//! a given colour. Without the `wi-*` set, views use the theme's icon of
//! the same meaning.

use crate::files::Soon;
use std::path::{Path, PathBuf};
use wisp::Color;
use wisp::prelude::Image;

type Key = (PathBuf, u32, u32);

/// `$XDG_DATA_HOME` then `$XDG_DATA_DIRS`, as the freedesktop specs order them.
pub fn data_dirs() -> Vec<PathBuf> {
    let home = crate::files::home();
    let mut dirs = vec![
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share")),
    ];
    dirs.extend(
        std::env::var("XDG_DATA_DIRS")
            .unwrap_or_else(|_| "/usr/local/share:/usr/share".into())
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );
    dirs
}

/// The original widget's icon directory (`…/contents/icons`), if installed.
pub fn plasmoid_dir() -> Option<PathBuf> {
    thread_local! {
        static DIR: Option<PathBuf> = super::notify::plasmoid_icon_dir();
    }
    DIR.with(Clone::clone)
}

/// `wi-<stem>.svg` from the original's `set` (`symbolic`, `flat-color`) at
/// the nearest bundled size.
pub fn wi(set: &str, stem: &str, px: u32) -> Option<PathBuf> {
    static FOUND: Soon<(String, String, u32), Option<PathBuf>> = Soon::new();
    let dir = plasmoid_dir()?;
    FOUND.get((set.into(), stem.into(), px), move |(set, stem, px)| {
        let sizes = [16, 22, 24, 32];
        let best = sizes.iter().copied().find(|s| s >= px).unwrap_or(32);
        std::iter::once(best)
            .chain(sizes.iter().rev().copied())
            .map(|s| {
                dir.join(set)
                    .join(s.to_string())
                    .join(format!("wi-{stem}.svg"))
            })
            .find(|p| p.is_file())
    })?
}

fn css(color: Color) -> String {
    let c = format!(
        "rgba({},{},{},{:.3})",
        color.r,
        color.g,
        color.b,
        f32::from(color.a) / 255.0
    );
    format!(
        "svg {{ color: {c}; }} .ColorScheme-Text {{ color: {c}; }} \
         .ColorScheme-Highlight {{ color: {c}; }}"
    )
}

/// Rasterizes the icon at `path` into `px`×`px`; with `color`, symbolic
/// icons (`currentColor`, Breeze's `ColorScheme-Text`) take that colour.
pub fn raster(path: &Path, px: u32, color: Option<Color>) -> Option<Image> {
    static DRAWN: Soon<Key, Option<Image>> = Soon::new();
    let key = (
        path.to_path_buf(),
        px,
        color.map_or(0, |c| u32::from_be_bytes([c.r, c.g, c.b, c.a]) | 1),
    );
    DRAWN.get(key, move |(path, px, _)| load(path, *px, color))?
}

fn load(path: &Path, px: u32, color: Option<Color>) -> Option<Image> {
    use resvg::{tiny_skia, usvg};
    let bytes = std::fs::read(path).ok()?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        return Image::from_png(&bytes).ok();
    }
    let options = usvg::Options {
        style_sheet: color.map(css),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(&bytes, &options, &usvg::Resolvers::default()).ok()?;
    let s = tree.size();
    let px = px.max(1);
    let k = (px as f32 / s.width()).min(px as f32 / s.height());
    let (dx, dy) = (
        (px as f32 - s.width() * k) / 2.0,
        (px as f32 - s.height() * k) / 2.0,
    );
    let mut pm = tiny_skia::Pixmap::new(px, px)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_row(k, 0.0, 0.0, k, dx, dy),
        &mut pm.as_mut(),
    );
    // tiny-skia: premultiplied RGBA bytes; wisp: premultiplied 0xAARRGGBB.
    let pixels = pm
        .data()
        .chunks_exact(4)
        .map(|c| u32::from_be_bytes([c[3], c[0], c[1], c[2]]))
        .collect();
    Some(Image::from_premul(px, px, pixels))
}

/// A theme icon by name, through the shared icon cache (in the theme's
/// colours).
pub fn themed(name: &str, px: u32) -> Option<Image> {
    crate::icons::soon(name, px)
}
