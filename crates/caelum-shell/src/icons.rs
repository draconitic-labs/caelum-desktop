//! Freedesktop icon themes: lookup, rasterizing and a shared cache.
//!
//! Lookup follows KIconLoader (what the user's Plasma shows), not only
//! the spec: the configured theme, its `Inherits` chain and `hicolor`; per
//! theme the name, then its dash-truncated fallbacks (`a-b-symbolic` →
//! `a-symbolic` → `a`); scaled directories at exact size first, then the
//! "prefer downscaling" fold over unscaled ones; extensions `.png`,
//! `.svgz`, `.svg`, `.xpm`; finally unthemed `icons/` and `pixmaps/`.
//!
//! Which directories hold a name comes from each theme's GTK
//! `icon-theme.cache` (a hash table on disk, checked for freshness the way
//! KDE does), so a lookup makes no system calls. A theme without a fresh
//! cache is indexed once by `readdir`.
//!
//! Widgets use the process-wide cache: [`get`] returns a rasterized icon
//! at once if it is cached and otherwise queues it for a background worker
//! and returns `None`; [`subscribe`] hears when queued icons are ready.
//!
//! ```no_run
//! # use caelum_shell::icons;
//! # use wisp::prelude::*;
//! # fn f<M: 'static>() -> Element<M> {
//! icons::view("org.kde.dolphin", 32.0) // an image, or empty space until loaded
//! # }
//! ```

use crate::files::{Bytes, read_system};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::Poll;
use std::time::SystemTime;
use wisp::image::Image;
use wisp::ui::Element;

// ---------------------------------------------------------------------------
// index.theme

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Fixed,
    Scalable,
    Threshold,
}

/// One `[dir]` section of `index.theme`, at one base directory.
#[derive(Clone, Debug)]
struct Dir {
    /// Index into [`Theme::bases`].
    base: u16,
    /// Relative path, e.g. `apps/48`.
    rel: Box<str>,
    size: i32,
    scale: i32,
    kind: Kind,
    min: i32,
    max: i32,
    threshold: i32,
}

impl Dir {
    /// KIconTheme's `dw`: how far this directory's icons are from `size`
    /// (negative: they would have to be scaled up).
    fn delta(&self, size: i32) -> i32 {
        match self.kind {
            Kind::Fixed => self.size - size,
            Kind::Scalable if size < self.min => self.min - size,
            Kind::Scalable if size > self.max => self.max - size,
            Kind::Scalable => 0,
            Kind::Threshold if size < self.size - self.threshold => {
                self.size - self.threshold - size
            }
            Kind::Threshold if size > self.size + self.threshold => {
                self.size + self.threshold - size
            }
            Kind::Threshold => 0,
        }
    }

    fn matches_exactly(&self, size: i32) -> bool {
        match self.kind {
            Kind::Fixed => self.size == size,
            Kind::Scalable => self.min <= size && size <= self.max,
            Kind::Threshold => (self.size - size).abs() <= self.threshold,
        }
    }
}

/// A minimal INI reader: `[group]` → key → value, first occurrence wins.
fn parse_ini(text: &str) -> HashMap<&str, HashMap<&str, &str>> {
    let mut out: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut group = "";
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(g) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = g;
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.entry(group)
                .or_default()
                .entry(k.trim())
                .or_insert(v.trim());
        }
    }
    out
}

fn list(v: Option<&&str>) -> Vec<String> {
    v.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// The context names KIconTheme accepts; a directory with another context
/// (`Stock`, `FileSystems`, `Legacy`, `UI`, ...) is ignored, as in Plasma.
const CONTEXTS: &[&str] = &[
    "",
    "Devices",
    "MimeTypes",
    "Applications",
    "Actions",
    "Animations",
    "Categories",
    "Emblems",
    "Emotes",
    "International",
    "Places",
    "Status",
];

fn parse_dir(base: u16, rel: &str, g: Option<&HashMap<&str, &str>>) -> Option<Dir> {
    let g = g?;
    let num = |k: &str| g.get(k).and_then(|v| v.parse::<i32>().ok());
    let size = num("Size").filter(|&s| s != 0)?;
    if !CONTEXTS.contains(&g.get("Context").copied().unwrap_or("")) {
        return None;
    }
    let kind = match g.get("Type").copied().unwrap_or("Threshold") {
        "Fixed" => Kind::Fixed,
        "Scalable" => Kind::Scalable,
        "Threshold" => Kind::Threshold,
        _ => return None,
    };
    Some(Dir {
        base,
        rel: rel.into(),
        size,
        scale: num("Scale").unwrap_or(1),
        kind,
        min: num("MinSize").unwrap_or(size),
        max: num("MaxSize").unwrap_or(size),
        threshold: num("Threshold").unwrap_or(2),
    })
}

// ---------------------------------------------------------------------------
// Which directories hold a name: the GTK cache, or a readdir index.

/// File-type bits, as `gtk-update-icon-cache` writes them
/// (`tools/updateiconcache.c`; its design note lists other values).
const XPM: u16 = 1;
const SVG: u16 = 2;
const PNG: u16 = 4;
/// Not written by the cache: `.svgz`, found by the readdir index only.
const SVGZ: u16 = 16;

/// The extensions in KIconTheme's order, with their bit.
const EXTENSIONS: [(&str, u16); 4] = [(".png", PNG), (".svgz", SVGZ), (".svg", SVG), (".xpm", XPM)];

/// A `gtk-update-icon-cache` file, with every read bounds-checked (a
/// corrupt file yields no hits, never a panic).
struct GtkCache {
    data: Bytes,
    /// For each of the cache's directory indices, the theme's [`Dir`]
    /// index at this base, if `index.theme` lists it.
    dir_map: Vec<Option<u32>>,
}

impl GtkCache {
    fn u16(&self, at: u32) -> Option<u16> {
        let at = at as usize;
        Some(u16::from_be_bytes(
            self.data.get(at..at + 2)?.try_into().ok()?,
        ))
    }

    fn u32(&self, at: u32) -> Option<u32> {
        let at = at as usize;
        Some(u32::from_be_bytes(
            self.data.get(at..at + 4)?.try_into().ok()?,
        ))
    }

    fn cstr(&self, at: u32) -> Option<&[u8]> {
        let rest = self.data.get(at as usize..)?;
        Some(&rest[..rest.iter().position(|&b| b == 0)?])
    }

    /// GTK's `icon_name_hash` (bytes as signed chars).
    fn hash(name: &[u8]) -> u32 {
        let mut it = name.iter().map(|&b| b as i8 as i32 as u32);
        let Some(first) = it.next() else { return 0 };
        it.fold(first, |h, c| (h << 5).wrapping_sub(h).wrapping_add(c))
    }

    fn directories(&self) -> Option<Vec<&[u8]>> {
        let list = self.u32(8)?;
        let n = self.u32(list)?;
        (0..n)
            .map(|i| self.cstr(self.u32(list + 4 + 4 * i)?))
            .collect()
    }

    /// `(cache directory index, flags)` for every directory holding `name`.
    fn images(&self, name: &str) -> Vec<(u16, u16)> {
        self.try_images(name.as_bytes()).unwrap_or_default()
    }

    fn try_images(&self, name: &[u8]) -> Option<Vec<(u16, u16)>> {
        let hash_at = self.u32(4)?;
        let buckets = self.u32(hash_at)?;
        if buckets == 0 {
            return None;
        }
        let mut chain = self.u32(hash_at + 4 + 4 * (Self::hash(name) % buckets))?;
        // A corrupt file could loop; real chains are a few entries long.
        for _ in 0..4096 {
            if chain == u32::MAX {
                return None;
            }
            if self.cstr(self.u32(chain + 4)?)? == name {
                let list = self.u32(chain + 8)?;
                let n = self.u32(list)?;
                return (0..n.min(4096))
                    .map(|i| Some((self.u16(list + 4 + 8 * i)?, self.u16(list + 6 + 8 * i)?)))
                    .collect();
            }
            chain = self.u32(chain)?;
        }
        None
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

/// One base directory of a theme (`/usr/share/icons/breeze-dark`).
struct Base {
    root: PathBuf,
    index: Index,
    /// `.svgz` files, which the GTK cache does not index, from the
    /// scalable directories (where every `.svgz` on this machine lives).
    svgz: HashMap<Box<str>, Vec<(u32, u16)>>,
}

enum Index {
    Cache(GtkCache),
    /// name → (theme directory index, flags).
    Scan(HashMap<Box<str>, Vec<(u32, u16)>>),
}

impl Base {
    /// Loads the cache if it is fresh by KDE's rule (not older than the
    /// theme directory or any directory it indexes), else scans `dirs`.
    fn open(root: PathBuf, dirs: &[(u32, &str, bool)], use_cache: bool) -> Base {
        let all: Vec<(u32, &str)> = dirs.iter().map(|&(i, rel, _)| (i, rel)).collect();
        match Self::fresh_cache(&root, &all).filter(|_| use_cache) {
            Some(c) => {
                let scalable: Vec<(u32, &str)> = dirs
                    .iter()
                    .filter(|d| d.2)
                    .map(|&(i, rel, _)| (i, rel))
                    .collect();
                let mut svgz = Self::scan(&root, &scalable);
                svgz.retain(|_, v| {
                    v.retain_mut(|(_, f)| {
                        *f &= SVGZ;
                        *f != 0
                    });
                    !v.is_empty()
                });
                Base {
                    root,
                    index: Index::Cache(c),
                    svgz,
                }
            }
            None => Base {
                index: Index::Scan(Self::scan(&root, &all)),
                root,
                svgz: HashMap::new(),
            },
        }
    }

    fn fresh_cache(root: &Path, dirs: &[(u32, &str)]) -> Option<GtkCache> {
        let file = root.join("icon-theme.cache");
        let written = mtime(&file)?;
        if written < mtime(root)? {
            return None;
        }
        let data = read_system(&file).ok()?;
        let mut cache = GtkCache {
            data,
            dir_map: Vec::new(),
        };
        if cache.u16(0)? != 1 {
            return None;
        }
        let by_rel: HashMap<&str, u32> = dirs.iter().map(|&(i, rel)| (rel, i)).collect();
        let mut map = Vec::new();
        for rel in cache.directories()? {
            let rel = std::str::from_utf8(rel).ok()?;
            if mtime(&root.join(rel)).is_some_and(|m| m > written) {
                return None;
            }
            map.push(by_rel.get(rel).copied());
        }
        cache.dir_map = map;
        Some(cache)
    }

    fn scan(root: &Path, dirs: &[(u32, &str)]) -> HashMap<Box<str>, Vec<(u32, u16)>> {
        let mut out: HashMap<Box<str>, Vec<(u32, u16)>> = HashMap::new();
        for &(index, rel) in dirs {
            let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
                continue;
            };
            for e in entries.flatten() {
                let name = e.file_name();
                let Some(name) = name.to_str() else { continue };
                let Some((stem, bit)) = EXTENSIONS
                    .iter()
                    .find_map(|(ext, bit)| Some((name.strip_suffix(ext)?, *bit)))
                else {
                    continue;
                };
                let v = out.entry(stem.into()).or_default();
                match v.iter_mut().find(|(d, _)| *d == index) {
                    Some((_, f)) => *f |= bit,
                    None => v.push((index, bit)),
                }
            }
        }
        out
    }

    /// `(theme directory index, flags)` for every directory at this base
    /// holding `name`.
    fn hits(&self, name: &str, out: &mut Vec<(u32, u16)>) {
        match &self.index {
            Index::Cache(c) => {
                for (d, flags) in c.images(name) {
                    if let Some(Some(i)) = c.dir_map.get(d as usize) {
                        out.push((*i, flags));
                    }
                }
            }
            Index::Scan(m) => out.extend(m.get(name).into_iter().flatten().copied()),
        }
        out.extend(self.svgz.get(name).into_iter().flatten().copied());
    }
}

// ---------------------------------------------------------------------------
// Themes

struct Theme {
    name: String,
    inherits: Vec<String>,
    follows_color_scheme: bool,
    /// KIconTheme's order: for each directory name, for each base.
    dirs: Vec<Dir>,
    bases: Vec<Base>,
}

impl Theme {
    fn load(name: &str, search: &[PathBuf], use_cache: bool) -> Option<Theme> {
        let roots: Vec<PathBuf> = search
            .iter()
            .map(|b| b.join(name))
            .filter(|r| r.is_dir())
            .collect();
        let text = roots
            .iter()
            .find_map(|r| std::fs::read_to_string(r.join("index.theme")).ok())?;
        let ini = parse_ini(&text);
        let main = ini.get("Icon Theme");
        let mut names = list(main.and_then(|m| m.get("Directories")));
        names.extend(list(main.and_then(|m| m.get("ScaledDirectories"))));
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();
        for rel in &names {
            for b in 0..roots.len() {
                // No `is_dir` check (KIconTheme makes one per directory and
                // base: ~2600 stats for hicolor): a missing directory has
                // no entries in either index, so lookups are the same.
                if seen.insert((b, rel.as_str())) {
                    dirs.extend(parse_dir(b as u16, rel, ini.get(rel.as_str())));
                }
            }
        }
        let bases = roots
            .into_iter()
            .enumerate()
            .map(|(b, root)| {
                let here: Vec<(u32, &str, bool)> = dirs
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| d.base as usize == b)
                    .map(|(i, d)| (i as u32, &*d.rel, d.kind == Kind::Scalable))
                    .collect();
                Base::open(root, &here, use_cache)
            })
            .collect();
        let inherits = list(main.and_then(|m| m.get("Inherits")));
        let follows_color_scheme = main
            .and_then(|m| m.get("FollowsColorScheme"))
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        Some(Theme {
            name: name.to_owned(),
            inherits,
            follows_color_scheme,
            dirs,
            bases,
        })
    }

    /// The best file for `name` (no extension) in this theme, by KDE's
    /// rule, or `None`.
    fn find(&self, name: &str, size: i32, scale: i32) -> Option<PathBuf> {
        let mut hits = Vec::new();
        for b in &self.bases {
            b.hits(name, &mut hits);
        }
        if hits.is_empty() {
            return None;
        }
        // The fold must see directories in theme order
        // (`kde_step_order_dependent`); the cache keeps its own order.
        hits.sort_unstable_by_key(|&(d, _)| d);
        for (ext, bit) in EXTENSIONS {
            let with: Vec<&Dir> = hits
                .iter()
                .filter(|(_, f)| f & bit != 0)
                .map(|&(d, _)| &self.dirs[d as usize])
                .collect();
            if let Some(dir) = best(&with, size, scale) {
                let base = &self.bases[dir.base as usize];
                return Some(base.root.join(&*dir.rel).join(format!("{name}{ext}")));
            }
        }
        None
    }
}

/// KIconTheme::iconPath over the directories that hold the file, in theme
/// order: scaled directories at `ceil(scale)` that match exactly, else the
/// "prefer downscaling" fold over unscaled ones at `size × scale`.
fn best<'a>(dirs: &[&'a Dir], size: i32, scale: i32) -> Option<&'a Dir> {
    if scale > 1
        && let Some(d) = dirs
            .iter()
            .find(|d| d.scale == scale && d.matches_exactly(size))
    {
        return Some(d);
    }
    let size = size * scale;
    let mut delta: Option<i32> = None;
    let mut found = None;
    for d in dirs.iter().filter(|d| d.scale == 1) {
        let dw = d.delta(size);
        if let Some(cur) = delta
            && dw.abs() >= cur.abs()
            && (dw < 0 || cur > 0)
        {
            continue;
        }
        delta = Some(dw);
        found = Some(*d);
        if dw == 0 {
            break;
        }
    }
    found
}

/// The configured theme, its `Inherits` chain (depth first, as KIconLoader
/// builds it) and `hicolor`.
pub struct IconTheme {
    themes: Vec<Theme>,
    /// Directories searched last for unthemed files (`name.png`).
    unthemed: Vec<PathBuf>,
    /// shared-mime-info's generic icons, by mime icon name
    /// (`application-x-compressed-tar` → `package-x-generic`).
    generic: HashMap<String, String>,
}

/// Reads each `$XDG_DATA_DIRS/mime/generic-icons` (`type/sub:icon` lines).
fn generic_icons(data: &[PathBuf]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for d in data.iter().rev() {
        let Ok(text) = std::fs::read_to_string(d.join("mime/generic-icons")) else {
            continue;
        };
        for line in text.lines() {
            if let Some((mime, icon)) = line.split_once(':') {
                out.insert(mime.replace('/', "-"), icon.trim().to_owned());
            }
        }
    }
    out
}

/// The top-level media types, for `<type>-x-generic` fallbacks.
const MEDIA_TYPES: &[&str] = &[
    "application",
    "audio",
    "font",
    "image",
    "inode",
    "message",
    "model",
    "multipart",
    "text",
    "video",
];

/// `~/.icons`, `$XDG_DATA_HOME/icons`, then each `$XDG_DATA_DIRS/icons`.
fn data_dirs() -> Vec<PathBuf> {
    let mut v = vec![caelum_config::paths::data_home()];
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    v.extend(
        dirs.split(':')
            .filter(|d| Path::new(d).is_absolute())
            .map(PathBuf::from),
    );
    v
}

impl IconTheme {
    /// Loads `name` and the themes it inherits from (blocking: reads the
    /// `index.theme` files and caches, a few milliseconds).
    pub fn new(name: &str) -> IconTheme {
        Self::load(name, true)
    }

    /// `use_cache: false` indexes every theme by `readdir` (the reference
    /// the cache is tested against).
    fn load(name: &str, use_cache: bool) -> IconTheme {
        let data = data_dirs();
        let mut search = vec![caelum_config::paths::expand_tilde(Path::new("~/.icons"))];
        search.extend(data.iter().map(|d| d.join("icons")));
        let mut themes = Vec::new();
        let mut todo = vec![name.to_owned()];
        let mut seen = HashSet::new();
        // Depth first: a theme, then everything it inherits, in order.
        while let Some(n) = todo.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            if let Some(t) = Theme::load(&n, &search, use_cache) {
                todo.extend(t.inherits.iter().rev().cloned());
                themes.push(t);
            }
        }
        if !seen.contains("hicolor") {
            themes.extend(Theme::load("hicolor", &search, use_cache));
        }
        let mut unthemed = search;
        unthemed.extend(data.iter().map(|d| d.join("pixmaps")));
        IconTheme {
            themes,
            unthemed,
            generic: generic_icons(&data),
        }
    }

    /// Theme names in lookup order.
    pub fn chain(&self) -> Vec<&str> {
        self.themes.iter().map(|t| t.name.as_str()).collect()
    }

    /// Whether the main theme's SVGs take the colour scheme
    /// (`FollowsColorScheme`), as Breeze's do.
    pub fn follows_color_scheme(&self) -> bool {
        self.themes.first().is_some_and(|t| t.follows_color_scheme)
    }

    /// The file KIconLoader would use for `name` at `size` logical pixels
    /// and integer `scale`. An absolute path is returned as is if it exists.
    pub fn find(&self, name: &str, size: u32, scale: u32) -> Option<PathBuf> {
        if name.is_empty() {
            return None;
        }
        if name.starts_with('/') {
            let p = PathBuf::from(name);
            return p.is_file().then_some(p);
        }
        if let Some(p) = self.find_themed(name, size, scale) {
            return Some(p);
        }
        // KIconLoader's generic fallback for mime type icons.
        let generic = self.generic.get(name).cloned().or_else(|| {
            let (media, _) = name.split_once('-')?;
            MEDIA_TYPES
                .contains(&media)
                .then(|| format!("{media}-x-generic"))
        });
        if let Some(p) = generic
            .filter(|g| g != name)
            .and_then(|g| self.find_themed(&g, size, scale))
        {
            return Some(p);
        }
        self.unthemed.iter().find_map(|dir| {
            [".png", ".svg", ".svgz", ".xpm"]
                .iter()
                .map(|ext| dir.join(format!("{name}{ext}")))
                .find(|p| p.is_file())
        })
    }

    /// The themes' lookup with KIconLoader's name fallbacks.
    fn find_themed(&self, name: &str, size: u32, scale: u32) -> Option<PathBuf> {
        let (size, scale) = (size as i32, scale.max(1) as i32);
        let symbolic = name.ends_with("-symbolic");
        for theme in &self.themes {
            let mut current = name.to_owned();
            loop {
                if let Some(p) = theme.find(&current, size, scale) {
                    return Some(p);
                }
                if symbolic {
                    current.truncate(current.len() - "-symbolic".len());
                    if let Some(p) = theme.find(&current, size, scale) {
                        return Some(p);
                    }
                }
                match current.rfind('-') {
                    Some(i) if i > 1 => {
                        current.truncate(i);
                        if current.ends_with("-x") {
                            current.truncate(current.len() - 2);
                        }
                        if symbolic {
                            current.push_str("-symbolic");
                        }
                    }
                    _ => break,
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Rasterizing

/// The colours KIconLoader writes into a Breeze SVG's
/// `<style id="current-color-scheme">` (`KIconColors::stylesheet`).
pub fn color_stylesheet(t: &caelum_config::Theme) -> String {
    let hex = |c: caelum_config::Color| format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b);
    format!(
        ".ColorScheme-Text{{color:{}}}.ColorScheme-Background{{color:{}}}.ColorScheme-Highlight{{color:{}}}\
         .ColorScheme-HighlightedText{{color:{}}}.ColorScheme-PositiveText{{color:{}}}.ColorScheme-NeutralText{{color:{}}}\
         .ColorScheme-NegativeText{{color:{}}}.ColorScheme-Accent{{color:{}}}",
        hex(t.text),
        hex(t.window),
        hex(t.selection),
        hex(t.selection_text),
        hex(t.positive),
        hex(t.neutral),
        hex(t.negative),
        hex(t.accent),
    )
}

/// Replaces the contents of `<style id="current-color-scheme">`, which
/// is what KIconLoader does for themes that follow the colour scheme.
fn recolor(svg: &str, css: &str) -> Option<String> {
    let id = svg
        .find("id=\"current-color-scheme\"")
        .or_else(|| svg.find("id='current-color-scheme'"))?;
    let open = svg[..id].rfind("<style")?;
    let body = open + svg[open..].find('>')? + 1;
    if svg[open..body].ends_with("/>") {
        return None;
    }
    let end = body + svg[body..].find("</style")?;
    Some(format!("{}{}{}", &svg[..body], css, &svg[end..]))
}

/// Rasterizes the icon file at `path` to fit a `px`×`px` square, keeping
/// its aspect ratio. `css`, when given, recolours a colour-scheme SVG.
pub fn rasterize(path: &Path, px: u32, css: Option<&str>) -> Option<Image> {
    let px = px.clamp(1, 1024);
    let bytes = std::fs::read(path).ok()?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "png" => resample(&Image::from_png(&bytes).ok()?, px),
        "svg" | "svgz" => {
            let text = if bytes.starts_with(&[0x1f, 0x8b]) {
                let mut s = String::new();
                flate2::read::GzDecoder::new(&bytes[..])
                    .read_to_string(&mut s)
                    .ok()?;
                s
            } else {
                String::from_utf8(bytes).ok()?
            };
            let text = css.and_then(|c| recolor(&text, c)).unwrap_or(text);
            render_svg(&text, px, path.parent())
        }
        _ => None,
    }
}

fn render_svg(text: &str, px: u32, dir: Option<&Path>) -> Option<Image> {
    use resvg::{tiny_skia, usvg};
    let opts = usvg::Options {
        resources_dir: dir.map(Path::to_path_buf),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(text, &opts, &usvg::Resolvers::default()).ok()?;
    let size = tree.size();
    let k = px as f32 / size.width().max(size.height());
    let (w, h) = (
        (size.width() * k).round().max(1.0) as u32,
        (size.height() * k).round().max(1.0) as u32,
    );
    let mut pixmap = tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(k, k),
        &mut pixmap.as_mut(),
    );
    let argb = pixmap
        .data()
        .chunks_exact(4)
        .map(|p| (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32)
        .collect();
    Some(Image::from_premul(w, h, argb))
}

/// Scales a premultiplied image to fit `px`×`px` (area average when
/// shrinking, bilinear when growing), so painting is an unscaled copy.
fn resample(img: &Image, px: u32) -> Option<Image> {
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return None;
    }
    let k = px as f64 / sw.max(sh) as f64;
    let (dw, dh) = (
        ((sw as f64 * k).round() as u32).max(1),
        ((sh as f64 * k).round() as u32).max(1),
    );
    if (dw, dh) == (sw, sh) {
        return Some(img.clone());
    }
    let src = img.pixels();
    let chan = |p: u32, c: u32| ((p >> (c * 8)) & 0xff) as f64;
    let mut out = Vec::with_capacity((dw * dh) as usize);
    let (fx, fy) = (sw as f64 / dw as f64, sh as f64 / dh as f64);
    for y in 0..dh {
        for x in 0..dw {
            let mut acc = [0.0f64; 4];
            if fx >= 1.0 && fy >= 1.0 {
                // Area average over the source box this pixel covers.
                let (x0, x1, y0, y1) = (
                    x as f64 * fx,
                    (x + 1) as f64 * fx,
                    y as f64 * fy,
                    (y + 1) as f64 * fy,
                );
                let mut total = 0.0;
                let mut sy = y0.floor() as u32;
                while (sy as f64) < y1 && sy < sh {
                    let wy = (y1.min(sy as f64 + 1.0) - y0.max(sy as f64)).max(0.0);
                    let mut sx = x0.floor() as u32;
                    while (sx as f64) < x1 && sx < sw {
                        let wx = (x1.min(sx as f64 + 1.0) - x0.max(sx as f64)).max(0.0);
                        let p = src[(sy * sw + sx) as usize];
                        for (c, a) in acc.iter_mut().enumerate() {
                            *a += chan(p, c as u32) * wx * wy;
                        }
                        total += wx * wy;
                        sx += 1;
                    }
                    sy += 1;
                }
                acc.iter_mut().for_each(|a| *a /= total.max(1e-9));
            } else {
                // Bilinear between source pixel centres.
                let sxf = ((x as f64 + 0.5) * fx - 0.5).clamp(0.0, (sw - 1) as f64);
                let syf = ((y as f64 + 0.5) * fy - 0.5).clamp(0.0, (sh - 1) as f64);
                let (x0, y0) = (sxf.floor() as u32, syf.floor() as u32);
                let (x1, y1) = ((x0 + 1).min(sw - 1), (y0 + 1).min(sh - 1));
                let (tx, ty) = (sxf - x0 as f64, syf - y0 as f64);
                let at = |xx: u32, yy: u32| src[(yy * sw + xx) as usize];
                for (c, a) in acc.iter_mut().enumerate() {
                    let c = c as u32;
                    let top = chan(at(x0, y0), c) * (1.0 - tx) + chan(at(x1, y0), c) * tx;
                    let bottom = chan(at(x0, y1), c) * (1.0 - tx) + chan(at(x1, y1), c) * tx;
                    *a = top * (1.0 - ty) + bottom * ty;
                }
            }
            let q = |v: f64| (v.round().clamp(0.0, 255.0)) as u32;
            out.push(q(acc[3]) << 24 | q(acc[2]) << 16 | q(acc[1]) << 8 | q(acc[0]));
        }
    }
    Some(Image::from_premul(dw, dh, out))
}

// ---------------------------------------------------------------------------
// The process-wide cache and loader

/// Above this many cached icons, those loaded from files by path go.
const MAX_IMAGES: usize = 1024;

type Key = (Box<str>, u32);
type Listener = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Queue {
    /// Asked for by a view that is showing now.
    urgent: VecDeque<Key>,
    /// Prewarming.
    background: VecDeque<Key>,
    queued: HashSet<Key>,
    worker: bool,
}

struct Shared {
    /// Theme name, and the colour-scheme CSS for themes that follow it.
    settings: Mutex<(String, String, u32)>,
    theme: Mutex<Option<Arc<IconTheme>>>,
    images: Mutex<HashMap<Key, Option<Image>>>,
    /// An icon went into `images`.
    drawn: Condvar,
    queue: Mutex<Queue>,
    listeners: Mutex<Vec<Listener>>,
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| Shared {
        settings: Mutex::new(("breeze".into(), String::new(), 1)),
        theme: Mutex::new(None),
        images: Mutex::new(HashMap::new()),
        drawn: Condvar::new(),
        queue: Mutex::new(Queue::default()),
        listeners: Mutex::new(Vec::new()),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sets the icon theme and colours from the config and the output scale.
/// Cheap: the theme is read on first use. Changing them drops the cache.
pub fn configure(theme: &caelum_config::Theme, scale: u32) {
    let s = shared();
    let new = (
        theme.icon_theme.clone(),
        color_stylesheet(theme),
        scale.max(1),
    );
    let mut cur = lock(&s.settings);
    if *cur != new {
        *cur = new;
        *lock(&s.theme) = None;
        lock(&s.images).clear();
    }
}

/// The shared theme, loading it on first use (blocking).
pub fn theme() -> Arc<IconTheme> {
    let s = shared();
    let name = lock(&s.settings).0.clone();
    let mut t = lock(&s.theme);
    t.get_or_insert_with(|| Arc::new(IconTheme::new(&name)))
        .clone()
}

/// Re-reads the theme's caches (after software was installed or removed)
/// and forgets icons that were missing, keeping the ones already drawn.
pub fn refresh() {
    let s = shared();
    *lock(&s.theme) = None;
    lock(&s.images).retain(|_, v| v.is_some());
}

/// `name` at `size` logical pixels: `Ready(Some)` if it is cached,
/// `Ready(None)` if the theme has no such icon, else `Pending` while it is
/// queued; [`subscribe`]rs hear when it is ready. Never blocks on the file
/// system.
pub fn poll(name: &str, size: u32) -> Poll<Option<Image>> {
    let s = shared();
    let key: Key = (name.into(), size);
    if let Some(v) = lock(&s.images).get(&key) {
        return Poll::Ready(v.clone());
    }
    enqueue(key, true);
    Poll::Pending
}

/// Loads `name` at `size` now (blocking), through the cache. For worker
/// threads and startup.
pub fn load(name: &str, size: u32) -> Option<Image> {
    let s = shared();
    let key: Key = (name.into(), size);
    if let Some(v) = lock(&s.images).get(&key) {
        return v.clone();
    }
    draw(key)
}

/// Draws an icon into the cache, whatever was there.
fn draw(key: Key) -> Option<Image> {
    let s = shared();
    let img = render(&key.0, key.1);
    let mut images = lock(&s.images);
    // Names are bounded by what is installed, but files are not: browsers
    // write a new one for each notification.
    if images.len() >= MAX_IMAGES {
        images.retain(|(n, _), _| !n.starts_with('/'));
    }
    images.insert(key, img.clone());
    drop(images);
    s.drawn.notify_all();
    img
}

/// `name` at `size` as [`poll`] has it, after waiting for the loader a
/// little if need be. For views whose icons are a few small theme files.
pub fn soon(name: &str, size: u32) -> Option<Image> {
    if let Poll::Ready(v) = poll(name, size) {
        return v;
    }
    #[cfg(target_os = "wasi")]
    return load(name, size);
    #[cfg(not(target_os = "wasi"))]
    {
    let s = shared();
    let key: Key = (name.into(), size);
    let missing = |m: &mut HashMap<Key, Option<Image>>| !m.contains_key(&key);
    let (images, _) = s
        .drawn
        .wait_timeout_while(lock(&s.images), crate::files::PATIENCE, missing)
        .unwrap_or_else(|e| e.into_inner());
    images.get(&key)?.clone()
    }
}

/// Has `name` in the cache for a notification, a file read again
/// (applications write new pictures under old names), and waits for it at
/// most `patience`: the file may be on a drive that hangs. Blocking; for
/// worker threads.
pub fn fetch(name: &str, size: u32, patience: std::time::Duration) {
    let key: Key = (name.into(), size);
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = crate::thread::Builder::new()
        .name("caelum-file".into())
        .spawn(move || {
            match key.0.starts_with('/') {
                true => draw(key),
                false => load(&key.0, key.1),
            };
            let _ = tx.send(());
        });
    let _ = rx.recv_timeout(patience);
}

fn render(name: &str, size: u32) -> Option<Image> {
    let (css, scale) = {
        let st = lock(&shared().settings);
        (st.1.clone(), st.2)
    };
    let theme = theme();
    let path = theme.find(name, size, scale)?;
    let css = theme.follows_color_scheme().then_some(css.as_str());
    rasterize(&path, size * scale, css)
}

/// Queues icons to load in the background, behind anything a view asked
/// for. For the views a widget is about to show.
pub fn prewarm<'a>(names: impl IntoIterator<Item = &'a str>, size: u32) {
    for n in names {
        if !lock(&shared().images).contains_key(&(n.into(), size)) {
            enqueue((n.into(), size), false);
        }
    }
}

/// Calls `f` (on the loader thread) whenever queued icons become ready.
/// Widgets pass a closure that sends themselves a message through their
/// `WidgetProxy`, so the next view picks the icons up.
pub fn subscribe(f: impl Fn() + Send + Sync + 'static) {
    lock(&shared().listeners).push(Box::new(f));
}

fn enqueue(key: Key, urgent: bool) {
    let s = shared();
    let mut q = lock(&s.queue);
    if q.queued.contains(&key) {
        if urgent {
            // Promote a prewarm request that a view now needs.
            if let Some(i) = q.background.iter().position(|k| *k == key) {
                q.background.remove(i);
                q.urgent.push_back(key);
            }
        }
        return;
    }
    q.queued.insert(key.clone());
    // A file may be on a drive that is slow to answer: not in the way of
    // the theme's icons.
    if key.0.starts_with('/') {
        let _ = crate::thread::Builder::new()
            .name("caelum-file".into())
            .spawn(move || {
                load(&key.0, key.1);
                lock(&shared().queue).queued.remove(&key);
                notify();
            });
        return;
    }
    if urgent {
        q.urgent.push_back(key)
    } else {
        q.background.push_back(key)
    }
    if !q.worker {
        q.worker = true;
        crate::thread::Builder::new()
            .name("caelum-icons".into())
            .spawn(work)
            .ok();
    }
}

/// Drains the queue, telling listeners after each burst of urgent icons
/// and at the end, then exits (no thread while idle).
fn work() {
    let s = shared();
    let mut dirty = false;
    loop {
        let next = {
            let mut q = lock(&s.queue);
            let next = q
                .urgent
                .pop_front()
                .map(|k| (k, true))
                .or_else(|| q.background.pop_front().map(|k| (k, false)));
            if next.is_none() {
                q.worker = false;
            }
            next
        };
        let Some((key, urgent)) = next else { break };
        load(&key.0, key.1);
        lock(&s.queue).queued.remove(&key);
        dirty |= urgent;
        let more_urgent = !lock(&s.queue).urgent.is_empty();
        if dirty && !more_urgent {
            notify();
            dirty = false;
        }
    }
    notify();
}

pub(crate) fn notify() {
    for f in lock(&shared().listeners).iter() {
        f();
    }
}

/// An icon element `size` logical pixels square: the image if it is
/// cached, else empty space of the same size while it loads.
pub fn view<M: 'static>(name: &str, size: f32) -> Element<M> {
    match poll(name, size.round() as u32) {
        Poll::Ready(Some(img)) => image(img, size),
        _ => wisp::ui::widgets::gap(size),
    }
}

/// `img` as an element `size` logical pixels square.
pub fn image<M: 'static>(img: Image, size: f32) -> Element<M> {
    Element::new(wisp::ui::widgets::ImageView::new(img)).size_px(size, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(rel: &str, kind: Kind, size: i32, scale: i32) -> Dir {
        Dir {
            base: 0,
            rel: rel.into(),
            size,
            scale,
            kind,
            min: size,
            max: size,
            threshold: 2,
        }
    }

    #[test]
    fn kde_fold_prefers_downscaling_and_is_order_dependent() {
        let d48 = dir("48", Kind::Fixed, 48, 1);
        let d22 = dir("22", Kind::Fixed, 22, 1);
        let d32 = dir("32", Kind::Fixed, 32, 1);
        // The Lean counterexample (`kde_step_order_dependent`).
        assert_eq!(best(&[&d48, &d22], 32, 1).map(|d| &*d.rel), Some("22"));
        assert_eq!(best(&[&d22, &d48], 32, 1).map(|d| &*d.rel), Some("48"));
        // An exact size ends the fold.
        assert_eq!(
            best(&[&d22, &d32, &d48], 32, 1).map(|d| &*d.rel),
            Some("32")
        );
        // Scaled directories only count at their own scale, exactly.
        let d16x2 = dir("16@2x", Kind::Fixed, 16, 2);
        assert_eq!(best(&[&d16x2, &d48], 16, 2).map(|d| &*d.rel), Some("16@2x"));
        assert_eq!(best(&[&d16x2, &d48], 16, 1).map(|d| &*d.rel), Some("48"));
        let scalable = Dir {
            kind: Kind::Scalable,
            min: 8,
            max: 512,
            ..dir("scalable", Kind::Scalable, 48, 1)
        };
        assert_eq!(
            best(&[&d22, &scalable], 100, 1).map(|d| &*d.rel),
            Some("scalable")
        );
    }

    #[test]
    fn gtk_hash_matches_signed_chars() {
        assert_eq!(GtkCache::hash(b""), 0);
        assert_eq!(GtkCache::hash(b"a"), 97);
        assert_eq!(GtkCache::hash(b"ab"), 97 * 31 + 98);
        // A byte ≥ 0x80 counts as negative, as `signed char` does.
        assert_eq!(GtkCache::hash(&[0xc3]), (-61i32) as u32);
    }

    #[test]
    fn a_corrupt_cache_yields_nothing() {
        let c = GtkCache {
            data: Bytes::Read(vec![0, 1, 0, 0, 0xff, 0xff, 0xff, 0xf0, 0, 0, 0, 12]),
            dir_map: vec![],
        };
        assert!(c.images("folder").is_empty());
        assert!(c.directories().is_none());
    }

    #[test]
    fn recolor_replaces_the_scheme_style_only() {
        let svg = r#"<svg><style type="text/css" id="current-color-scheme">.ColorScheme-Text{color:#232629}</style><path class="ColorScheme-Text"/></svg>"#;
        let out = recolor(svg, ".ColorScheme-Text{color:#fcfcfc}").unwrap();
        assert!(out.contains("#fcfcfc") && !out.contains("#232629"));
        assert!(out.ends_with("<path class=\"ColorScheme-Text\"/></svg>"));
        assert_eq!(recolor("<svg/>", "x"), None);
    }

    #[test]
    fn resample_shrinks_by_area_and_keeps_aspect() {
        let img = Image::from_premul(
            4,
            2,
            vec![
                0xff00_0000,
                0xffff_ffff,
                0xff00_0000,
                0xffff_ffff,
                0,
                0,
                0,
                0,
            ],
        );
        let out = resample(&img, 2).unwrap();
        assert_eq!((out.width(), out.height()), (2, 1));
        // Each output pixel averages 2×2 source pixels: half opaque grey.
        let p = out.pixels()[0];
        assert_eq!(p >> 24, 128);
        assert!(((p >> 16) & 0xff).abs_diff(64) <= 1);
    }

    #[test]
    fn a_picture_written_anew_under_its_old_name_is_shown() {
        let f = crate::sensors::scratch_dir("icons-fetch").join("cover.svg");
        let name = f.to_str().unwrap();
        for color in ["#ff0000", "#0000ff"] {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="{color}"/></svg>"#
            );
            std::fs::write(&f, svg).unwrap();
            fetch(name, 8, std::time::Duration::from_secs(10));
            let Poll::Ready(Some(img)) = poll(name, 8) else {
                panic!("not drawn")
            };
            let want = u32::from_str_radix(&color[1..], 16).unwrap() | 0xff00_0000;
            assert_eq!(img.pixels()[9], want, "{color}");
        }
    }

    #[test]
    fn index_theme_sections() {
        let ini = parse_ini(
            "[Icon Theme]\nName=X\nDirectories=a,b\n# c\n[a]\nSize=16\nType=Fixed\n[b]\nSize=0\n",
        );
        assert!(
            parse_dir(0, "a", ini.get("a")).is_some_and(|d| d.kind == Kind::Fixed && d.size == 16)
        );
        assert!(
            parse_dir(0, "b", ini.get("b")).is_none(),
            "Size=0 is invalid in KIconTheme"
        );
        let ini = parse_ini("[s]\nSize=16\nContext=Stock\n");
        assert!(
            parse_dir(0, "s", ini.get("s")).is_none(),
            "KDE skips the Stock context"
        );
    }

    /// On this machine's themes: the cache-backed lookup must pick the same
    /// file as a `readdir` index for every icon name, at every common size.
    /// Prints load and lookup costs (`--nocapture`).
    #[test]
    fn real_theme_cache_matches_readdir() {
        if !Path::new("/usr/share/icons/breeze-dark/index.theme").exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let cached = IconTheme::load("breeze-dark", true);
        let load_cached = t0.elapsed();
        let t0 = std::time::Instant::now();
        let scanned = IconTheme::load("breeze-dark", false);
        let load_scanned = t0.elapsed();
        assert_eq!(cached.chain(), ["breeze-dark", "breeze", "hicolor"]);
        assert!(cached.follows_color_scheme());
        let caches = cached
            .themes
            .iter()
            .flat_map(|t| &t.bases)
            .filter(|b| matches!(b.index, Index::Cache(_)))
            .count();
        assert!(
            caches >= 3,
            "expected the GTK caches to be fresh, got {caches}"
        );
        let mut names: Vec<Box<str>> = scanned
            .themes
            .iter()
            .flat_map(|t| &t.bases)
            .flat_map(|b| match &b.index {
                Index::Scan(m) => m.keys().cloned().collect::<Vec<_>>(),
                Index::Cache(_) => Vec::new(),
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names.extend(
            [
                "start-here-kde-symbolic",
                "org.kde.dolphin",
                "application-x-nonexistent-thing",
                "go-next-view-symbolic",
                "x",
            ]
            .map(Box::from),
        );
        let mut lookups = 0u32;
        let t0 = std::time::Instant::now();
        for size in [16, 22, 32, 48, 64] {
            for scale in [1, 2] {
                for n in &names {
                    let a = cached.find(n, size, scale);
                    lookups += 1;
                    assert_eq!(a, scanned.find(n, size, scale), "{n} at {size}@{scale}");
                }
            }
        }
        let both = t0.elapsed();
        let t0 = std::time::Instant::now();
        for n in &names {
            std::hint::black_box(cached.find(n, 32, 1));
        }
        let per_lookup = t0.elapsed() / names.len() as u32;
        let p = cached
            .find("start-here-kde-symbolic", 32, 1)
            .expect("Breeze has start-here-kde-symbolic");
        let t0 = std::time::Instant::now();
        let img = rasterize(&p, 32, Some(".ColorScheme-Text{color:#fcfcfc}")).expect("renders");
        let raster = t0.elapsed();
        assert_eq!((img.width(), img.height()), (32, 32));
        eprintln!(
            "icons: {} names, {lookups} lookups compared in {both:?}; theme load {load_cached:?} cached vs {load_scanned:?} readdir; \
             lookup {per_lookup:?} each; {} rasterized at 32 px in {raster:?}",
            names.len(),
            p.display()
        );
    }
}
