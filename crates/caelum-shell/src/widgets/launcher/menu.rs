//! The applications menu: the categories Kickoff's sidebar lists, built
//! from the XDG Desktop Menu files Plasma uses
//! (`$XDG_CONFIG_DIRS/menus/${XDG_MENU_PREFIX}applications.menu`, with
//! `applications-merged/` and kmenuedit's `applications-kmenuedit.menu`).
//!
//! Supported: `Menu`, `Name`, `Directory`, `Include`/`Exclude` with
//! `Filename`, `Category`, `All`, `And`, `Or`, `Not`; `OnlyUnallocated`,
//! `NotOnlyUnallocated`, `Deleted`, `NotDeleted`; `MergeFile`, `MergeDir`,
//! `DefaultMergeDirs`; `Layout`/`DefaultLayout` with `Filename`,
//! `Menuname`, `Separator`, `Merge`. Every menu draws from all installed
//! applications (`DefaultAppDirs`, which is all Plasma's files use); `Move`
//! and `LegacyDir` are ignored.
//!
//! Kickoff shows each top-level menu as one flat category (`flat: true`):
//! submenus are spliced in at their place in the layout.

use crate::apps::{AppIndex, Locale};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One entry of a category's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A desktop file id.
    App(String),
    Separator,
}

/// A sidebar category.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Category {
    pub name: String,
    pub icon: String,
    pub items: Vec<Item>,
}

impl Category {
    #[cfg(test)]
    pub fn apps(&self) -> impl Iterator<Item = &str> {
        self.items.iter().filter_map(|i| match i {
            Item::App(id) => Some(id.as_str()),
            Item::Separator => None,
        })
    }
}

#[derive(Clone, Debug)]
enum Match {
    Filename(String),
    Category(String),
    All,
    And(Vec<Match>),
    Or(Vec<Match>),
    Not(Vec<Match>),
}

impl Match {
    fn test(&self, id: &str, cats: &[String]) -> bool {
        match self {
            Match::Filename(f) => f == id,
            Match::Category(c) => cats.iter().any(|x| x == c),
            Match::All => true,
            Match::And(v) => v.iter().all(|m| m.test(id, cats)),
            Match::Or(v) => v.iter().any(|m| m.test(id, cats)),
            Match::Not(v) => !v.iter().any(|m| m.test(id, cats)),
        }
    }
}

#[derive(Clone, Debug)]
enum Layout {
    Filename(String),
    Menuname(String),
    Separator,
    /// `menus`, `files` or `all`.
    Merge(Merge),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Merge {
    Menus,
    Files,
    All,
}

#[derive(Clone, Debug, Default)]
struct RawMenu {
    name: String,
    directories: Vec<String>,
    only_unallocated: Option<bool>,
    deleted: Option<bool>,
    /// `(include?, rule)` in document order.
    rules: Vec<(bool, Match)>,
    layout: Option<Vec<Layout>>,
    default_layout: Option<Vec<Layout>>,
    children: Vec<RawMenu>,
}

/// Where menu files are looked up: `$XDG_CONFIG_HOME` then `$XDG_CONFIG_DIRS`.
fn config_dirs() -> Vec<PathBuf> {
    let mut v = vec![caelum_config::paths::config_home()];
    let dirs = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    v.extend(
        dirs.split(':')
            .filter(|d| Path::new(d).is_absolute())
            .map(PathBuf::from),
    );
    v
}

struct Parser {
    config_dirs: Vec<PathBuf>,
    /// Files being merged, against include loops.
    stack: Vec<PathBuf>,
}

impl Parser {
    fn parse_file(&mut self, path: &Path, into: &mut RawMenu) {
        let canon = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        if self.stack.contains(&canon) || self.stack.len() > 16 {
            return;
        }
        // xdg-desktop-menu leaves an empty placeholder file behind.
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        let opts = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let Ok(doc) = roxmltree::Document::parse_with_options(&text, opts) else {
            eprintln!("caelum-shell: {}: not a menu file", path.display());
            return;
        };
        let root = doc.root_element();
        if root.tag_name().name() != "Menu" {
            return;
        }
        self.stack.push(canon);
        self.menu_body(root, path, into);
        self.stack.pop();
    }

    /// Reads the children of a `<Menu>` element into `m`.
    fn menu_body(&mut self, node: roxmltree::Node, file: &Path, m: &mut RawMenu) {
        for c in node.children().filter(|c| c.is_element()) {
            let text = || c.text().unwrap_or("").trim().to_owned();
            match c.tag_name().name() {
                "Name" => m.name = text(),
                "Directory" => m.directories.push(text()),
                "OnlyUnallocated" => m.only_unallocated = Some(true),
                "NotOnlyUnallocated" => m.only_unallocated = Some(false),
                "Deleted" => m.deleted = Some(true),
                "NotDeleted" => m.deleted = Some(false),
                "Include" => m.rules.push((true, Match::Or(matches(c)))),
                "Exclude" => m.rules.push((false, Match::Or(matches(c)))),
                "Layout" => m.layout = Some(layout(c)),
                "DefaultLayout" => m.default_layout = Some(layout(c)),
                "Menu" => {
                    let mut sub = RawMenu::default();
                    self.menu_body(c, file, &mut sub);
                    m.children.push(sub);
                }
                "MergeFile" => {
                    if c.attribute("type") == Some("parent") {
                        continue;
                    }
                    let name = text();
                    if let Some(p) = self.locate(&name, file) {
                        self.parse_file(&p, m);
                    }
                }
                "MergeDir" => {
                    let d = PathBuf::from(text());
                    let d = if d.is_absolute() {
                        d
                    } else {
                        file.parent().unwrap_or(Path::new("/")).join(d)
                    };
                    self.merge_dir(&d, m);
                }
                "DefaultMergeDirs" => {
                    // Lowest priority first, so the user's files merge last.
                    for d in self.config_dirs.clone().iter().rev() {
                        self.merge_dir(&d.join("menus/applications-merged"), m);
                    }
                }
                _ => {}
            }
        }
    }

    fn merge_dir(&mut self, dir: &Path, m: &mut RawMenu) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "menu"))
            .collect();
        files.sort();
        for f in files {
            self.parse_file(&f, m);
        }
    }

    /// A relative `MergeFile` is looked up in the config dirs' `menus/`, as
    /// KDE does (kmenuedit writes its file to `~/.config/menus/`), then
    /// beside the file that names it.
    fn locate(&self, name: &str, from: &Path) -> Option<PathBuf> {
        let p = Path::new(name);
        if p.is_absolute() {
            return p.is_file().then(|| p.to_owned());
        }
        let current = from.canonicalize().ok();
        self.config_dirs
            .iter()
            .map(|d| d.join("menus").join(name))
            .chain(from.parent().map(|d| d.join(name)))
            .find(|c| c.is_file() && c.canonicalize().ok() != current)
    }
}

fn matches(node: roxmltree::Node) -> Vec<Match> {
    node.children()
        .filter(|c| c.is_element())
        .filter_map(|c| {
            let text = || c.text().unwrap_or("").trim().to_owned();
            Some(match c.tag_name().name() {
                "Filename" => Match::Filename(text()),
                "Category" => Match::Category(text()),
                "All" => Match::All,
                "And" => Match::And(matches(c)),
                "Or" => Match::Or(matches(c)),
                "Not" => Match::Not(matches(c)),
                _ => return None,
            })
        })
        .collect()
}

fn layout(node: roxmltree::Node) -> Vec<Layout> {
    node.children()
        .filter(|c| c.is_element())
        .filter_map(|c| {
            let text = || c.text().unwrap_or("").trim().to_owned();
            Some(match c.tag_name().name() {
                "Filename" => Layout::Filename(text()),
                "Menuname" => Layout::Menuname(text()),
                "Separator" => Layout::Separator,
                "Merge" => Layout::Merge(match c.attribute("type") {
                    Some("menus") => Merge::Menus,
                    Some("files") => Merge::Files,
                    _ => Merge::All,
                }),
                _ => return None,
            })
        })
        .collect()
}

/// Folds submenus of the same name into the first (the spec's merging
/// step), recursively; later values of single settings win.
fn consolidate(m: &mut RawMenu) {
    let mut out: Vec<RawMenu> = Vec::new();
    for c in std::mem::take(&mut m.children) {
        match out.iter_mut().find(|o| o.name == c.name) {
            Some(o) => {
                o.directories.extend(c.directories);
                o.only_unallocated = c.only_unallocated.or(o.only_unallocated);
                o.deleted = c.deleted.or(o.deleted);
                o.rules.extend(c.rules);
                o.layout = c.layout.or(o.layout.take());
                o.default_layout = c.default_layout.or(o.default_layout.take());
                o.children.extend(c.children);
            }
            None => out.push(c),
        }
    }
    for o in &mut out {
        consolidate(o);
    }
    m.children = out;
}

/// A menu after allocation: its entries and submenus.
struct Built {
    name: String,
    /// Menus named `.something` allocate entries but are never shown
    /// (kmenuedit hides entries by moving them into `.hidden`).
    hidden: bool,
    title: String,
    icon: String,
    entries: Vec<String>,
    layout: Vec<Layout>,
    children: Vec<Built>,
}

fn directory_file(names: &[String], dirs: &[PathBuf], locale: &Locale) -> Option<(String, String)> {
    // The last `<Directory>` wins; each is looked up in the data dirs.
    for n in names.iter().rev() {
        for d in dirs {
            let Ok(text) = std::fs::read_to_string(d.join(n)) else {
                continue;
            };
            let (mut name, mut rank, mut icon) = (String::new(), None, String::new());
            let mut in_group = false;
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_group = line == "[Desktop Entry]";
                    continue;
                }
                let Some((k, v)) = line.split_once('=').filter(|_| in_group) else {
                    continue;
                };
                let k = k.trim();
                if k == "Icon" {
                    icon = v.trim().to_owned();
                } else if k == "Name" && rank.is_none() {
                    name = v.trim().to_owned();
                    rank = Some(0);
                } else if let Some(tag) = k.strip_prefix("Name[").and_then(|t| t.strip_suffix(']'))
                {
                    let r = locale.rank(tag);
                    if r.is_some() && r > rank {
                        name = v.trim().to_owned();
                        rank = r;
                    }
                }
            }
            return Some((name, icon));
        }
    }
    None
}

/// Builds the categories for `index` from the session's menu files.
pub fn load(index: &AppIndex) -> Vec<Category> {
    let prefix = std::env::var("XDG_MENU_PREFIX").unwrap_or_else(|_| "plasma-".into());
    let cfg = config_dirs();
    let file = [
        format!("{prefix}applications.menu"),
        "applications.menu".to_owned(),
    ]
    .iter()
    .flat_map(|n| cfg.iter().map(move |d| d.join("menus").join(n)))
    .find(|p| p.is_file());
    let Some(file) = file else {
        return fallback(index);
    };
    let mut parser = Parser {
        config_dirs: cfg,
        stack: Vec::new(),
    };
    let mut root = RawMenu::default();
    parser.parse_file(&file, &mut root);
    let cats = build(index, root);
    if cats.is_empty() {
        fallback(index)
    } else {
        cats
    }
}

/// The categories from an already parsed root menu.
fn build(index: &AppIndex, mut root: RawMenu) -> Vec<Category> {
    consolidate(&mut root);
    let locale = Locale::from_env();
    let mut dir_dirs = vec![caelum_config::paths::data_home().join("desktop-directories")];
    let data = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dir_dirs.extend(
        data.split(':')
            .map(|d| Path::new(d).join("desktop-directories")),
    );
    // Every installed entry can be allocated (NoDisplay ones too); only
    // shown ones are listed.
    let pool: Vec<(&str, &[String])> = index
        .apps
        .iter()
        .map(|e| (e.id.as_str(), e.categories.as_slice()))
        .collect();
    let mut allocated = HashSet::new();
    let default_layout = vec![Layout::Merge(Merge::Menus), Layout::Merge(Merge::Files)];
    let mut built = allocate(
        &root,
        &pool,
        &mut allocated,
        false,
        &default_layout,
        &dir_dirs,
        &locale,
    );
    allocate_unallocated(&root, &mut built, &pool, &allocated);
    let names: HashMap<&str, &str> = index
        .apps
        .iter()
        .map(|e| (e.id.as_str(), e.name.as_str()))
        .collect();
    let shown = |id: &str| index.is_shown(id);
    let mut cats = Vec::new();
    for item in ordered(&built, &names) {
        if let Ordered::Menu(m) = item {
            let mut items = Vec::new();
            let mut seen = HashSet::new();
            flatten(m, &names, &shown, &mut items, &mut seen);
            tidy_separators(&mut items);
            if items.iter().any(|i| matches!(i, Item::App(_))) {
                cats.push(Category {
                    name: m.title.clone(),
                    icon: m.icon.clone(),
                    items,
                });
            }
        }
    }
    cats
}

/// Pass one: every menu that is not `OnlyUnallocated`, recording what it took.
fn allocate(
    m: &RawMenu,
    pool: &[(&str, &[String])],
    allocated: &mut HashSet<String>,
    only_unallocated_pass: bool,
    parent_layout: &[Layout],
    dir_dirs: &[PathBuf],
    locale: &Locale,
) -> Built {
    let mut entries: Vec<String> = Vec::new();
    if !m.only_unallocated.unwrap_or(false) && !only_unallocated_pass {
        entries = apply_rules(&m.rules, pool.iter().copied());
        allocated.extend(entries.iter().cloned());
    }
    let default_layout = m
        .default_layout
        .clone()
        .unwrap_or_else(|| parent_layout.to_vec());
    let (title, icon) = directory_file(&m.directories, dir_dirs, locale).unwrap_or_default();
    let children = m
        .children
        .iter()
        .filter(|c| !c.deleted.unwrap_or(false))
        .map(|c| allocate(c, pool, allocated, false, &default_layout, dir_dirs, locale))
        .collect();
    Built {
        name: m.name.clone(),
        hidden: m.name.starts_with('.'),
        title: if title.is_empty() {
            m.name.clone()
        } else {
            title
        },
        icon,
        entries,
        layout: m.layout.clone().unwrap_or(default_layout),
        children,
    }
}

/// Pass two: `OnlyUnallocated` menus take only what no other menu took.
fn allocate_unallocated(
    m: &RawMenu,
    b: &mut Built,
    pool: &[(&str, &[String])],
    allocated: &HashSet<String>,
) {
    if m.only_unallocated.unwrap_or(false) {
        b.entries = apply_rules(
            &m.rules,
            pool.iter()
                .copied()
                .filter(|(id, _)| !allocated.contains(*id)),
        );
    }
    let live = m.children.iter().filter(|c| !c.deleted.unwrap_or(false));
    for (c, cb) in live.zip(b.children.iter_mut()) {
        allocate_unallocated(c, cb, pool, allocated);
    }
}

fn apply_rules<'a>(
    rules: &[(bool, Match)],
    pool: impl Iterator<Item = (&'a str, &'a [String])> + Clone,
) -> Vec<String> {
    let mut set: Vec<String> = Vec::new();
    let mut have: HashSet<String> = HashSet::new();
    for (include, rule) in rules {
        if *include {
            for (id, cats) in pool.clone() {
                if !have.contains(id) && rule.test(id, cats) {
                    have.insert(id.to_owned());
                    set.push(id.to_owned());
                }
            }
        } else {
            set.retain(|id| {
                let cats = pool
                    .clone()
                    .find(|(i, _)| i == id)
                    .map_or(&[][..], |(_, c)| c);
                let drop = rule.test(id, cats);
                if drop {
                    have.remove(id);
                }
                !drop
            });
        }
    }
    set
}

enum Ordered<'a> {
    Menu(&'a Built),
    App(&'a str),
    Separator,
}

/// A menu's items in layout order: named items where the layout names
/// them, the rest at the `Merge` points sorted by display name.
fn ordered<'a>(b: &'a Built, names: &HashMap<&str, &str>) -> Vec<Ordered<'a>> {
    let mut layout = b.layout.clone();
    if !layout.iter().any(|l| matches!(l, Layout::Merge(_))) {
        layout.push(Layout::Merge(Merge::All));
    }
    let named_files: HashSet<&str> = layout
        .iter()
        .filter_map(|l| match l {
            Layout::Filename(f) => Some(f.as_str()),
            _ => None,
        })
        .collect();
    let named_menus: HashSet<&str> = layout
        .iter()
        .filter_map(|l| match l {
            Layout::Menuname(n) => Some(n.as_str()),
            _ => None,
        })
        .collect();
    let title = |id: &str| names.get(id).copied().unwrap_or(id).to_lowercase();
    let mut menus: Vec<&Built> = b
        .children
        .iter()
        .filter(|c| !c.hidden && !named_menus.contains(c.name.as_str()))
        .collect();
    menus.sort_by_key(|m| m.title.to_lowercase());
    let mut files: Vec<&str> = b
        .entries
        .iter()
        .map(String::as_str)
        .filter(|f| !named_files.contains(f))
        .collect();
    files.sort_by_cached_key(|f| title(f));
    let mut out = Vec::new();
    let mut merged_menus = false;
    let mut merged_files = false;
    for l in &layout {
        match l {
            Layout::Filename(f) => {
                if let Some(e) = b.entries.iter().find(|e| e == &f) {
                    out.push(Ordered::App(e));
                }
            }
            Layout::Menuname(n) => {
                if let Some(c) = b.children.iter().find(|c| &c.name == n && !c.hidden) {
                    out.push(Ordered::Menu(c));
                }
            }
            Layout::Separator => out.push(Ordered::Separator),
            Layout::Merge(Merge::Menus) if !merged_menus => {
                merged_menus = true;
                out.extend(menus.iter().map(|m| Ordered::Menu(m)));
            }
            Layout::Merge(Merge::Files) if !merged_files => {
                merged_files = true;
                out.extend(files.iter().map(|f| Ordered::App(f)));
            }
            Layout::Merge(Merge::All) if !merged_menus && !merged_files => {
                merged_menus = true;
                merged_files = true;
                let mut both: Vec<(String, Ordered)> = menus
                    .iter()
                    .map(|m| (m.title.to_lowercase(), Ordered::Menu(m)))
                    .collect();
                both.extend(files.iter().map(|f| (title(f), Ordered::App(f))));
                both.sort_by(|a, b| a.0.cmp(&b.0));
                out.extend(both.into_iter().map(|(_, o)| o));
            }
            Layout::Merge(_) => {}
        }
    }
    out
}

fn flatten(
    b: &Built,
    names: &HashMap<&str, &str>,
    shown: &dyn Fn(&str) -> bool,
    out: &mut Vec<Item>,
    seen: &mut HashSet<String>,
) {
    for o in ordered(b, names) {
        match o {
            Ordered::App(id) => {
                if shown(id) && seen.insert(id.to_owned()) {
                    out.push(Item::App(id.to_owned()));
                }
            }
            Ordered::Separator => out.push(Item::Separator),
            Ordered::Menu(m) => {
                out.push(Item::Separator);
                flatten(m, names, shown, out, seen);
                out.push(Item::Separator);
            }
        }
    }
}

/// No separator first, last or twice in a row.
fn tidy_separators(items: &mut Vec<Item>) {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    for i in items.drain(..) {
        if i == Item::Separator && out.last().is_none_or(|l| *l == Item::Separator) {
            continue;
        }
        out.push(i);
    }
    while out.last() == Some(&Item::Separator) {
        out.pop();
    }
    *items = out;
}

/// Without menu files: one category per main freedesktop category.
fn fallback(index: &AppIndex) -> Vec<Category> {
    const MAIN: &[(&str, &str, &str)] = &[
        ("Development", "Development", "applications-development"),
        ("Education", "Education", "applications-education"),
        ("Game", "Games", "applications-games"),
        ("Graphics", "Graphics", "applications-graphics"),
        ("Network", "Internet", "applications-internet"),
        ("AudioVideo", "Multimedia", "applications-multimedia"),
        ("Office", "Office", "applications-office"),
        ("Science", "Science", "applications-science"),
        ("Settings", "Settings", "preferences-system"),
        ("System", "System", "applications-system"),
        ("Utility", "Utilities", "applications-utilities"),
    ];
    let mut cats: Vec<Category> = MAIN
        .iter()
        .map(|(cat, name, icon)| {
            let mut apps: Vec<_> = index
                .shown()
                .filter(|e| e.categories.iter().any(|c| c == cat))
                .collect();
            apps.sort_by_cached_key(|e| e.name.to_lowercase());
            Category {
                name: (*name).into(),
                icon: (*icon).into(),
                items: apps.into_iter().map(|e| Item::App(e.id.clone())).collect(),
            }
        })
        .filter(|c| !c.items.is_empty())
        .collect();
    cats.sort_by(|a, b| a.name.cmp(&b.name));
    cats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(entries: &[(&str, &str, &str)]) -> AppIndex {
        let dir = caelum_config::paths::expand_tilde(Path::new("~/.cache/caelum-shell-tests"))
            .join(format!("menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (id, name, cats) in entries {
            std::fs::write(
                dir.join(id),
                format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec=true\nCategories={cats}\n"
                ),
            )
            .unwrap();
        }
        let idx = AppIndex::load(
            std::slice::from_ref(&dir),
            &["KDE".into()],
            &Locale::default(),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        idx
    }

    fn parse(xml: &str) -> RawMenu {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let mut p = Parser {
            config_dirs: Vec::new(),
            stack: Vec::new(),
        };
        let mut m = RawMenu::default();
        p.menu_body(doc.root_element(), Path::new("/nonexistent/x.menu"), &mut m);
        m
    }

    fn names(c: &Category) -> Vec<&str> {
        c.items
            .iter()
            .map(|i| match i {
                Item::App(id) => id.as_str(),
                Item::Separator => "--",
            })
            .collect()
    }

    #[test]
    fn rules_allocation_layout_and_flattening() {
        let idx = index(&[
            ("gimp.desktop", "GIMP", "Graphics;"),
            ("krita.desktop", "Krita", "Graphics;Qt;"),
            ("inkscape.desktop", "Inkscape", "Graphics;VectorGraphics;"),
            ("viewer.desktop", "Viewer", "Graphics;Viewer;"),
            ("konsole.desktop", "Konsole", "System;TerminalEmulator;"),
            ("odd.desktop", "Odd One", "X-Nothing;"),
        ]);
        let root = parse(
            r#"<Menu><Name>Applications</Name>
                 <DefaultLayout><Merge type="menus"/><Merge type="files"/><Separator/><Menuname>More</Menuname></DefaultLayout>
                 <Menu><Name>Graphics</Name>
                   <Include><Category>Graphics</Category></Include>
                   <Exclude><Category>Viewer</Category></Exclude>
                   <Menu><Name>More</Name><Include><Filename>viewer.desktop</Filename></Include></Menu>
                   <Menu><Name>Vector</Name><Include><And><Category>Graphics</Category><Category>VectorGraphics</Category></And></Include></Menu>
                 </Menu>
                 <Menu><Name>System</Name>
                   <Layout><Filename>konsole.desktop</Filename><Merge type="all"/></Layout>
                   <Include><Category>System</Category></Include>
                 </Menu>
                 <Menu><Name>Lost</Name><OnlyUnallocated/><Include><All/></Include></Menu>
                 <Menu><Name>.hidden</Name><Include><Filename>odd.desktop</Filename></Include></Menu>
                 <Menu><Name>Empty</Name></Menu>
                 <Menu><Name>Gone</Name><Include><All/></Include><Deleted/></Menu>
               </Menu>"#,
        );
        let cats = build(&idx, root);
        let titles: Vec<&str> = cats.iter().map(|c| c.name.as_str()).collect();
        // Sorted by title; empty and deleted menus dropped; ".hidden" never
        // shown, but it allocates `odd`, so "Lost" (OnlyUnallocated) is empty.
        assert_eq!(titles, ["Graphics", "System"]);
        // Submenus first (Vector), then files by name, then "More" after a separator.
        assert_eq!(
            names(&cats[0]),
            [
                "inkscape.desktop",
                "--",
                "gimp.desktop",
                "krita.desktop",
                "--",
                "viewer.desktop"
            ]
        );
        assert_eq!(names(&cats[1]), ["konsole.desktop"]);
    }

    #[test]
    fn same_named_menus_merge_and_later_settings_win() {
        let mut root = parse(
            r#"<Menu><Menu><Name>A</Name><Include><Filename>a.desktop</Filename></Include></Menu>
                     <Menu><Name>A</Name><Include><Filename>b.desktop</Filename></Include><Deleted/></Menu>
                     <Menu><Name>A</Name><NotDeleted/></Menu></Menu>"#,
        );
        consolidate(&mut root);
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].rules.len(), 2);
        assert_eq!(root.children[0].deleted, Some(false));
    }

    #[test]
    fn matching_logic() {
        let m = Match::And(vec![
            Match::Category("A".into()),
            Match::Not(vec![
                Match::Category("B".into()),
                Match::Filename("x".into()),
            ]),
        ]);
        assert!(m.test("y", &["A".into()]));
        assert!(!m.test("y", &["A".into(), "B".into()]));
        assert!(!m.test("x", &["A".into()]));
    }

    /// The user's real menu: Kickoff's top-level categories come out, and
    /// kmenuedit's hidden entry stays hidden.
    #[test]
    fn real_plasma_menu() {
        if !Path::new("/etc/xdg/menus/plasma-applications.menu").exists() {
            return;
        }
        let idx = crate::apps::AppIndex::load(
            &crate::apps::application_dirs(),
            &["KDE".into()],
            &Locale::from_env(),
        );
        let t0 = std::time::Instant::now();
        let cats = load(&idx);
        let took = t0.elapsed();
        let titles: Vec<&str> = cats.iter().map(|c| c.name.as_str()).collect();
        eprintln!("menu: {} categories in {took:?}: {titles:?}", cats.len());
        assert!(
            titles.contains(&"System") && titles.contains(&"Utilities"),
            "{titles:?}"
        );
        assert!(
            !cats
                .iter()
                .flat_map(|c| c.apps())
                .any(|a| a == "deskloop.desktop")
        );
    }
}
