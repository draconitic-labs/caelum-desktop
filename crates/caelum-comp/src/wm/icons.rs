//! Window icons for the title bar's menu button: the app's desktop file
//! names an icon, found in the icon theme (freedesktop icon theme spec:
//! the theme, the themes it inherits, hicolor, then pixmaps) and drawn at
//! the button's size. PNGs are decoded by wisp, SVGs by resvg.
//!
//! Lookups run once per app id and size; the result is cached by the
//! caller (`DecoCache`). One takes 20 ms and more (theme indexes, desktop
//! files, an SVG), several refreshes of a frame that has to wait for it, so
//! a thread does it as soon as a new window tells its app id
//! ([`Want::ahead`]).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};

use smithay::reexports::calloop::ping::Ping;

/// One `index.theme` directory entry.
#[derive(Debug)]
struct Dir {
    path: String,
    size: u32,
    min: u32,
    max: u32,
    threshold: u32,
    kind: Kind,
    scale: u32,
}

#[derive(Debug, PartialEq)]
enum Kind {
    Fixed,
    Scalable,
    Threshold,
}

#[derive(Debug)]
struct Theme {
    roots: Vec<PathBuf>,
    dirs: Vec<Dir>,
    inherits: Vec<String>,
}

/// Parsed themes, by name. Like the desktop files below it is not locked
/// while files are read: the event loop must not wait for a thread that
/// has a lower priority.
static THEMES: LazyLock<Mutex<HashMap<String, Option<Arc<Theme>>>>> = LazyLock::new(Mutex::default);

fn base_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(h) = &home {
        v.push(h.join(".icons"));
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    if let Some(d) = data_home {
        v.push(d.join("icons"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    v.extend(data_dirs.split(':').map(|d| Path::new(d).join("icons")));
    v
}

fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut v: Vec<PathBuf> = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".local/share")))
        .into_iter()
        .collect();
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    v.extend(dirs.split(':').map(PathBuf::from));
    v
}

/// The `key=value` pairs of every `[section]` of an ini-style file, read in
/// one pass (hicolor's index has 649 sections); a key's first value stands.
fn ini_sections(text: &str) -> HashMap<&str, HashMap<&str, &str>> {
    let mut out: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut section = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            section = rest.strip_suffix(']');
            continue;
        }
        if let Some(section) = section && let Some((k, v)) = line.split_once('=') {
            out.entry(section).or_default().entry(k.trim()).or_insert(v.trim());
        }
    }
    out
}

/// One `[section]` of an ini-style file, by the same rules.
fn ini_section<'a>(text: &'a str, section: &str) -> HashMap<&'a str, &'a str> {
    let mut out = HashMap::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            inside = rest.strip_suffix(']') == Some(section);
        } else if inside && let Some((k, v)) = line.split_once('=') {
            out.entry(k.trim()).or_insert(v.trim());
        }
    }
    out
}

fn parse_theme(name: &str) -> Option<Theme> {
    let roots: Vec<PathBuf> = base_dirs()
        .into_iter()
        .map(|b| b.join(name))
        .filter(|p| p.is_dir())
        .collect();
    let index = roots
        .iter()
        .find_map(|r| std::fs::read_to_string(r.join("index.theme")).ok())?;
    let sections = ini_sections(&index);
    let empty = HashMap::new();
    let main = sections.get("Icon Theme").unwrap_or(&empty);
    let mut dir_names: Vec<&str> = main
        .get("Directories")
        .map(|d| d.split(',').collect())
        .unwrap_or_default();
    if let Some(s) = main.get("ScaledDirectories") {
        dir_names.extend(s.split(','));
    }
    let num = |m: &HashMap<&str, &str>, k: &str| m.get(k).and_then(|v| v.parse::<u32>().ok());
    let dirs = dir_names
        .into_iter()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .filter_map(|d| {
            let s = sections.get(d)?;
            let size = num(s, "Size")?;
            let kind = match s.get("Type").copied().unwrap_or("Threshold") {
                "Fixed" => Kind::Fixed,
                "Scalable" => Kind::Scalable,
                _ => Kind::Threshold,
            };
            Some(Dir {
                path: d.to_string(),
                size,
                min: num(s, "MinSize").unwrap_or(size),
                max: num(s, "MaxSize").unwrap_or(size),
                threshold: num(s, "Threshold").unwrap_or(2),
                kind,
                scale: num(s, "Scale").unwrap_or(1),
            })
        })
        .collect();
    let inherits = main
        .get("Inherits")
        .map(|i| i.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();
    Some(Theme {
        roots,
        dirs,
        inherits,
    })
}

impl Dir {
    /// The spec's `DirectoryMatchesSize`.
    fn matches(&self, size: u32, scale: u32) -> bool {
        if self.scale != scale {
            return false;
        }
        match self.kind {
            Kind::Fixed => self.size == size,
            Kind::Scalable => self.min <= size && size <= self.max,
            Kind::Threshold => {
                self.size.saturating_sub(self.threshold) <= size
                    && size <= self.size + self.threshold
            }
        }
    }

    /// The spec's `DirectorySizeDistance`.
    fn distance(&self, size: u32, scale: u32) -> u32 {
        let (s, want) = (self.size * self.scale, size * scale);
        match self.kind {
            Kind::Fixed => s.abs_diff(want),
            Kind::Scalable => (self.min * self.scale)
                .saturating_sub(want)
                .max(want.saturating_sub(self.max * self.scale)),
            Kind::Threshold if s.saturating_sub(self.threshold) > want => {
                (self.min * self.scale).saturating_sub(want)
            }
            Kind::Threshold if s + self.threshold < want => {
                want.saturating_sub(self.max * self.scale)
            }
            Kind::Threshold => 0,
        }
    }
}

const EXTENSIONS: [&str; 2] = ["png", "svg"];

fn theme(name: &str) -> Option<Arc<Theme>> {
    if let Some(t) = lock(&THEMES).get(name) {
        return t.clone();
    }
    let t = parse_theme(name).map(Arc::new);
    lock(&THEMES).insert(name.to_string(), t.clone());
    t
}

/// The spec's `LookupIcon` in one theme.
fn lookup_in(name: &str, icon: &str, size: u32, scale: u32) -> Option<PathBuf> {
    let t = theme(name)?;
    let file = |dir: &Dir| {
        t.roots.iter().find_map(|r| {
            EXTENSIONS.iter().find_map(|ext| {
                let p = r.join(&dir.path).join(format!("{icon}.{ext}"));
                p.is_file().then_some(p)
            })
        })
    };
    for d in t.dirs.iter().filter(|d| d.matches(size, scale)) {
        if let Some(p) = file(d) {
            return Some(p);
        }
    }
    let mut best: Option<(u32, PathBuf)> = None;
    for d in &t.dirs {
        let dist = d.distance(size, scale);
        if best.as_ref().is_some_and(|(b, _)| dist >= *b) {
            continue;
        }
        if let Some(p) = file(d) {
            best = Some((dist, p));
        }
    }
    best.map(|(_, p)| p)
}

/// Finds `icon` in the theme `first`, the themes it inherits, hicolor, then the
/// unthemed directories.
fn lookup(first: &str, icon: &str, size: u32) -> Option<PathBuf> {
    if icon.starts_with('/') {
        return Path::new(icon).is_file().then(|| PathBuf::from(icon));
    }
    let mut queue = vec![first.to_string()];
    let mut seen: Vec<String> = Vec::new();
    while let Some(t) = (!queue.is_empty()).then(|| queue.remove(0)) {
        if seen.contains(&t) {
            continue;
        }
        seen.push(t.clone());
        if let Some(p) = lookup_in(&t, icon, size, 1) {
            return Some(p);
        }
        if let Some(th) = theme(&t) {
            queue.extend(th.inherits.iter().cloned());
        }
    }
    if !seen.iter().any(|s| s == "hicolor")
        && let Some(p) = lookup_in("hicolor", icon, size, 1)
    {
        return Some(p);
    }
    base_dirs()
        .into_iter()
        .chain(data_dirs().into_iter().map(|d| d.join("pixmaps")))
        .find_map(|d| {
            EXTENSIONS.iter().find_map(|ext| {
                let p = d.join(format!("{icon}.{ext}"));
                p.is_file().then_some(p)
            })
        })
}

/// The icon name for an app id: its desktop file's `Icon=`, else the app
/// id itself (as KWin does for Wayland windows).
pub fn icon_name(app_id: &str) -> String {
    match desktop_value(app_id, "Icon") {
        Some(Some(icon)) => icon,
        _ => app_id.to_string(),
    }
}

/// A `[Desktop Entry]` key of the desktop file for `app_id`
/// ([`desktop_file`]), if there is one; `Some(None)` when the file has no
/// such key.
pub fn desktop_value(app_id: &str, key: &str) -> Option<Option<String>> {
    let text = std::fs::read_to_string(desktop_file(app_id)?.1).ok()?;
    Some(ini_section(&text, "Desktop Entry").get(key).map(|v| v.to_string()))
}

/// The desktop file a window with `app_id` (a Wayland app id or X11
/// class) belongs to, by the rule the shell uses
/// (`caelum_config::desktop_entry`): its id's stem (`rashevsky` for the
/// class `Rashevsky-desktop`) and its path. A file named after the app id
/// is found directly; otherwise every desktop file is read, once until an
/// applications directory changes.
pub fn desktop_file(app_id: &str) -> Option<(String, PathBuf)> {
    if app_id.is_empty() {
        return None;
    }
    let dirs = application_dirs();
    for name in [app_id.to_string(), app_id.to_lowercase()] {
        if let Some(p) = dirs.iter().map(|d| d.join(format!("{name}.desktop"))).find(|p| p.is_file())
            && !is_hidden(&p)
        {
            return Some((name, p));
        }
    }
    let index = desktop_index();
    let entries = &index.entries;
    caelum_config::desktop_entry::entry_for_app_id(app_id, entries, |e| {
        (e.stem.as_str(), e.wm_class.as_deref())
    })
    .map(|e| (e.stem.clone(), e.path.clone()))
}

/// Every desktop file, read again if an applications directory changed.
fn desktop_index() -> Arc<DesktopIndex> {
    static INDEX: Mutex<Option<Arc<DesktopIndex>>> = Mutex::new(None);
    let dirs = application_dirs();
    let stamp: Vec<Option<std::time::SystemTime>> = dirs
        .iter()
        .map(|d| std::fs::metadata(d).and_then(|m| m.modified()).ok())
        .collect();
    if let Some(i) = lock(&INDEX).as_ref().filter(|i| i.stamp == stamp) {
        return i.clone();
    }
    let index = Arc::new(DesktopIndex::read(&dirs, stamp));
    *lock(&INDEX) = Some(index.clone());
    index
}

/// `$XDG_DATA_HOME/applications` then each `$XDG_DATA_DIRS/applications`.
fn application_dirs() -> Vec<PathBuf> {
    data_dirs().into_iter().map(|d| d.join("applications")).collect()
}

fn is_hidden(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .is_ok_and(|t| ini_section(&t, "Desktop Entry").get("Hidden") == Some(&"true"))
}

/// Every visible desktop file on the data path (the first of each id),
/// with its id's stem and `StartupWMClass`.
struct DesktopIndex {
    stamp: Vec<Option<std::time::SystemTime>>,
    entries: Vec<DesktopEntry>,
}

struct DesktopEntry {
    stem: String,
    wm_class: Option<String>,
    path: PathBuf,
}

impl DesktopIndex {
    fn read(dirs: &[PathBuf], stamp: Vec<Option<std::time::SystemTime>>) -> DesktopIndex {
        // Desktop file ids: a file in a subdirectory joins it with '-'
        // (`kde4/a.desktop` is `kde4-a.desktop`).
        fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>, depth: u32) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let (path, name) = (e.path(), e.file_name());
                let Some(name) = name.to_str() else { continue };
                if path.is_dir() && depth < 4 {
                    walk(&path, &format!("{prefix}{name}-"), out, depth + 1);
                } else if let Some(stem) = name.strip_suffix(".desktop") {
                    out.push((format!("{prefix}{stem}"), path));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut entries = Vec::new();
        for d in dirs {
            let mut files = Vec::new();
            walk(d, "", &mut files, 0);
            files.sort();
            for (stem, path) in files {
                if !seen.insert(stem.clone()) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let section = ini_section(&text, "Desktop Entry");
                if section.get("Hidden") == Some(&"true") {
                    continue;
                }
                let wm_class = section.get("StartupWMClass").map(|c| c.to_string());
                entries.push(DesktopEntry { stem, wm_class, path });
            }
        }
        // The shell's order: by id.
        entries.sort_by(|a, b| a.stem.cmp(&b.stem));
        DesktopIndex { stamp, entries }
    }
}

/// An icon to draw: an app's, else the theme's `fallback`, `size` logical
/// pixels at `scale`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Want {
    pub app_id: String,
    pub fallback: &'static str,
    pub theme: String,
    pub size: i32,
    pub scale: i32,
}

type Pixels = Option<Vec<u32>>;

/// An icon a thread draws ahead.
enum Ahead {
    /// `asked`: a frame wanted it already.
    Drawing {
        asked: bool,
    },
    Drawn(Pixels),
}

/// Icons drawn ahead and not taken yet.
static AHEAD: Mutex<VecDeque<(Want, Ahead)>> = Mutex::new(VecDeque::new());
/// So many of them are kept: some windows never show.
const KEPT: usize = 32;
/// Wakes the event loop when an icon a frame went without is drawn.
static DRAWN: OnceLock<Ping> = OnceLock::new();

/// `ping` is to have everything drawn again.
pub fn on_drawn(ping: Ping) {
    let _ = DRAWN.set(ping);
}

/// Has everything drawn again: a thread has something a frame went without.
pub fn drawn() {
    if let Some(ping) = DRAWN.get() {
        ping.ping();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Want {
    /// Has a thread draw it, for a window that is about to show it.
    pub fn ahead(self) {
        let mut ahead = lock(&AHEAD);
        if ahead.iter().any(|(w, _)| *w == self) {
            return;
        }
        let want = self.clone();
        let draw = move || {
            // A file that panics its decoder is no icon.
            let pixels = std::panic::catch_unwind(|| want.draw()).unwrap_or(None);
            let mut ahead = lock(&AHEAD);
            let Some((_, a)) = ahead.iter_mut().find(|(w, _)| *w == want) else {
                // Pushed out by newer ones; a frame may have gone without it.
                return drawn();
            };
            let old = std::mem::replace(a, Ahead::Drawn(pixels));
            if let Ahead::Drawing { asked: true } = old {
                drawn();
            }
        };
        let thread = std::thread::Builder::new().name("icon".into());
        if thread.spawn(draw).is_ok() {
            ahead.push_back((self, Ahead::Drawing { asked: false }));
            if ahead.len() > KEPT {
                ahead.pop_front();
            }
        }
    }

    /// The icon in premultiplied ARGB, `Some(None)` if there is none.
    /// `None` while a thread draws it: the frame goes without, as waiting
    /// for a thread of normal priority on a busy machine could take long,
    /// and another follows when it is done ([`on_drawn`]).
    pub fn pixels(&self) -> Option<Pixels> {
        let mut ahead = lock(&AHEAD);
        match ahead.iter().position(|(w, _)| w == self) {
            Some(i) => match &mut ahead[i].1 {
                Ahead::Drawing { asked } => {
                    *asked = true;
                    None
                }
                Ahead::Drawn(pixels) => {
                    let pixels = pixels.take();
                    ahead.remove(i);
                    Some(pixels)
                }
            },
            None => {
                drop(ahead);
                Some(self.draw())
            }
        }
    }

    fn draw(&self) -> Pixels {
        let name = if self.app_id.is_empty() {
            // For the next one: any app may need the list.
            desktop_index();
            String::new()
        } else {
            icon_name(&self.app_id)
        };
        let path = [name.as_str(), self.fallback]
            .iter()
            .filter(|n| !n.is_empty())
            .find_map(|n| lookup(&self.theme, n, self.size as u32))?;
        rasterize(&path, (self.size * self.scale) as u32)
    }
}

/// Rasterizes an icon file into `px`×`px` premultiplied ARGB pixels.
pub fn rasterize(path: &Path, px: u32) -> Option<Vec<u32>> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz") {
        let data = std::fs::read(path).ok()?;
        let tree = resvg::usvg::Tree::from_data(
            &data,
            &resvg::usvg::Options::default(),
            &resvg::usvg::Resolvers::default(),
        )
        .ok()?;
        let mut pm = resvg::tiny_skia::Pixmap::new(px, px)?;
        let size = tree.size();
        let s = (px as f32 / size.width()).min(px as f32 / size.height());
        let (dx, dy) = (
            (px as f32 - size.width() * s) / 2.0,
            (px as f32 - size.height() * s) / 2.0,
        );
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_row(s, 0.0, 0.0, s, dx, dy),
            &mut pm.as_mut(),
        );
        Some(
            pm.data()
                .chunks_exact(4)
                .map(|p| {
                    (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32
                })
                .collect(),
        )
    } else {
        let img = wisp::image::Image::load(path).ok()?;
        let mut pm = wisp::render::Pixmap::new(px as i32, px as i32);
        let mut list = wisp::render::DisplayList::default();
        let vp = wisp::IRect::new(0, 0, px as i32, px as i32);
        let mut p = wisp::render::Painter::new(&mut list, 1.0, vp);
        p.image(
            &img,
            wisp::Rect::new(0.0, 0.0, px as f32, px as f32),
            wisp::Radii::ZERO,
            1.0,
        );
        let fonts = wisp::text::Fonts::empty();
        wisp::render::Renderer::default().render(
            &list,
            &mut pm.target(),
            &[vp],
            &fonts,
            wisp::Color::rgba(0, 0, 0, 0),
        );
        Some(pm.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_reads_one_section() {
        let t = "[A]\nx=1\n[Desktop Entry]\nName=Foot\nIcon=foot\n[Other]\nIcon=no\n";
        let s = ini_section(t, "Desktop Entry");
        assert_eq!(s.get("Icon"), Some(&"foot"));
        assert_eq!(s.get("x"), None);
        // A section given twice is one, a key's first value stands, and a
        // header without its bracket belongs to no section.
        let t = "[A]\nx=1\n[B]\ny=2\n[A]\nx=3\nz=4\n[C\nw=5\n";
        let s = ini_sections(t);
        assert_eq!(s["A"], HashMap::from([("x", "1"), ("z", "4")]));
        assert_eq!((s["B"].len(), s.len()), (1, 2));
        assert_eq!(ini_section(t, "A"), s["A"]);
        assert_eq!(ini_section(t, "B"), s["B"]);
        assert!(ini_section(t, "C").is_empty());
    }

    #[test]
    fn an_icon_drawn_ahead_is_the_same() {
        let want = Want {
            app_id: "caelum-test-ahead".into(),
            fallback: "application-x-executable",
            theme: "breeze".into(),
            size: 16,
            scale: 2,
        };
        let now = want.pixels().unwrap();
        want.clone().ahead();
        want.clone().ahead();
        assert_eq!(lock(&AHEAD).iter().filter(|(w, _)| *w == want).count(), 1);
        let drawn = loop {
            match want.pixels() {
                Some(pixels) => break pixels,
                None => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        };
        assert_eq!(drawn, now);
        assert!(!lock(&AHEAD).iter().any(|(w, _)| *w == want));
        assert!(now.is_none_or(|p| p.len() == 32 * 32));
    }

    #[test]
    fn size_matching() {
        let fixed = Dir {
            path: String::new(),
            size: 16,
            min: 16,
            max: 16,
            threshold: 2,
            kind: Kind::Fixed,
            scale: 1,
        };
        assert!(fixed.matches(16, 1));
        assert!(!fixed.matches(20, 1));
        assert_eq!(fixed.distance(20, 1), 4);
        let scal = Dir {
            path: String::new(),
            size: 48,
            min: 8,
            max: 512,
            threshold: 2,
            kind: Kind::Scalable,
            scale: 1,
        };
        assert!(scal.matches(20, 1));
        let thr = Dir {
            path: String::new(),
            size: 22,
            min: 22,
            max: 22,
            threshold: 2,
            kind: Kind::Threshold,
            scale: 1,
        };
        assert!(thr.matches(20, 1));
        assert!(!thr.matches(18, 1));
    }
}
