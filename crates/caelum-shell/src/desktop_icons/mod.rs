//! The desktop icons: Plasma's folder view of `~/Desktop` on a bottom-layer
//! surface.
//!
//! The shell owns an [`Icons`]: it opens the layer when the outputs are
//! known, routes [`IconsMsg`] to [`Icons::update`] and keys to
//! [`Icons::on_key`], and asks [`Icons::view`] for the layer's and the
//! context menu's elements. The folder is read on a thread and watched
//! with inotify; file operations and launches run on threads too, so the
//! desktop never waits on the disk or D-Bus.

pub mod actions;
pub mod grid;
pub mod mime;
pub mod model;
pub mod save;
pub mod shadow;
pub mod trash;
pub mod view;
#[cfg(not(target_os = "wasi"))]
pub mod watch;
pub mod wrap;

use crate::theme::{color, pt_to_px};
use crate::widget::Msg;
use caelum_config::Theme as Palette;
use grid::{Dir, Grid};
use model::Entry;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use view::{Art, IconGrid, PointerSink, Scene};
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::{Ctx, WindowId};

/// The icons layer's messages (`Msg::Icons`).
#[derive(Clone)]
pub enum IconsMsg {
    /// The folder changed (inotify) or Refresh was chosen.
    Changed,
    /// A scan finished; stale generations are dropped.
    Scanned(u64, Arc<Vec<Entry>>),
    /// A left press: on an item (`name`) or on empty space.
    Click {
        name: Option<String>,
        ctrl: bool,
        shift: bool,
    },
    Open(String),
    /// The rubber band covers these items (added to the selection with Ctrl).
    Band(Vec<String>, bool),
    /// Items dragged by whole cells.
    Drop(Vec<String>, (i64, i64)),
    /// A right press at `at` (layer coordinates), on an item or not.
    Menu {
        at: (f32, f32),
        name: Option<String>,
    },
    Choose(Action),
    CloseMenu,
    Key(KeyEvent),
    RenameText(String),
    RenameCommit,
    /// A file operation finished: a rename's or creation's new name (and
    /// for a creation, the cell it was made in, then renamed inline).
    Done(Result<Done, String>),
}

#[derive(Clone, Debug)]
pub enum Done {
    Nothing,
    Renamed {
        from: String,
        to: String,
    },
    Created {
        name: String,
        cell: Option<(u32, u32)>,
    },
}

/// A context menu entry.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Open,
    OpenWith(String),
    Rename,
    Trash,
    Properties,
    NewFolder,
    NewFile,
    Terminal,
    Refresh,
    Wallpaper,
}

enum Row {
    Item {
        label: String,
        icon: String,
        action: Action,
    },
    Separator,
}

struct Menu {
    window: WindowId,
    catcher: WindowId,
    rows: Rc<Vec<Row>>,
    /// The cell under the pointer, for new items.
    cell: Option<(u32, u32)>,
}

const MENU_W: f32 = 260.0;
const SEPARATOR_H: f32 = 9.0;
const MENU_PAD: f32 = 6.0;

fn row_height(font_px: f32) -> f32 {
    (font_px * 1.4).round() + 10.0
}

/// The desktop folder's view, its selection and its context menu.
pub struct Icons {
    enabled: bool,
    dir: PathBuf,
    icon_size: u32,
    window: Option<WindowId>,
    entries: Arc<Vec<Entry>>,
    positions: Rc<BTreeMap<String, [u32; 2]>>,
    selected: Rc<HashSet<String>>,
    /// The keyboard's item: the last clicked or moved to.
    current: Option<String>,
    renaming: Option<(String, String)>,
    /// Whether the rename field has taken the keyboard, once per rename.
    grabbed: Rc<Cell<bool>>,
    /// A new item to rename inline once a scan shows it.
    rename_next: Option<String>,
    menu: Option<Menu>,
    scan_gen: u64,
    art: Rc<RefCell<Art>>,
    size: Rc<Cell<Size>>,
    /// Where positions are saved (`CAELUM_CONFIG`); `None` in tests.
    config_path: Option<PathBuf>,
    /// Whether the wallpaper is Deskloop (Configure Wallpaper opens its
    /// picker).
    deskloop: bool,
    font_px: f32,
    output: Option<String>,
}

impl Icons {
    pub fn new(config: &caelum_config::Config) -> Icons {
        let c = &config.desktop.icons;
        Icons {
            enabled: c.enabled,
            dir: caelum_config::paths::expand_tilde(&c.directory),
            icon_size: c.icon_size.max(16),
            window: None,
            entries: Arc::new(Vec::new()),
            positions: Rc::new(c.positions.clone()),
            selected: Rc::default(),
            current: None,
            renaming: None,
            grabbed: Rc::default(),
            rename_next: None,
            menu: None,
            scan_gen: 0,
            art: Rc::default(),
            size: Rc::default(),
            config_path: std::env::var_os("CAELUM_CONFIG").map(PathBuf::from),
            deskloop: matches!(
                config.desktop.wallpaper,
                caelum_config::Wallpaper::Deskloop { .. }
            ),
            font_px: pt_to_px(config.theme.font_size),
            output: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Starts watching the folder (on the current thread's wisp loop) and
    /// reads it.
    pub fn start(&mut self, cx: &mut Ctx<Msg>, watch: bool) {
        if !self.enabled {
            return;
        }
#[cfg(target_os = "wasi")]
        let _ = watch;
        #[cfg(not(target_os = "wasi"))]
        if watch {
            let proxy = cx.proxy();
            match watch::FolderWatch::new(self.dir.clone(), move || {
                proxy.send(Msg::Icons(IconsMsg::Changed))
            }) {
                Ok(w) => wisp::ext::add_loop_source(w),
                Err(e) => eprintln!("caelum-shell: not watching {}: {e}", self.dir.display()),
            }
        }
        self.scan(cx);
    }

    fn scan(&mut self, cx: &mut Ctx<Msg>) {
        self.scan_gen += 1;
        let generation = self.scan_gen;
        let dir = self.dir.clone();
        let size = self.icon_size;
        cx.spawn(move || {
            let db = mime::MimeDb::shared();
            let locale = crate::apps::Locale::from_env();
            let theme = crate::icons::theme();
            let entries = model::scan(&dir, &db, &locale, &|n| theme.find(n, size, 1).is_some());
            Msg::Icons(IconsMsg::Scanned(generation, Arc::new(entries)))
        });
    }

    /// Opens the layer on the first output once outputs are known.
    pub fn outputs(&mut self, cx: &mut Ctx<Msg>, outputs: &[OutputInfo]) {
        if !self.enabled || self.window.is_some() {
            return;
        }
        let Some(first) = outputs.first() else { return };
        let layer = LayerOptions::new(Layer::Bottom, Anchor::ALL)
            .keyboard(KeyboardMode::OnDemand)
            .namespace("caelum-desktop");
        let mut o = WindowOptions::new("caelum-desktop")
            .layer(layer)
            .transparent(true);
        o.output = Some(first.name.clone());
        self.output = o.output.clone();
        self.window = Some(cx.open_window(o));
    }

    /// The compositor closed one of our surfaces (its output went away).
    pub fn closed(&mut self, id: WindowId, cx: &mut Ctx<Msg>) {
        if self.window == Some(id) {
            self.window = None;
        }
        if self
            .menu
            .as_ref()
            .is_some_and(|m| m.window == id || m.catcher == id)
        {
            self.close_menu(cx);
        }
    }

    pub fn window(&self) -> Option<WindowId> {
        self.window
    }

    /// The output the layer is on.
    pub fn output(&self) -> Option<&str> {
        self.output.as_deref()
    }

    pub fn menu_window(&self) -> Option<WindowId> {
        self.menu.as_ref().map(|m| m.window)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn selected(&self) -> &HashSet<String> {
        &self.selected
    }

    pub fn positions(&self) -> &BTreeMap<String, [u32; 2]> {
        &self.positions
    }

    pub fn renaming(&self) -> Option<&(String, String)> {
        self.renaming.as_ref()
    }

    /// Images made for labels and icons since the last call (each is made
    /// once; a redraw makes none).
    pub fn take_images_made(&self) -> u32 {
        self.art.borrow().made.replace(0)
    }

    pub fn view(
        &self,
        window: WindowId,
        palette: &Palette,
        banner: Option<&str>,
        pointer: Option<PointerSink>,
    ) -> Option<Element<Msg>> {
        if Some(window) == self.window {
            let scene = Scene {
                entries: self.entries.clone(),
                positions: self.positions.clone(),
                selected: self.selected.clone(),
                icon_size: self.icon_size,
                font_px: self.font_px,
                highlight: color(palette.accent),
                banner: banner.map(str::to_owned),
                renaming: self.renaming.clone(),
                grabbed: self.grabbed.clone(),
            };
            return Some(
                Element::new(IconGrid::new(
                    Rc::new(scene),
                    self.art.clone(),
                    self.size.clone(),
                    pointer,
                ))
                .fill(),
            );
        }
        let m = self.menu.as_ref()?;
        if m.catcher == window {
            return Some(
                button("")
                    .ghost()
                    .on_press(Msg::Icons(IconsMsg::CloseMenu))
                    .fill(),
            );
        }
        (m.window == window).then(|| menu_view(&m.rows, palette))
    }

    pub fn on_key(&self, window: WindowId, key: &KeyEvent) -> Option<Msg> {
        if self.menu.as_ref().is_some_and(|m| m.window == window) && key.key == Key::Escape {
            return Some(Msg::Icons(IconsMsg::CloseMenu));
        }
        (Some(window) == self.window).then(|| Msg::Icons(IconsMsg::Key(key.clone())))
    }

    fn grid(&self) -> Option<Grid> {
        let s = self.size.get();
        (s.w > 0.0 && s.h > 0.0).then(|| Grid::new(self.icon_size, s.w as u32, s.h as u32))
    }

    /// Every item's cell (`None` when the grid is full or not laid out).
    fn cells(&self) -> Vec<Option<(u32, u32)>> {
        let Some(g) = self.grid() else {
            return vec![None; self.entries.len()];
        };
        let names: Vec<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
        grid::place(&g, &names, &self.positions)
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    fn select(&mut self, names: impl IntoIterator<Item = String>) {
        self.selected = Rc::new(names.into_iter().collect());
    }

    pub fn update(&mut self, m: IconsMsg, cx: &mut Ctx<Msg>) {
        match m {
            IconsMsg::Changed => self.scan(cx),
            IconsMsg::Scanned(generation, entries) if generation == self.scan_gen => {
                let present: HashSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
                if self.selected.iter().any(|n| !present.contains(n.as_str())) {
                    let keep: Vec<String> = self
                        .selected
                        .iter()
                        .filter(|n| present.contains(n.as_str()))
                        .cloned()
                        .collect();
                    self.select(keep);
                }
                self.current = self.current.take().filter(|c| present.contains(c.as_str()));
                if self
                    .renaming
                    .as_ref()
                    .is_some_and(|(n, _)| !present.contains(n.as_str()))
                {
                    self.renaming = None;
                }
                if let Some(n) = self.rename_next.take_if(|n| present.contains(n.as_str())) {
                    let label = entries
                        .iter()
                        .find(|e| e.name == n)
                        .map_or_else(|| n.clone(), |e| e.label.clone());
                    self.select([n.clone()]);
                    self.current = Some(n.clone());
                    self.renaming = Some((n, label));
                    self.grabbed = Rc::default();
                }
                self.entries = entries;
                crate::icons::prewarm(self.entries.iter().map(|e| e.icon.as_str()), self.icon_size);
            }
            IconsMsg::Scanned(..) => {}
            IconsMsg::Click { name, ctrl, shift } => self.click(name, ctrl, shift),
            IconsMsg::Open(name) => {
                self.select([name.clone()]);
                self.current = Some(name);
                self.open_selected(cx);
            }
            IconsMsg::Band(names, add) => {
                if add {
                    let mut all: HashSet<String> = (*self.selected).clone();
                    all.extend(names);
                    self.selected = Rc::new(all);
                } else {
                    self.select(names);
                }
            }
            IconsMsg::Drop(names, by) => self.drop_items(&names, by, cx),
            IconsMsg::Menu { at, name } => self.open_menu(at, name, cx),
            IconsMsg::Choose(a) => {
                let cell = self.menu.as_ref().and_then(|m| m.cell);
                self.close_menu(cx);
                self.act(a, cell, cx);
            }
            IconsMsg::CloseMenu => self.close_menu(cx),
            IconsMsg::Key(k) => self.key(&k, cx),
            IconsMsg::RenameText(t) => {
                if let Some(r) = &mut self.renaming {
                    r.1 = t;
                }
            }
            IconsMsg::RenameCommit => self.commit_rename(cx),
            IconsMsg::Done(Ok(Done::Renamed { from, to })) => {
                if from != to {
                    let mut p = (*self.positions).clone();
                    if let Some(cell) = p.remove(&from) {
                        p.insert(to.clone(), cell);
                        self.positions = Rc::new(p);
                        self.save(cx);
                    }
                    if self.selected.contains(&from) {
                        self.select([to.clone()]);
                    }
                    self.current = Some(to);
                }
            }
            IconsMsg::Done(Ok(Done::Created { name, cell })) => {
                if let Some(c) = cell {
                    let mut p = (*self.positions).clone();
                    p.insert(name.clone(), [c.0, c.1]);
                    self.positions = Rc::new(p);
                    self.save(cx);
                }
                self.rename_next = Some(name);
            }
            IconsMsg::Done(Ok(Done::Nothing)) => {}
            IconsMsg::Done(Err(e)) => eprintln!("caelum-shell: desktop: {e}"),
        }
    }

    fn click(&mut self, name: Option<String>, ctrl: bool, shift: bool) {
        let Some(name) = name else {
            if !ctrl && !shift {
                self.select([]);
            }
            return;
        };
        if ctrl {
            let mut s = (*self.selected).clone();
            if !s.remove(&name) {
                s.insert(name.clone());
            }
            self.selected = Rc::new(s);
        } else if shift && let Some(from) = self.current.clone() {
            // The items between the two in reading order (rows of cells).
            let cells = self.cells();
            let key = |n: &str| {
                self.entries
                    .iter()
                    .position(|e| e.name == n)
                    .and_then(|i| cells[i])
                    .map(|(c, r)| (r, c))
            };
            if let (Some(a), Some(b)) = (key(&from), key(&name)) {
                let (lo, hi) = (a.min(b), a.max(b));
                let names: Vec<String> = self
                    .entries
                    .iter()
                    .zip(&cells)
                    .filter(|(_, c)| c.is_some_and(|(c, r)| (r, c) >= lo && (r, c) <= hi))
                    .map(|(e, _)| e.name.clone())
                    .collect();
                self.select(names);
            }
            return;
        } else {
            self.select([name.clone()]);
        }
        self.current = Some(name);
    }

    fn selected_entries(&self) -> Vec<Entry> {
        self.entries
            .iter()
            .filter(|e| self.selected.contains(&e.name))
            .cloned()
            .collect()
    }

    fn run(cx: &mut Ctx<Msg>, f: impl FnOnce() -> Result<Done, String> + Send + 'static) {
        cx.spawn(move || Msg::Icons(IconsMsg::Done(f())));
    }

    fn open_selected(&mut self, cx: &mut Ctx<Msg>) {
        for e in self.selected_entries() {
            Self::run(cx, move || actions::open(&e).map(|()| Done::Nothing));
        }
    }

    fn trash_selected(&mut self, cx: &mut Ctx<Msg>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .into_iter()
            .map(|e| e.path)
            .collect();
        if paths.is_empty() {
            return;
        }
        Self::run(cx, move || {
            let bin = trash::trash_dir();
            for p in &paths {
                trash::trash(p, &bin).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            Ok(Done::Nothing)
        });
    }

    fn start_rename(&mut self) {
        let name = match (self.current.clone(), self.selected.len()) {
            (Some(c), _) if self.selected.contains(&c) => c,
            (_, 1) => self.selected.iter().next().cloned().unwrap_or_default(),
            _ => return,
        };
        if let Some(e) = self.entry(&name) {
            self.renaming = Some((name, e.label.clone()));
            self.grabbed = Rc::default();
        }
    }

    fn commit_rename(&mut self, cx: &mut Ctx<Msg>) {
        let Some((name, text)) = self.renaming.take() else {
            return;
        };
        let Some(e) = self.entry(&name).cloned() else {
            return;
        };
        if text.trim() == e.label {
            return;
        }
        Self::run(cx, move || {
            actions::rename(&e, &text).map(|to| Done::Renamed {
                from: e.name.clone(),
                to,
            })
        });
    }

    fn drop_items(&mut self, names: &[String], by: (i64, i64), cx: &mut Ctx<Msg>) {
        let Some(g) = self.grid() else { return };
        let cells = self.cells();
        let placed: Vec<(usize, (u32, u32))> = cells
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.map(|c| (i, c)))
            .collect();
        let only: Vec<(u32, u32)> = placed.iter().map(|&(_, c)| c).collect();
        let moving: Vec<usize> = placed
            .iter()
            .enumerate()
            .filter(|(_, (i, _))| names.contains(&self.entries[*i].name))
            .map(|(k, _)| k)
            .collect();
        if moving.is_empty() {
            return;
        }
        let targets = grid::drag_targets(&g, &only, &moving, by);
        // Plasma saves every item's cell once the user arranges them.
        let mut p: BTreeMap<String, [u32; 2]> = placed
            .iter()
            .map(|&(i, (c, r))| (self.entries[i].name.clone(), [c, r]))
            .collect();
        for (k, t) in moving.iter().zip(targets) {
            p.insert(self.entries[placed[*k].0].name.clone(), [t.0, t.1]);
        }
        self.positions = Rc::new(p);
        self.save(cx);
    }

    /// Writes the positions to the config file, on a thread (one at a time).
    fn save(&self, cx: &mut Ctx<Msg>) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        let positions = (*self.positions).clone();
        Self::run(cx, move || {
            static LOCK: Mutex<()> = Mutex::new(());
            let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            save::save_positions(&path, &positions)
                .map(|()| Done::Nothing)
                .map_err(|e| format!("{}: {e}", path.display()))
        });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Ctx<Msg>) {
        if self.renaming.is_some() {
            if k.key == Key::Escape {
                self.renaming = None;
            }
            return;
        }
        let cells = self.cells();
        let index = |n: &Option<String>| {
            n.as_ref()
                .and_then(|n| self.entries.iter().position(|e| &e.name == n))
        };
        let dir = match k.key {
            Key::Left => Some(Dir::Left),
            Key::Right => Some(Dir::Right),
            Key::Up => Some(Dir::Up),
            Key::Down => Some(Dir::Down),
            _ => None,
        };
        let reading: Vec<usize> = {
            let mut v: Vec<usize> = (0..self.entries.len())
                .filter(|&i| cells[i].is_some())
                .collect();
            v.sort_by_key(|&i| cells[i].map(|(c, r)| (r, c)));
            v
        };
        let target = match (k.key.clone(), dir) {
            (_, Some(d)) => match index(&self.current).and_then(|i| cells[i]) {
                Some(from) => {
                    let placed: Vec<(usize, (u32, u32))> = cells
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| c.map(|c| (i, c)))
                        .collect();
                    let only: Vec<(u32, u32)> = placed.iter().map(|&(_, c)| c).collect();
                    grid::neighbour(&only, from, d).map(|k| placed[k].0)
                }
                None => reading.first().copied(),
            },
            (Key::Home, _) => reading.first().copied(),
            (Key::End, _) => reading.last().copied(),
            (Key::Enter, _) => {
                self.open_selected(cx);
                return;
            }
            (Key::Delete, _) => {
                self.trash_selected(cx);
                return;
            }
            (Key::F(2), _) => {
                self.start_rename();
                return;
            }
            (Key::F(5), _) => {
                self.scan(cx);
                return;
            }
            (Key::Escape, _) => {
                self.select([]);
                return;
            }
            (Key::Char('a'), _) if k.mods.ctrl => {
                let all: Vec<String> = self.entries.iter().map(|e| e.name.clone()).collect();
                self.select(all);
                return;
            }
            (Key::Menu, _) | (Key::F(10), _) if k.key == Key::Menu || k.mods.shift => {
                let at = index(&self.current)
                    .and_then(|i| cells[i])
                    .zip(self.grid())
                    .map_or((0.0, 0.0), |((c, r), g)| {
                        let [x, y, w, h] = g.icon_rect((c, r));
                        (x + w / 2.0, y + h / 2.0)
                    });
                let name = self.current.clone().filter(|c| self.selected.contains(c));
                self.open_menu(at, name, cx);
                return;
            }
            (Key::Char(_), _) if !(k.mods.ctrl || k.mods.alt || k.mods.logo) => {
                if let Some(text) = k.text.clone().filter(|t| !t.trim().is_empty()) {
                    cx.proxy().send(Msg::Search(text));
                }
                return;
            }
            _ => None,
        };
        let Some(t) = target else { return };
        let name = self.entries[t].name.clone();
        if k.mods.shift {
            let mut s = (*self.selected).clone();
            s.insert(name.clone());
            self.selected = Rc::new(s);
        } else {
            self.select([name.clone()]);
        }
        self.current = Some(name);
    }

    fn open_menu(&mut self, at: (f32, f32), name: Option<String>, cx: &mut Ctx<Msg>) {
        self.close_menu(cx);
        self.renaming = None;
        if self.window.is_none() {
            return;
        }
        let target: Vec<String> = match &name {
            Some(n) if self.selected.contains(n) => {
                let mut v: Vec<String> = self.selected.iter().cloned().collect();
                v.sort();
                v
            }
            Some(n) => {
                self.select([n.clone()]);
                vec![n.clone()]
            }
            None => {
                self.select([]);
                Vec::new()
            }
        };
        if let Some(n) = name {
            self.current = Some(n);
        }
        let rows = self.menu_rows(&target);
        let h = menu_height(&rows, row_height(self.font_px));
        let size = self.size.get();
        let left = (at.0 as i32).min((size.w - MENU_W) as i32).max(0);
        let top = (at.1 as i32).min((size.h - h) as i32).max(0);
        let cell = self.grid().and_then(|g| g.cell_at(at.0, at.1));
        let catcher = cx.open_window(crate::popup::catcher_options(self.output.as_deref()));
        let layer = LayerOptions::new(Layer::Overlay, Anchor::TOP | Anchor::LEFT)
            .margin([top, 0, 0, left])
            .keyboard(KeyboardMode::Exclusive)
            .namespace("caelum-desktop-menu");
        let mut o = WindowOptions::new("caelum-desktop-menu")
            .size(MENU_W, h)
            .layer(layer)
            .transparent(true);
        o.output = self.output.clone();
        let window = cx.open_window(o);
        self.menu = Some(Menu {
            window,
            catcher,
            rows: Rc::new(rows),
            cell,
        });
    }

    fn close_menu(&mut self, cx: &mut Ctx<Msg>) {
        if let Some(m) = self.menu.take() {
            cx.close_window(m.window);
            cx.close_window(m.catcher);
        }
    }

    fn menu_rows(&self, target: &[String]) -> Vec<Row> {
        let item = |label: &str, icon: &str, action: Action| Row::Item {
            label: label.into(),
            icon: icon.into(),
            action,
        };
        if target.is_empty() {
            return vec![
                item("New Folder", "folder-new", Action::NewFolder),
                item("New Text File", "document-new", Action::NewFile),
                Row::Separator,
                item("Open Terminal Here", "utilities-terminal", Action::Terminal),
                item("Refresh", "view-refresh", Action::Refresh),
                Row::Separator,
                item(
                    "Configure Wallpaper…",
                    "preferences-desktop-wallpaper",
                    Action::Wallpaper,
                ),
            ];
        }
        let entries: Vec<&Entry> = target.iter().filter_map(|n| self.entry(n)).collect();
        let mut rows = vec![item("Open", "document-open", Action::Open)];
        // Open With: the applications for the items' type, when they share one.
        let mime = entries.first().map(|e| e.mime.clone()).unwrap_or_default();
        let files = entries
            .iter()
            .all(|e| matches!(e.open, model::Open::Uri(_)) && e.mime == mime);
        if files {
            for (id, name, icon) in actions::handlers(&mime, 6) {
                rows.push(item(
                    &format!("Open with {name}"),
                    &icon,
                    Action::OpenWith(id),
                ));
            }
        }
        rows.push(Row::Separator);
        if target.len() == 1 {
            rows.push(item("Rename…", "edit-rename", Action::Rename));
        }
        rows.push(item("Move to Trash", "user-trash", Action::Trash));
        rows.push(Row::Separator);
        rows.push(item(
            "Properties",
            "document-properties",
            Action::Properties,
        ));
        rows
    }

    /// Runs a menu choice on the selection; `cell` is where the menu was
    /// opened, for new items.
    fn act(&mut self, a: Action, cell: Option<(u32, u32)>, cx: &mut Ctx<Msg>) {
        let dir = self.dir.clone();
        match a {
            Action::Open => self.open_selected(cx),
            Action::OpenWith(id) => {
                let paths: Vec<PathBuf> = self
                    .selected_entries()
                    .into_iter()
                    .map(|e| e.path)
                    .collect();
                Self::run(cx, move || {
                    let idx = crate::apps::index();
                    let app = idx
                        .get(&id)
                        .ok_or_else(|| format!("{id} is not installed"))?;
                    actions::open_with(app, &paths).map(|()| Done::Nothing)
                });
            }
            Action::Rename => self.start_rename(),
            Action::Trash => self.trash_selected(cx),
            Action::Properties => {
                let paths: Vec<PathBuf> = self
                    .selected_entries()
                    .into_iter()
                    .map(|e| e.path)
                    .collect();
                Self::run(cx, move || {
                    actions::properties(&paths).map(|()| Done::Nothing)
                });
            }
            Action::NewFolder | Action::NewFile => {
                let folder = a == Action::NewFolder;
                let cells = self.cells();
                let cell = cell.filter(|c| !cells.contains(&Some(*c)));
                Self::run(cx, move || {
                    actions::create(&dir, folder).map(|name| Done::Created { name, cell })
                });
            }
            Action::Terminal => {
                Self::run(cx, move || actions::terminal(&dir).map(|()| Done::Nothing))
            }
            Action::Refresh => self.scan(cx),
            Action::Wallpaper => {
                let deskloop = self.deskloop;
                Self::run(cx, move || {
                    actions::configure_wallpaper(deskloop).map(|()| Done::Nothing)
                });
            }
        }
    }
}

fn menu_height(rows: &[Row], row_h: f32) -> f32 {
    let inner: f32 = rows
        .iter()
        .map(|r| {
            if matches!(r, Row::Separator) {
                SEPARATOR_H
            } else {
                row_h
            }
        })
        .sum();
    inner + 2.0 * MENU_PAD + 2.0
}

fn menu_view(rows: &[Row], palette: &Palette) -> Element<Msg> {
    let fg = color(palette.text);
    let font_px = pt_to_px(palette.font_size);
    let list: Vec<Element<Msg>> = rows
        .iter()
        .map(|r| match r {
            Row::Separator => Element::new(container(hdivider()).padding((4.0, 4.0)))
                .height(SEPARATOR_H)
                .fill_width(),
            Row::Item {
                label,
                icon,
                action,
            } => {
                let line = row![
                    crate::icons::view(icon, 16.0),
                    text(label.clone()).color(fg).no_wrap(),
                    spacer()
                ]
                .gap(10.0)
                .align(Align::Center)
                .width(MENU_W - 2.0 * MENU_PAD - 2.0 * 10.0);
                let b = button(line)
                    .ghost()
                    .padding((10.0, 0.0))
                    .radius(palette.corner_radius)
                    .on_press(Msg::Icons(IconsMsg::Choose(action.clone())));
                Element::new(b).height(row_height(font_px)).fill_width()
            }
        })
        .collect();
    Element::new(
        container(column(list).fill_width())
            .padding(MENU_PAD)
            .background(color(palette.window))
            .border(1.0, fg.with_alpha(0.15))
            .radius(palette.corner_radius)
            .clip(true),
    )
    .fill()
}
