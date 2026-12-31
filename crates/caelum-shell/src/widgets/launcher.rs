//! `launcher`: the application launcher (Kickoff): an icon that opens a
//! searchable menu of installed applications.
//!
//! The popup follows Kickoff's layout: the user and a search field on top;
//! a sidebar (Favourites, All Applications, the menu's categories, or on
//! the Places tab Computer, History and Frequently Used) beside the
//! content; the Applications/Places tabs and the leave buttons below.
//! Typing searches at once (the search field keeps the keyboard focus);
//! the arrows, Page Up/Down, Home/End, Tab and Enter navigate; Escape
//! clears the search, then closes. Right click (or the Menu key) offers
//! Add to/Remove from Favourites and the application's own actions.
//!
//! Costs: the applications, the menu and the
//! first view's icons are prepared on a thread at startup, so opening the
//! popup only builds the view; a keystroke runs KRunner's runners as ported
//! in [`runners`] (the applications among them, ~300 prepared entries),
//! asks KRunner's D-Bus runners and the calculator's libqalculate helper
//! off the UI thread, and builds the rows on
//! screen.
//!
//! Effects: applications start through [`crate::apps::launch`] on a worker
//! thread; session actions go to the compositor as `run_action` (lock,
//! suspend, hibernate). Log Out, Restart and Shut Down ask for Plasma's
//! single-choice prompt instead (`logout_confirm`, `reboot_confirm`,
//! `power_off_confirm`): the compositor sends the action back and the shell
//! shows the prompt, which counts down 30 seconds ([`crate::leave`]), as
//! Kickoff asks ksmserver's logout greeter. With
//! `CAELUM_LAUNCHER_DRY_RUN=1` they are printed instead (for testing in a
//! nested session). Favourites are written back to the config file named by
//! `CAELUM_CONFIG` (set by `caelum-shell`'s `main`), and launches counted in
//! `$XDG_STATE_HOME/caelum/launcher-usage.tsv`, only when that variable is
//! set, so tests never write the user's files.

mod menu;
mod overview;
mod places;
mod runners;
mod ui;
mod usage;

use crate::apps::{self, AppIndex, DesktopEntry, Launch};
use crate::icons;
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx, WidgetProxy};
use caelum_config::{Action, Theme as Palette};
use caelum_ipc::{Event, Request};
use places::Place;
use serde::Deserialize;
use std::any::Any;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use ui::{Nav, OnRightClick, RowList, SearchField};
use wisp::prelude::*;
use wisp::ui::widgets::Align;

#[derive(Deserialize)]
#[serde(default)]
struct Options {
    /// The panel icon.
    icon: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            icon: "start-here-kde-symbolic".into(),
        }
    }
}

const SIDEBAR_W: f32 = 196.0;
/// The sidebar without its names, for a launcher too narrow for them.
const SIDEBAR_ICONS_W: f32 = 44.0;
const ROW_H: f32 = 46.0;
/// Each further line of a multiline match's text.
const LINE_H: f32 = 18.0;
const SIDE_ROW_H: f32 = 34.0;
const CELL: (f32, f32) = (104.0, 96.0);
const HEADER_H: f32 = 40.0;
const FOOTER_H: f32 = 40.0;
const ICON_LIST: f32 = 32.0;
const ICON_GRID: f32 = 48.0;
const ICON_SMALL: f32 = 22.0;
const MENU_W: f32 = 260.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Apps,
    Places,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Favorites,
    All,
    Category(usize),
    Computer,
    History,
    Frequent,
}

/// A leave or session action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Power {
    Lock,
    LogOut,
    Sleep,
    Hibernate,
    Restart,
    ShutDown,
}

impl Power {
    fn label(self) -> &'static str {
        match self {
            Power::Lock => "Lock Screen",
            Power::LogOut => "Log Out",
            Power::Sleep => "Sleep",
            Power::Hibernate => "Hibernate",
            Power::Restart => "Restart",
            Power::ShutDown => "Shut Down",
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Power::Lock => "system-lock-screen",
            Power::LogOut => "system-log-out",
            Power::Sleep => "system-suspend",
            Power::Hibernate => "system-suspend-hibernate",
            Power::Restart => "system-reboot",
            Power::ShutDown => "system-shutdown",
        }
    }
    /// What the compositor is asked to do. Log Out, Restart and Shut Down
    /// ask for the prompt that confirms them.
    fn request(self) -> Request {
        let action = match self {
            Power::LogOut => Action::LogoutConfirm,
            Power::Lock => Action::Lock,
            Power::Sleep => Action::Suspend,
            Power::Hibernate => Action::Hibernate,
            Power::Restart => Action::RebootConfirm,
            Power::ShutDown => Action::PowerOffConfirm,
        };
        Request::RunAction { action }
    }
}

/// What logind allows (`Can*` = "yes" or "challenge").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Caps {
    sleep: bool,
    hibernate: bool,
    restart: bool,
    shut_down: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            sleep: true,
            hibernate: false,
            restart: true,
            shut_down: true,
        }
    }
}

#[cfg(target_os = "wasi")]
fn query_caps() -> Caps {
    Caps { sleep: true, hibernate: false, restart: true, shut_down: true }
}

#[cfg(not(target_os = "wasi"))]
fn query_caps() -> Caps {
    let ask = async {
        // The shell's one system connection (src/bus.rs), kept for later use.
        let c = crate::bus::connection(crate::bus::Bus::System).await?;
        let mut out = Vec::new();
        for m in ["CanSuspend", "CanHibernate", "CanReboot", "CanPowerOff"] {
            let r = c
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    m,
                    &(),
                )
                .await?;
            let v: String = r.body().deserialize()?;
            out.push(v == "yes" || v == "challenge");
        }
        Ok::<_, zbus::Error>(Caps {
            sleep: out[0],
            hibernate: out[1],
            restart: out[2],
            shut_down: out[3],
        })
    };
    async_io::block_on(ask).unwrap_or_default()
}

/// The session's user: the passwd full name and an avatar.
#[derive(Clone, Default)]
struct User {
    name: String,
    avatar: Option<Image>,
}

fn user() -> User {
    #[cfg(target_os = "wasi")]
    let uid = 1000;
    // SAFETY: getuid has no preconditions and cannot fail.
    #[cfg(not(target_os = "wasi"))]
    let uid = unsafe { libc::getuid() };
    let login = std::env::var("USER").unwrap_or_default();
    let full = std::fs::read_to_string("/etc/passwd").ok().and_then(|t| {
        t.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() > 4 && f[2].parse::<u32>().ok() == Some(uid))
                .then(|| f[4].split(',').next().unwrap_or("").to_owned())
        })
    });
    let home = std::env::var("HOME").unwrap_or_default();
    let avatar = [
        format!("{home}/.face.icon"),
        format!("{home}/.face"),
        format!("/var/lib/AccountsService/icons/{login}"),
    ]
    .iter()
    .find_map(|p| icons::rasterize(std::path::Path::new(p), 32, None));
    User {
        name: full.filter(|n| !n.is_empty()).unwrap_or(login),
        avatar,
    }
}

/// Everything the popup shows that comes from files, built off the UI
/// thread.
struct Data {
    /// Shown applications sorted by name, then favourites the menu hides
    /// (`NoDisplay`), which only the Favourites view lists.
    apps: Vec<Arc<DesktopEntry>>,
    shown: usize,
    by_id: HashMap<String, usize>,
    /// The KRunner runners' prepared state (search).
    engine: runners::Engine,
    categories: Vec<menu::Category>,
    /// Each category's rows: (index into `apps`, separator above).
    category_rows: Vec<Vec<(usize, bool)>>,
    user: User,
    caps: Caps,
}

fn build_data(index: &AppIndex, favorites: &[String], first: bool) -> Data {
    let mut apps: Vec<Arc<DesktopEntry>> = index.shown().cloned().collect();
    apps.sort_by_cached_key(|e| e.name.to_lowercase());
    let shown = apps.len();
    for f in favorites {
        if !index.is_shown(f)
            && let Some(e) = index.get(f)
        {
            apps.push(e.clone());
        }
    }
    let by_id: HashMap<String, usize> = apps
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id.clone(), i))
        .collect();
    let engine = runners::Engine::new(&index.shown().cloned().collect::<Vec<_>>());
    let categories = menu::load(index);
    let category_rows = categories
        .iter()
        .map(|c| {
            let mut rows = Vec::new();
            let mut sep = false;
            for item in &c.items {
                match item {
                    menu::Item::Separator => sep = !rows.is_empty(),
                    menu::Item::App(id) => {
                        if let Some(&i) = by_id.get(id) {
                            rows.push((i, sep));
                            sep = false;
                        }
                    }
                }
            }
            rows
        })
        .collect();
    let (user, caps) = if first {
        (user(), query_caps())
    } else {
        (User::default(), Caps::default())
    };
    Data {
        apps,
        shown,
        by_id,
        engine,
        categories,
        category_rows,
        user,
        caps,
    }
}

/// The icons the popup's first view needs, so opening it finds them cached.
fn prewarm(d: &Data, favorites: &[String]) {
    icons::prewarm(
        favorites
            .iter()
            .filter_map(|f| d.by_id.get(f))
            .map(|&i| d.apps[i].icon.as_str()),
        ICON_GRID as u32,
    );
    let side = [
        "favorites",
        "applications-all",
        "computer",
        "view-history",
        "document-open-recent",
        "user-identity",
        "overflow-menu",
    ];
    icons::prewarm(
        side.into_iter()
            .chain(d.categories.iter().map(|c| c.icon.as_str())),
        ICON_SMALL as u32,
    );
    let power = [
        Power::Sleep,
        Power::Restart,
        Power::ShutDown,
        Power::Lock,
        Power::LogOut,
        Power::Hibernate,
    ];
    icons::prewarm(power.iter().map(|p| p.icon()), ICON_SMALL as u32);
    icons::prewarm(["user-identity"], 32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    App(usize),
    /// Index into the launcher's `row_places`.
    Place(usize),
    /// A search result: index into the launcher's `row_matches`.
    Match(usize),
    /// The section header of the category that starts at this match.
    Header(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowItem {
    row: Row,
    sep: bool,
}

/// Search results as rows: a header row where a category starts, then
/// its matches (`FullRepresentation.qml`'s `section.property: "group"`).
fn result_rows(matches: &[runners::Match]) -> Vec<RowItem> {
    let mut rows = Vec::with_capacity(matches.len() + 4);
    let mut last: Option<&str> = None;
    for (i, m) in matches.iter().enumerate() {
        if last != Some(m.category()) {
            last = Some(m.category());
            rows.push(RowItem {
                row: Row::Header(i),
                sep: false,
            });
        }
        rows.push(RowItem {
            row: Row::Match(i),
            sep: false,
        });
    }
    rows
}

/// What a right click or the Menu key opened.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContextMenu {
    id: String,
    selected: usize,
    /// A search result's runner actions (index into `row_matches`)
    /// instead of an application's menu.
    of: Option<usize>,
}

/// Something the launcher does outside the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Effect {
    Launch {
        id: String,
        action: Option<String>,
    },
    Open(String),
    Session(Power),
    /// A search result's action other than the above.
    Runner(runners::Run),
}

enum Message {
    Toggle,
    Loaded(Arc<Data>),
    IndexChanged,
    Query(String),
    Nav(Nav),
    Tab(Tab),
    Section(Section),
    Activate(usize),
    Context(String),
    /// Right click on a search result with runner actions.
    MatchMenu(usize),
    ContextPick(usize),
    Power(Power),
    SessionMenu,
    Cancel,
    PlacesLoaded(Vec<Place>, Vec<Place>),
    Done(Result<(), String>),
    /// An off-thread runner's matches (D-Bus, calculator) for query `.0`.
    Remote(u64, Vec<runners::Match>),
    /// Every off-thread runner answered query number `.0`.
    RemoteDone(u64),
    /// Kickoff's 750 ms wait for Enter on query number `.0` ran out.
    LaunchTimer(u64),
    /// An off-thread runner's matches for the overview's query `.0`.
    OverviewRemote(u64, Vec<runners::Match>),
    /// Every off-thread runner answered the overview's query `.0`.
    OverviewDone(u64),
}

fn wrap(slot: usize, m: Message) -> Msg {
    Msg::Widget(slot, Arc::new(m))
}

fn dry_run() -> bool {
    std::env::var_os("CAELUM_LAUNCHER_DRY_RUN").is_some_and(|v| v != "0")
}

/// The config file favourites are written to; `None` in tests.
fn config_path() -> Option<std::path::PathBuf> {
    std::env::var_os("CAELUM_CONFIG").map(Into::into)
}

/// Writes `launcher.favorites` into the TOML file at `path`, keeping the
/// rest of the file as it is.
fn save_favorites(path: &std::path::Path, favorites: &[String]) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut list = toml_edit::Array::new();
    for f in favorites {
        list.push(f.as_str());
    }
    if !doc.contains_table("launcher") {
        doc["launcher"] = toml_edit::table();
    }
    doc["launcher"]["favorites"] = toml_edit::value(list);
    caelum_config::Config::write_text(path, &doc.to_string()).map_err(|e| e.to_string())
}

pub struct Launcher {
    icon: String,
    panel_icon: Option<Image>,
    size: (f32, f32),
    favorites: Vec<String>,
    palette: Palette,
    /// Filled by the startup thread.
    ready: Arc<OnceLock<Arc<Data>>>,
    data: Option<Arc<Data>>,
    waiting: bool,
    usage: usage::Usage,
    /// Set once the launcher has a proxy for the icon and app watchers.
    proxy: Arc<Mutex<Option<WidgetProxy>>>,
    open: bool,
    stale: Arc<AtomicBool>,
    hooked: bool,
    // The popup's state.
    tab: Tab,
    section: Section,
    query: String,
    rows: Arc<Vec<RowItem>>,
    row_places: Arc<Vec<Place>>,
    row_matches: Arc<Vec<runners::Match>>,
    places: Vec<Place>,
    recent: Vec<Place>,
    selected: Option<usize>,
    /// Bumped when the rows change (scroll to the top) and when the
    /// keyboard moves the selection (scroll it into view).
    epoch: u64,
    reveal: u64,
    context: Option<ContextMenu>,
    session_menu: Option<usize>,
    /// The search: which query (late answers to older ones are dropped),
    /// the off-thread runners' matches so far, whether some are still to
    /// answer, whether Enter waits for them, and whether the keyboard
    /// moved the selection since the query changed.
    query_gen: u64,
    /// The search was just given text from outside the popup.
    given: Rc<Cell<bool>>,
    remote: Vec<runners::Match>,
    querying: bool,
    launch_wait: bool,
    moved: bool,
    /// The clipboard's last text, for KRunner's "run command on clipboard
    /// contents" (`Action::SearchClipboard`).
    clipboard: String,
}

#[cfg(test)]
thread_local! {
    /// What the launcher did in this test thread.
    static EFFECTS: std::cell::RefCell<Vec<Effect>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let options: Options = cx.options();
    let palette = cx.config.theme.clone();
    let favorites = cx.config.launcher.favorites.clone();
    let ready = Arc::new(OnceLock::new());
    let (proxy, stale): (Arc<Mutex<Option<WidgetProxy>>>, _) =
        (Arc::default(), Arc::new(AtomicBool::new(false)));
    {
        let (ready, favorites, proxy, stale) = (
            ready.clone(),
            favorites.clone(),
            proxy.clone(),
            stale.clone(),
        );
        crate::thread::Builder::new()
            .name("caelum-launcher".into())
            .spawn(move || {
                let index = apps::index();
                let data = build_data(&index, &favorites, true);
                prewarm(&data, &favorites);
                let _ = ready.set(Arc::new(data));
                // Watch for installed and removed applications from now on.
                apps::subscribe(move |_| {
                    match proxy.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        Some(p) => p.send(Message::IndexChanged),
                        None => stale.store(true, Ordering::Relaxed),
                    }
                });
            })
            .ok();
    }
    let thickness = cx
        .config
        .panels
        .iter()
        .find(|p| p.widgets.iter().any(|w| std::ptr::eq(w, cx.widget)))
        .map_or(46, |p| p.thickness);
    let px = panel_icon_px(thickness as f32);
    Box::new(Launcher {
        panel_icon: icons::load(&options.icon, px as u32),
        icon: options.icon,
        size: (
            cx.config.launcher.width as f32,
            cx.config.launcher.height as f32,
        ),
        favorites,
        palette,
        ready,
        data: None,
        waiting: false,
        usage: usage::Usage::load(config_path().map(|_| usage::Usage::default_path())),
        proxy,
        open: false,
        stale,
        hooked: false,
        tab: Tab::Apps,
        section: Section::Favorites,
        query: String::new(),
        rows: Arc::default(),
        row_places: Arc::default(),
        row_matches: Arc::default(),
        places: Vec::new(),
        recent: Vec::new(),
        selected: None,
        epoch: 0,
        reveal: 0,
        context: None,
        session_menu: None,
        query_gen: 0,
        given: Rc::default(),
        remote: Vec::new(),
        querying: false,
        launch_wait: false,
        moved: false,
        clipboard: String::new(),
    })
}

fn panel_icon_px(thickness: f32) -> f32 {
    (thickness - 14.0).clamp(16.0, 64.0)
}

impl Launcher {
    /// Hooks the app watcher to this widget, the first time it has a
    /// context.
    fn hook(&mut self, cx: &mut WidgetCx) {
        if self.hooked {
            return;
        }
        self.hooked = true;
        *self.proxy.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.proxy());
        if self.stale.swap(false, Ordering::Relaxed) {
            self.reload(cx);
        }
    }

    fn reload(&mut self, cx: &mut WidgetCx) {
        let favorites = self.favorites.clone();
        let old = self.data.clone();
        cx.spawn(move || {
            let mut d = build_data(&apps::index(), &favorites, false);
            if let Some(o) = old {
                d.user = o.user.clone();
                d.caps = o.caps;
            }
            Message::Loaded(Arc::new(d))
        });
    }

    fn ensure_data(&mut self, cx: &mut WidgetCx) {
        if self.data.is_some() || self.waiting {
            return;
        }
        if let Some(d) = self.ready.get() {
            self.data = Some(d.clone());
        } else {
            self.waiting = true;
            let ready = self.ready.clone();
            cx.spawn(move || Message::Loaded(ready.wait().clone()));
        }
    }

    fn toggle(&mut self, cx: &mut WidgetCx) {
        if !self.open {
            self.ensure_data(cx);
            self.tab = Tab::Apps;
            self.section = Section::Favorites;
            self.query.clear();
            self.context = None;
            self.session_menu = None;
            self.refresh_rows();
            self.open = true;
            // Bookmarks, places and profiles may have changed since the
            // last open: re-read them off the UI thread.
            if let Some(d) = self.data.clone()
                && !cfg!(test)
            {
                let _ = crate::thread::Builder::new()
                    .name("caelum-launcher-refresh".into())
                    .spawn(move || d.engine.refresh());
            }
        }
        cx.toggle_popup();
    }

    /// Recomputes the content rows after the query, section or data changed.
    fn refresh_rows(&mut self) {
        self.epoch += 1;
        let mut places = Vec::new();
        let mut matches = Vec::new();
        let rows: Vec<RowItem> = match &self.data {
            None => Vec::new(),
            Some(d) if !self.query.trim().is_empty() => {
                let q = self.query.trim();
                let env = runners::Env {
                    can_sleep: d.caps.sleep,
                    can_hibernate: d.caps.hibernate,
                    can_restart: d.caps.restart,
                    can_shut_down: d.caps.shut_down,
                };
                let mut all = d.engine.native(q, &env);
                all.extend(self.remote.iter().cloned());
                matches = runners::results(all);
                // Web shortcuts' default search, once every runner has
                // answered with nothing.
                if matches.is_empty() && !self.querying {
                    matches.extend(d.engine.fallback(q));
                }
                result_rows(&matches)
            }
            Some(d) => match self.section {
                Section::Favorites => self
                    .favorites
                    .iter()
                    .filter_map(|f| d.by_id.get(f))
                    .map(|&i| RowItem {
                        row: Row::App(i),
                        sep: false,
                    })
                    .collect(),
                Section::All => (0..d.shown)
                    .map(|i| RowItem {
                        row: Row::App(i),
                        sep: false,
                    })
                    .collect(),
                Section::Category(c) => d.category_rows.get(c).map_or_else(Vec::new, |r| {
                    r.iter()
                        .map(|&(i, sep)| RowItem {
                            row: Row::App(i),
                            sep,
                        })
                        .collect()
                }),
                Section::Computer | Section::History => {
                    places = if self.section == Section::Computer {
                        self.places.clone()
                    } else {
                        self.recent.clone()
                    };
                    (0..places.len())
                        .map(|i| RowItem {
                            row: Row::Place(i),
                            sep: false,
                        })
                        .collect()
                }
                Section::Frequent => {
                    let mut rows = Vec::new();
                    for key in self.usage.frequent().into_iter().take(30) {
                        if let Some(&i) = d.by_id.get(key) {
                            rows.push(RowItem {
                                row: Row::App(i),
                                sep: false,
                            });
                        } else if key.contains(':') {
                            let title = self
                                .places
                                .iter()
                                .chain(&self.recent)
                                .find(|p| p.url == key)
                                .map_or_else(
                                    || {
                                        std::path::Path::new(key)
                                            .file_name()
                                            .map_or(key.to_owned(), |n| {
                                                n.to_string_lossy().into_owned()
                                            })
                                    },
                                    |p| p.title.clone(),
                                );
                            let icon = self
                                .places
                                .iter()
                                .chain(&self.recent)
                                .find(|p| p.url == key)
                                .map_or("folder".to_owned(), |p| p.icon.clone());
                            rows.push(RowItem {
                                row: Row::Place(places.len()),
                                sep: false,
                            });
                            places.push(Place {
                                title,
                                icon,
                                url: key.to_owned(),
                            });
                        }
                    }
                    rows
                }
            },
        };
        self.selected = rows.iter().position(|r| !matches!(r.row, Row::Header(_)));
        self.rows = Arc::new(rows);
        self.row_places = Arc::new(places);
        self.row_matches = Arc::new(matches);
    }

    fn sections(&self) -> Vec<(Section, String, String)> {
        match self.tab {
            Tab::Apps => {
                let mut v = vec![
                    (
                        Section::Favorites,
                        "Favourites".to_owned(),
                        "favorites".to_owned(),
                    ),
                    (
                        Section::All,
                        "All Applications".to_owned(),
                        "applications-all".to_owned(),
                    ),
                ];
                if let Some(d) = &self.data {
                    v.extend(
                        d.categories
                            .iter()
                            .enumerate()
                            .map(|(i, c)| (Section::Category(i), c.name.clone(), c.icon.clone())),
                    );
                }
                v
            }
            Tab::Places => vec![
                (
                    Section::Computer,
                    "Computer".to_owned(),
                    "computer".to_owned(),
                ),
                (
                    Section::History,
                    "History".to_owned(),
                    "view-history".to_owned(),
                ),
                (
                    Section::Frequent,
                    "Frequently Used".to_owned(),
                    "document-open-recent".to_owned(),
                ),
            ],
        }
    }

    fn set_section(&mut self, s: Section) {
        self.section = s;
        self.refresh_rows();
    }

    fn set_tab(&mut self, t: Tab, cx: &mut WidgetCx) {
        self.tab = t;
        self.query.clear();
        match t {
            Tab::Apps => self.set_section(Section::Favorites),
            Tab::Places => {
                cx.spawn(|| Message::PlacesLoaded(places::load_places(), places::load_recent(50)));
                self.set_section(Section::Computer);
            }
        }
    }

    /// Too narrow for the sidebar's names, as on a phone.
    fn narrow(&self) -> bool {
        self.size.0 < 520.0
    }

    fn sidebar_width(&self) -> f32 {
        if self.narrow() {
            SIDEBAR_ICONS_W
        } else {
            SIDEBAR_W
        }
    }

    /// The content list's width: the popup inside its padding, less the
    /// sidebar unless a search shows.
    fn list_width(&self) -> f32 {
        let w = self.size.0 - 16.0;
        if self.query.trim().is_empty() {
            w - self.sidebar_width() - 8.0
        } else {
            w
        }
    }

    fn grid(&self) -> bool {
        self.section == Section::Favorites && self.query.trim().is_empty()
    }

    fn grid_cols(&self) -> usize {
        (((self.size.0 - 16.0 - self.sidebar_width() - 8.0) / CELL.0).floor() as usize).max(1)
    }

    fn move_selection(&mut self, delta: isize) {
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        let cur = self.selected.map_or(-1, |s| s as isize);
        let next = if cur < 0 {
            0
        } else {
            (cur + delta).clamp(0, n as isize - 1)
        };
        // Section headers are not selectable: go on past them, or back.
        let header = |i: isize| matches!(self.rows[i as usize].row, Row::Header(_));
        let dir = if delta < 0 { -1 } else { 1 };
        let found = [dir, -dir].into_iter().find_map(|d| {
            let mut i = next;
            while (0..n as isize).contains(&i) {
                if !header(i) {
                    return Some(i);
                }
                i += d;
            }
            None
        });
        let Some(next) = found else { return };
        self.selected = Some(next as usize);
        self.reveal += 1;
        self.moved = true;
    }

    /// A new search text: the native runners answer now, the D-Bus
    /// runners and the calculator as they reply (`Message::Remote`).
    fn set_query(&mut self, q: String, cx: &mut WidgetCx) {
        self.query = q;
        self.forget_query();
        let q = self.query.trim().to_owned();
        if let Some(d) = self.data.as_ref().filter(|_| !q.is_empty()) {
            let g = self.query_gen;
            let (p1, p2) = (cx.proxy(), cx.proxy());
            self.querying = d.engine.query(
                &q,
                move |m| p1.send(Message::Remote(g, m)),
                move || p2.send(Message::RemoteDone(g)),
            );
        }
        self.refresh_rows();
    }

    /// Drops what the D-Bus runners said about the previous text.
    fn forget_query(&mut self) {
        self.query_gen += 1;
        self.remote.clear();
        self.querying = false;
        self.launch_wait = false;
        self.moved = false;
    }

    /// Re-merges after D-Bus matches arrived, keeping a selection the
    /// keyboard made.
    fn show_remote(&mut self, cx: &mut WidgetCx) {
        let key = |m: &runners::Match| (m.info.rank, m.id.clone(), m.text.clone());
        let kept = self
            .moved
            .then(|| self.selected.and_then(|s| self.rows.get(s).copied()))
            .flatten()
            .and_then(|r| match r.row {
                Row::Match(i) => self.row_matches.get(i).map(key),
                _ => None,
            });
        self.refresh_rows();
        if let Some(k) = kept
            && let Some(at) = self
                .rows
                .iter()
                .position(|r| matches!(r.row, Row::Match(i) if self.row_matches.get(i).map(key) == Some(k.clone())))
        {
            self.selected = Some(at);
            self.reveal += 1;
        }
        // Kickoff's `onCurrentItemChanged`: a waiting Enter goes as soon as
        // the current item's text contains the query.
        if self.launch_wait && self.current_has_query() {
            self.launch_now(cx);
        }
    }

    fn current_has_query(&self) -> bool {
        let q = self.query.trim().to_lowercase();
        match self.selected.and_then(|s| self.rows.get(s)).map(|r| r.row) {
            Some(Row::Match(i)) => self
                .row_matches
                .get(i)
                .is_some_and(|m| m.text.to_lowercase().contains(&q)),
            Some(Row::App(i)) => self
                .data
                .as_ref()
                .is_some_and(|d| d.apps[i].name.to_lowercase().contains(&q)),
            _ => false,
        }
    }

    /// Enter (KickoffListView's `Key_Return`): while D-Bus runners are
    /// still answering and the current item does not contain the query,
    /// wait for them, at most 750 ms.
    fn enter(&mut self, cx: &mut WidgetCx) {
        if self.launch_wait
            || !self.querying
            || self.query.trim().is_empty()
            || self.current_has_query()
        {
            self.launch_now(cx);
        } else {
            self.launch_wait = true;
            cx.after(
                std::time::Duration::from_millis(750),
                Message::LaunchTimer(self.query_gen),
            );
        }
    }

    fn launch_now(&mut self, cx: &mut WidgetCx) {
        self.launch_wait = false;
        if let Some(i) = self.selected {
            self.activate(i, cx);
        }
    }

    fn cycle_section(&mut self, forward: bool) {
        let s = self.sections();
        let i = s.iter().position(|x| x.0 == self.section).unwrap_or(0);
        let n = s.len();
        let j = if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        };
        self.query.clear();
        self.set_section(s[j].0);
    }

    fn nav(&mut self, n: Nav, cx: &mut WidgetCx) {
        if let Some(m) = self.context.clone() {
            let last = self.context_items(&m.id).len().saturating_sub(1);
            let moved = |sel: usize| {
                Some(ContextMenu {
                    selected: sel,
                    ..m.clone()
                })
            };
            match n {
                Nav::Up => self.context = moved(m.selected.saturating_sub(1)),
                Nav::Down => self.context = moved((m.selected + 1).min(last)),
                Nav::Enter => self.pick_context(m.selected, cx),
                Nav::Escape | Nav::Menu => self.context = None,
                _ => {}
            }
            return;
        }
        if let Some(sel) = self.session_menu {
            let items = self.session_items();
            match n {
                Nav::Up => self.session_menu = Some(sel.saturating_sub(1)),
                Nav::Down => self.session_menu = Some((sel + 1).min(items.len().saturating_sub(1))),
                Nav::Enter => {
                    self.session_menu = None;
                    if let Some(&p) = items.get(sel) {
                        self.session(p, cx);
                    }
                }
                _ => self.session_menu = None,
            }
            return;
        }
        let cols = if self.grid() {
            self.grid_cols() as isize
        } else {
            1
        };
        let page = ((self.size.1 - HEADER_H - FOOTER_H - 40.0) / ROW_H)
            .floor()
            .max(1.0) as isize;
        match n {
            Nav::Up => self.move_selection(-cols),
            Nav::Down => self.move_selection(cols),
            Nav::Left if self.grid() => self.move_selection(-1),
            Nav::Right if self.grid() => self.move_selection(1),
            Nav::Left => self.cycle_section(false),
            Nav::Right => self.cycle_section(true),
            Nav::PageUp => self.move_selection(-page * cols),
            Nav::PageDown => self.move_selection(page * cols),
            Nav::Home => self.move_selection(-(self.rows.len() as isize)),
            Nav::End => self.move_selection(self.rows.len() as isize),
            Nav::Tab => self.cycle_section(true),
            Nav::BackTab => self.cycle_section(false),
            Nav::Enter => self.enter(cx),
            Nav::Escape => {
                if self.query.is_empty() {
                    cx.close_popup();
                } else {
                    self.query.clear();
                    self.forget_query();
                    self.refresh_rows();
                }
            }
            Nav::Menu => {
                if let Some(RowItem {
                    row: Row::App(i), ..
                }) = self.selected.and_then(|s| self.rows.get(s).copied())
                    && let Some(d) = &self.data
                {
                    self.context = Some(ContextMenu {
                        id: d.apps[i].id.clone(),
                        selected: 0,
                        of: None,
                    });
                } else if let Some(RowItem {
                    row: Row::Match(i), ..
                }) = self.selected.and_then(|s| self.rows.get(s).copied())
                {
                    self.match_menu(i);
                }
            }
        }
    }

    /// Opens a search result's menu: the application menu for an
    /// application, else its runner actions (if any).
    fn match_menu(&mut self, i: usize) {
        let Some(m) = self.row_matches.get(i) else {
            return;
        };
        self.context = if let Some(id) = &m.app {
            Some(ContextMenu {
                id: id.clone(),
                selected: 0,
                of: None,
            })
        } else if !m.actions.is_empty() {
            Some(ContextMenu {
                id: String::new(),
                selected: 0,
                of: Some(i),
            })
        } else {
            None
        };
    }

    fn activate(&mut self, row: usize, cx: &mut WidgetCx) {
        let Some(item) = self.rows.get(row).copied() else {
            return;
        };
        match item.row {
            Row::App(i) => {
                let Some(id) = self.data.as_ref().map(|d| d.apps[i].id.clone()) else {
                    return;
                };
                self.effect(Effect::Launch { id, action: None }, cx);
            }
            Row::Place(p) => {
                let Some(url) = self.row_places.get(p).map(|p| p.url.clone()) else {
                    return;
                };
                self.effect(Effect::Open(url), cx);
            }
            Row::Match(i) => {
                let Some(run) = self.row_matches.get(i).map(|m| m.run.clone()) else {
                    return;
                };
                self.run(run, cx);
            }
            Row::Header(_) => {}
        }
    }

    /// Carries out a search result's action.
    fn run(&mut self, run: runners::Run, cx: &mut WidgetCx) {
        use runners::Run;
        match run {
            Run::App { id, action } => self.effect(Effect::Launch { id, action }, cx),
            Run::Open(url) => self.effect(Effect::Open(url), cx),
            Run::Session(p) => self.session(p, cx),
            // KRunner's query-string update: the popup stays open.
            Run::Query(q) => self.set_query(q, cx),
            Run::Copy(t) => {
                cx.set_clipboard(t.clone());
                self.effect(Effect::Runner(Run::Copy(t)), cx);
            }
            Run::CopyNotify { ref text, .. } => {
                cx.set_clipboard(text.clone());
                self.effect(Effect::Runner(run), cx);
            }
            other => self.effect(Effect::Runner(other), cx),
        }
    }

    /// Records the launch and carries it out (or prints it in a dry run).
    fn effect(&mut self, e: Effect, cx: &mut WidgetCx) {
        // `apps::launch` shows the application starting.
        if let Effect::Launch { id: key, .. } | Effect::Open(key) = &e {
            self.usage.record(key, usage::now_secs());
            if config_path().is_some() {
                self.usage.save();
            }
        }
        if !matches!(e, Effect::Session(_)) {
            cx.close_popup();
        }
        // Unit tests record effects (session requests still reach the
        // outbox, which has no compositor behind it); a dry run prints them.
        if cfg!(test) || dry_run() {
            if cfg!(test) {
                if let Effect::Session(p) = &e {
                    cx.request(p.request());
                }
            } else {
                eprintln!("caelum-shell: launcher (dry run): {e:?}");
            }
            #[cfg(test)]
            EFFECTS.with(|v| v.borrow_mut().push(e));
            return;
        }
        match e {
            Effect::Launch { id, action } => {
                let Some(entry) = self
                    .data
                    .as_ref()
                    .and_then(|d| d.by_id.get(&id).map(|&i| d.apps[i].clone()))
                else {
                    return;
                };
                cx.spawn(move || {
                    let l = Launch {
                        action: action.as_deref(),
                        ..Launch::default()
                    };
                    Message::Done(
                        apps::launch(&entry, &l).map_err(|err| format!("{}: {err}", entry.id)),
                    )
                });
            }
            Effect::Open(url) => cx.spawn(move || {
                Message::Done(apps::open_uri(&url).map_err(|err| format!("{url}: {err}")))
            }),
            Effect::Session(p) => cx.request(p.request()),
            Effect::Runner(run) => cx.spawn(move || Message::Done(runners::execute(&run))),
        }
    }

    fn session(&mut self, p: Power, cx: &mut WidgetCx) {
        cx.close_popup();
        self.effect(Effect::Session(p), cx);
    }

    fn session_items(&self) -> Vec<Power> {
        let mut v = vec![Power::Lock, Power::LogOut];
        if self.data.as_ref().is_some_and(|d| d.caps.hibernate) {
            v.push(Power::Hibernate);
        }
        v
    }

    fn footer_power(&self) -> Vec<Power> {
        let caps = self.data.as_ref().map_or_else(Caps::default, |d| d.caps);
        [
            (Power::Sleep, caps.sleep),
            (Power::Restart, caps.restart),
            (Power::ShutDown, caps.shut_down),
        ]
        .into_iter()
        .filter(|x| x.1)
        .map(|x| x.0)
        .collect()
    }

    /// The context menu's entries for application `id` (or, for a search
    /// result's menu, its actions).
    fn context_items(&self, id: &str) -> Vec<String> {
        if let Some(i) = self.context.as_ref().and_then(|c| c.of) {
            return self
                .row_matches
                .get(i)
                .map(|m| m.actions.iter().map(|a| a.text.clone()).collect())
                .unwrap_or_default();
        }
        let mut v = vec![
            if self.favorites.iter().any(|f| f == id) {
                "Remove from Favourites"
            } else {
                "Add to Favourites"
            }
            .to_owned(),
        ];
        if let Some(e) = self
            .data
            .as_ref()
            .and_then(|d| d.by_id.get(id).map(|&i| &d.apps[i]))
        {
            v.extend(e.actions.iter().map(|a| a.name.clone()));
        }
        v
    }

    fn pick_context(&mut self, i: usize, cx: &mut WidgetCx) {
        let Some(m) = self.context.take() else { return };
        if let Some(of) = m.of {
            if let Some(a) = self.row_matches.get(of).and_then(|x| x.actions.get(i)) {
                let run = a.run.clone();
                self.run(run, cx);
            }
            return;
        }
        if i == 0 {
            if let Some(pos) = self.favorites.iter().position(|f| *f == m.id) {
                self.favorites.remove(pos);
            } else {
                self.favorites.push(m.id.clone());
            }
            if let Some(path) = config_path() {
                let favs = self.favorites.clone();
                cx.spawn(move || Message::Done(save_favorites(&path, &favs)));
            }
            self.refresh_rows();
            return;
        }
        let action = self
            .data
            .as_ref()
            .and_then(|d| {
                d.by_id
                    .get(&m.id)
                    .and_then(|&a| d.apps[a].actions.get(i - 1))
            })
            .map(|a| a.id.clone());
        if let Some(action) = action {
            self.effect(
                Effect::Launch {
                    id: m.id,
                    action: Some(action),
                },
                cx,
            );
        }
    }

    // --- The view ---------------------------------------------------------

    fn colors(&self) -> (Color, Color, Color) {
        let p = &self.palette;
        (
            crate::theme::color(p.text),
            crate::theme::color(p.text_inactive),
            crate::theme::color(p.selection).with_alpha(0.6),
        )
    }

    fn header(&self, slot: usize) -> Element<Msg> {
        let user = self
            .data
            .as_ref()
            .map(|d| d.user.clone())
            .unwrap_or_default();
        let avatar = match &user.avatar {
            Some(img) => Element::new(wisp::ui::widgets::ImageView::new(img.clone()).radius(16.0))
                .size_px(32.0, 32.0),
            None => icons::view("user-identity", 32.0),
        };
        let who = Element::new(
            row![avatar, text(user.name).semibold().no_wrap()]
                .gap(8.0)
                .align(Align::Center),
        )
        .width(if self.narrow() { 100.0 } else { SIDEBAR_W });
        let len = self.query.len();
        let input = text_input(self.query.clone())
            .placeholder("Search…")
            .on_input(move |s| wrap(slot, Message::Query(s)));
        let field = Element::new(SearchField::new(input, len, self.given.clone(), move |n| {
            wrap(slot, Message::Nav(n))
        }))
        .key("search")
        .fill_width();
        Element::new(row![who, field].gap(8.0).align(Align::Center))
            .height(HEADER_H)
            .fill_width()
    }

    fn sidebar(&self, slot: usize) -> Element<Msg> {
        let (_, _, sel) = self.colors();
        let sections = Arc::new(self.sections());
        let current = self.section;
        let reveal = sections
            .iter()
            .position(|s| s.0 == current)
            .map(|i| (self.epoch, i));
        let bar = crate::theme::color(self.palette.text).with_alpha(0.3);
        let s2 = sections.clone();
        let (narrow, width) = (self.narrow(), self.sidebar_width());
        let list = RowList::new(
            sections.len(),
            SIDE_ROW_H,
            self.tab as u64,
            reveal,
            bar,
            move |i| {
                let (sec, name, icon) = &s2[i];
                // A button centres its content: give the row the button's inner width.
                let icon = icons::view(icon, ICON_SMALL);
                let content = if narrow {
                    icon
                } else {
                    Element::new(
                        row![icon, text(name.clone()).no_wrap()]
                            .gap(8.0)
                            .align(Align::Center),
                    )
                    .width(width - 22.0)
                };
                let b = button(content)
                    .ghost()
                    .padding((8.0, 4.0))
                    .on_press(wrap(slot, Message::Section(*sec)));
                let c = container(b).radius(6.0).clip(true);
                Element::new(if *sec == current {
                    c.background(sel)
                } else {
                    c
                })
                .fill()
            },
        );
        Element::new(list).width(width).fill_height()
    }

    fn list(&self, slot: usize) -> Element<Msg> {
        if self.rows.is_empty() {
            let (_, muted, _) = self.colors();
            let msg = match (&self.data, self.query.trim().is_empty(), self.section) {
                (None, _, _) => "Loading…",
                (_, false, _) => "No matches",
                (_, true, Section::Favorites) => {
                    "Right-click an application to add it to Favourites"
                }
                (_, true, Section::Frequent) => "Nothing launched from here yet",
                _ => "Nothing here",
            };
            return Element::new(container(text(msg).color(muted)).center()).fill();
        }
        // The rows are built on screen only (`rows_built_bounded`), from a
        // snapshot of the launcher's state.
        let (text_c, muted, sel) = self.colors();
        let snap = Rows {
            inner_w: self.list_width() - 6.0 - 16.0,
            data: self.data.clone(),
            rows: self.rows.clone(),
            places: self.row_places.clone(),
            matches: self.row_matches.clone(),
            selected: self.selected,
            muted,
            sel,
            line: text_c.with_alpha(0.12),
        };
        let reveal = self.selected.map(|s| (self.reveal, s));
        let heights: Vec<f32> = self
            .rows
            .iter()
            .map(|item| match item.row {
                Row::Match(i) => self.row_matches.get(i).map_or(ROW_H, |m| {
                    let lines = if m.multiline {
                        styled(&m.text).lines().count().max(1)
                    } else {
                        1
                    };
                    ROW_H + (lines - 1) as f32 * LINE_H
                }),
                _ => ROW_H,
            })
            .collect();
        let list = RowList::new(
            self.rows.len(),
            ROW_H,
            self.epoch,
            reveal,
            text_c.with_alpha(0.3),
            move |r| snap.row(slot, r),
        )
        .heights(heights);
        Element::new(list).fill()
    }

    fn favorites_grid(&self, slot: usize) -> Element<Msg> {
        let Some(d) = &self.data else {
            return self.list(slot);
        };
        if self.rows.is_empty() {
            return self.list(slot);
        }
        let (_, _, sel) = self.colors();
        let cols = self.grid_cols();
        let cells: Vec<Element<Msg>> = self
            .rows
            .iter()
            .enumerate()
            .map(|(r, item)| {
                let Row::App(i) = item.row else {
                    return gap(0.0);
                };
                let e = &d.apps[i];
                let content = col![
                    icons::view(&e.icon, ICON_GRID),
                    text(e.name.clone()).size(12.0).align(TextAlign::Center)
                ]
                .gap(6.0)
                .align(Align::Center);
                let b = button(content)
                    .ghost()
                    .padding((4.0, 8.0))
                    .on_press(wrap(slot, Message::Activate(r)));
                let el = OnRightClick::wrap(
                    Element::new(b).fill(),
                    wrap(slot, Message::Context(e.id.clone())),
                );
                let c = container(el).radius(6.0).clip(true);
                Element::new(if self.selected == Some(r) {
                    c.background(sel)
                } else {
                    c
                })
                .size_px(CELL.0, CELL.1)
            })
            .collect();
        let mut lines = Vec::new();
        let mut it = cells.into_iter().peekable();
        while it.peek().is_some() {
            lines.push(Element::new(row(it.by_ref().take(cols).collect())));
        }
        Element::new(scroll(Element::new(column(lines).gap(2.0)))).fill()
    }

    fn footer(&self, slot: usize) -> Element<Msg> {
        let tab = |t: Tab, label: &str, icon: &str| {
            let b = button(
                row![icons::view(icon, ICON_SMALL), text(label.to_owned())]
                    .gap(6.0)
                    .align(Align::Center),
            )
            .padding((8.0, 4.0))
            .on_press(wrap(slot, Message::Tab(t)));
            Element::new(if self.tab == t {
                b.secondary()
            } else {
                b.ghost()
            })
        };
        let mut items = vec![
            tab(Tab::Apps, "Applications", "applications-all"),
            tab(Tab::Places, "Places", "compass"),
            spacer(),
        ];
        for p in self.footer_power() {
            let icon = icons::view(p.icon(), ICON_SMALL);
            let b = button(if self.narrow() {
                icon
            } else {
                row![icon, text(p.label())]
                    .gap(6.0)
                    .align(Align::Center)
                    .into()
            })
            .ghost()
            .padding((6.0, 4.0))
            .on_press(wrap(slot, Message::Power(p)));
            items.push(b.into());
        }
        let more = button(icons::view("overflow-menu", ICON_SMALL))
            .ghost()
            .padding((6.0, 4.0))
            .on_press(wrap(slot, Message::SessionMenu));
        items.push(more.into());
        Element::new(row(items).gap(2.0).align(Align::Center))
            .height(FOOTER_H)
            .fill_width()
    }

    /// A card over the popup, with a dimmed backdrop that cancels on click.
    fn overlay(&self, slot: usize, card: Element<Msg>, at_bottom: bool) -> Vec<Element<Msg>> {
        let p = &self.palette;
        let backdrop = Element::new(
            container(
                button("")
                    .ghost()
                    .on_press(wrap(slot, Message::Cancel))
                    .fill(),
            )
            .background(Color::rgba(0, 0, 0, 90)),
        )
        .fill();
        let card = container(card)
            .padding(10.0)
            .background(crate::theme::color(p.window))
            .border(1.0, crate::theme::color(p.text).with_alpha(0.2))
            .radius(p.corner_radius);
        let placed = if at_bottom {
            container(card)
                .align(Align::End, Align::End)
                .padding(Insets::new(0.0, 0.0, FOOTER_H + 4.0, 0.0))
        } else {
            container(card).center()
        };
        vec![backdrop, Element::new(placed).fill()]
    }

    fn menu_card(
        &self,
        slot: usize,
        title: Option<String>,
        items: Vec<(String, String, Message)>,
        selected: usize,
    ) -> Element<Msg> {
        let (_, muted, sel) = self.colors();
        let mut col: Vec<Element<Msg>> = Vec::new();
        if let Some(t) = title {
            col.push(text(t).semibold().color(muted).into());
        }
        for (i, (label, icon, m)) in items.into_iter().enumerate() {
            let content = Element::new(
                row![
                    if icon.is_empty() {
                        gap(ICON_SMALL)
                    } else {
                        icons::view(&icon, ICON_SMALL)
                    },
                    text(label)
                ]
                .gap(8.0)
                .align(Align::Center),
            )
            .width(MENU_W - 20.0);
            let b = Element::new(
                button(content)
                    .ghost()
                    .padding((10.0, 6.0))
                    .on_press(wrap(slot, m)),
            )
            .fill_width();
            let c = container(b).radius(6.0);
            col.push(Element::new(if i == selected { c.background(sel) } else { c }).fill_width());
        }
        Element::new(column(col).gap(2.0)).width(MENU_W)
    }
}

/// What the content rows are drawn from: a snapshot the virtual list's
/// row builder owns (it must be `'static`; everything in it is shared).
/// Qt StyledText (a multiline match's text) as plain lines: `<br>` breaks
/// the line, other tags are dropped (wisp draws one weight per text), the
/// HTML entities StyledText knows are decoded.
fn styled(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '<'
            && let Some(end) = rest.find('>')
        {
            let tag = rest[1..end].trim().trim_end_matches('/').trim();
            if tag.eq_ignore_ascii_case("br") {
                out.push('\n');
            }
            rest = &rest[end + 1..];
        } else if c == '&'
            && let Some((end, _)) = rest.char_indices().take(12).find(|&(_, c)| c == ';')
            && let Some(ch) = entity(&rest[1..end])
        {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        _ => {
            let n = name.strip_prefix('#')?;
            let v = match n.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(v)?
        }
    })
}

struct Rows {
    /// The width inside a row's button.
    inner_w: f32,
    data: Option<Arc<Data>>,
    rows: Arc<Vec<RowItem>>,
    places: Arc<Vec<Place>>,
    matches: Arc<Vec<runners::Match>>,
    selected: Option<usize>,
    muted: Color,
    sel: Color,
    line: Color,
}

impl Rows {
    fn row(&self, slot: usize, r: usize) -> Element<Msg> {
        let Some(item) = self.rows.get(r) else {
            return gap(0.0);
        };
        let el = match item.row {
            Row::App(i) => self.app(slot, i, r),
            Row::Place(p) => match self.places.get(p) {
                Some(place) => self.place(slot, place, r),
                None => gap(0.0),
            },
            Row::Match(i) => match self.matches.get(i) {
                Some(m) => self.matched(slot, m, i, r),
                None => gap(0.0),
            },
            Row::Header(i) => match self.matches.get(i) {
                Some(m) => Element::new(
                    container(
                        text(m.category().to_owned())
                            .semibold()
                            .color(self.muted)
                            .no_wrap(),
                    )
                    .align(Align::Start, Align::End)
                    .padding((8.0, 4.0)),
                )
                .fill(),
                None => gap(0.0),
            },
        };
        if item.sep {
            let line = Element::new(hdivider().color(self.line)).fill_width();
            Element::new(col![line, el]).fill()
        } else {
            el
        }
    }

    fn framed(&self, el: Element<Msg>, r: usize) -> Element<Msg> {
        let c = container(el).radius(6.0).clip(true);
        Element::new(if self.selected == Some(r) {
            c.background(self.sel)
        } else {
            c
        })
        .fill()
    }

    fn app(&self, slot: usize, i: usize, r: usize) -> Element<Msg> {
        let Some(e) = self.data.as_ref().and_then(|d| d.apps.get(i)) else {
            return gap(0.0);
        };
        let sub = if e.generic_name.is_empty() || e.generic_name == e.name {
            e.comment.clone()
        } else {
            e.generic_name.clone()
        };
        let label = col![
            text(e.name.clone()).no_wrap(),
            text(sub).size(11.0).color(self.muted).no_wrap()
        ]
        .gap(1.0);
        let content = Element::new(
            row![icons::view(&e.icon, ICON_LIST), label]
                .gap(10.0)
                .align(Align::Center),
        )
        .width(self.inner_w);
        let b = button(content)
            .ghost()
            .padding((8.0, 4.0))
            .on_press(wrap(slot, Message::Activate(r)));
        self.framed(
            OnRightClick::wrap(
                Element::new(b).fill(),
                wrap(slot, Message::Context(e.id.clone())),
            ),
            r,
        )
    }

    /// A search result: icon, text and subtext; right click opens its menu.
    fn matched(&self, slot: usize, m: &runners::Match, i: usize, r: usize) -> Element<Msg> {
        // Kickoff's label: a multiline match's text is StyledText and
        // wraps; any other is one plain line.
        let title = if m.multiline {
            text(styled(&m.text))
        } else {
            text(m.text.clone()).no_wrap()
        };
        // Kickoff's description: one plain line, so a multi-line subtext
        // (Colors) shows its first line, elided; none when empty.
        let sub = match m.subtext.split_once('\n') {
            Some((first, _)) => format!("{first}\u{2026}"),
            None => m.subtext.clone(),
        };
        let mut label = col![title].gap(1.0);
        if !sub.is_empty() {
            label = label.push(text(sub).size(11.0).color(self.muted).no_wrap());
        }
        // Colors draws its colour (KRunner's `ColorCircleIconEngine`).
        let swatch = m
            .icon
            .strip_prefix("color:#")
            .and_then(|h| u32::from_str_radix(h, 16).ok().map(|v| (h.len(), v)))
            .map(|(n, v)| {
                let v = if n == 6 { 0xff00_0000 | v } else { v };
                let [a, r, g, b] = v.to_be_bytes();
                Element::new(
                    container(spacer())
                        .background(Color::rgba(r, g, b, a))
                        .radius(ICON_LIST / 2.0),
                )
                .size_px(ICON_LIST, ICON_LIST)
            });
        let icon = if m.icon.is_empty() {
            "system-search"
        } else {
            &m.icon
        };
        let icon = match (&m.image, swatch) {
            (Some(img), _) => icons::image(img.clone(), ICON_LIST),
            (None, Some(swatch)) => swatch,
            (None, None) => icons::view(icon, ICON_LIST),
        };
        let content =
            Element::new(row![icon, label].gap(10.0).align(Align::Center)).width(self.inner_w);
        let b = button(content)
            .ghost()
            .padding((8.0, 4.0))
            .on_press(wrap(slot, Message::Activate(r)));
        let el = Element::new(b).fill();
        let el = match &m.app {
            Some(id) => OnRightClick::wrap(el, wrap(slot, Message::Context(id.clone()))),
            None if !m.actions.is_empty() => {
                OnRightClick::wrap(el, wrap(slot, Message::MatchMenu(i)))
            }
            None => el,
        };
        self.framed(el, r)
    }

    fn place(&self, slot: usize, p: &Place, r: usize) -> Element<Msg> {
        let detail = p.url.strip_prefix("file://").unwrap_or(&p.url).to_owned();
        let label = col![
            text(p.title.clone()).no_wrap(),
            text(detail).size(11.0).color(self.muted).no_wrap()
        ]
        .gap(1.0);
        let content = Element::new(
            row![icons::view(&p.icon, ICON_LIST), label]
                .gap(10.0)
                .align(Align::Center),
        )
        .width(self.inner_w);
        let b = button(content)
            .ghost()
            .padding((8.0, 4.0))
            .on_press(wrap(slot, Message::Activate(r)));
        self.framed(Element::new(b).fill(), r)
    }
}

impl Widget for Launcher {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let px = panel_icon_px(v.thickness);
        let img = match &self.panel_icon {
            Some(i) => Element::new(wisp::ui::widgets::ImageView::new(i.clone())).size_px(px, px),
            None => icons::view(&self.icon, px),
        };
        let b = button(container(img).center())
            .padding(0.0)
            .on_press(v.msg(Message::Toggle));
        let b = if v.popup_open {
            b.secondary()
        } else {
            b.ghost()
        };
        // Kickoff's tooltip: the applet's name and description (libplasma's
        // `PlasmoidItem` defaults).
        Element::new(b)
            .size_px(v.thickness, v.thickness)
            .tooltip(Tooltip::new(
                "Application Launcher",
                "Launcher to start applications",
            ))
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        self.hook(cx);
        let Some(m) = msg.downcast_ref::<Message>() else {
            return;
        };
        match m {
            Message::Toggle => self.toggle(cx),
            Message::Loaded(d) => {
                self.waiting = false;
                self.data = Some(d.clone());
                self.refresh_rows();
            }
            Message::IndexChanged => self.reload(cx),
            Message::Query(q) => {
                if self.context.is_none() {
                    self.set_query(q.clone(), cx);
                }
            }
            Message::Nav(n) => self.nav(*n, cx),
            Message::Tab(t) => self.set_tab(*t, cx),
            Message::Section(s) => {
                self.query.clear();
                self.forget_query();
                self.set_section(*s);
            }
            Message::Activate(r) => self.activate(*r, cx),
            Message::Context(id) => {
                self.context = Some(ContextMenu {
                    id: id.clone(),
                    selected: 0,
                    of: None,
                })
            }
            Message::MatchMenu(i) => self.match_menu(*i),
            Message::ContextPick(i) => self.pick_context(*i, cx),
            Message::Power(p) => self.session(*p, cx),
            Message::SessionMenu => {
                self.session_menu = if self.session_menu.is_some() {
                    None
                } else {
                    Some(0)
                }
            }
            Message::Cancel => {
                self.context = None;
                self.session_menu = None;
            }
            Message::PlacesLoaded(p, r) => {
                self.places = p.clone();
                self.recent = r.clone();
                if self.tab == Tab::Places {
                    let keep = self.selected;
                    self.refresh_rows();
                    self.selected = keep.filter(|&s| s < self.rows.len()).or(self.selected);
                }
            }
            Message::Done(Err(e)) => eprintln!("caelum-shell: launcher: {e}"),
            Message::Done(Ok(())) => {}
            Message::Remote(g, m) if *g == self.query_gen => {
                self.remote.extend(m.iter().cloned());
                self.show_remote(cx);
            }
            Message::RemoteDone(g) if *g == self.query_gen => {
                self.querying = false;
                self.show_remote(cx);
                // Kickoff's `onQueryFinished`: the waiting Enter goes now.
                if self.launch_wait {
                    self.launch_now(cx);
                }
            }
            Message::LaunchTimer(g) if *g == self.query_gen && self.launch_wait => {
                self.launch_now(cx)
            }
            Message::Remote(..) | Message::RemoteDone(_) | Message::LaunchTimer(_) => {}
            Message::OverviewRemote(serial, m) => {
                if let Some(d) = self.data.clone().or_else(|| self.ready.get().cloned())
                    && let Some(matches) = overview::remote(&d, *serial, m)
                {
                    cx.request(Request::OverviewResults {
                        serial: *serial,
                        matches,
                        pending: true,
                    });
                }
            }
            Message::OverviewDone(serial) => {
                if let Some(d) = self.data.clone().or_else(|| self.ready.get().cloned())
                    && let Some(matches) = overview::finished(&d, *serial)
                {
                    cx.request(Request::OverviewResults {
                        serial: *serial,
                        matches,
                        pending: false,
                    });
                }
            }
        }
    }

    /// The overview's search: answered with the launcher's matches
    /// (`launcher/overview.rs`). The clipboard's text is kept for
    /// [`Action::SearchClipboard`].
    fn compositor(&mut self, event: &Event, cx: &mut WidgetCx) {
        let data = self.data.clone().or_else(|| self.ready.get().cloned());
        match event {
            Event::OverviewSearch { serial, query } if overview::first_answer(*serial) => {
                let q = query.trim();
                let (matches, pending) = match &data {
                    Some(d) if !q.is_empty() => {
                        // The off-thread runners answer later (messages,
                        // after this answer), each with the list again for
                        // the same serial.
                        let (s, p1, p2) = (*serial, cx.proxy(), cx.proxy());
                        let asked = d.engine.query(
                            q,
                            move |m| p1.send(Message::OverviewRemote(s, m)),
                            move || p2.send(Message::OverviewDone(s)),
                        );
                        (overview::matches(d, *serial, q, asked), asked)
                    }
                    _ => (Vec::new(), false),
                };
                cx.request(Request::OverviewResults {
                    serial: *serial,
                    matches,
                    pending,
                });
            }
            Event::OverviewRun { serial, id } if overview::first_run(*serial, id) => {
                if let Some(run) = overview::pick(*serial, id) {
                    self.run(run, cx);
                }
            }
            Event::Clipboard { text } if !text.trim().is_empty() => {
                self.clipboard = text.clone();
            }
            Event::ActivitiesChanged { current, .. } => runners::set_activity(current),
            _ => {}
        }
    }

    fn action(&mut self, action: &Action, cx: &mut WidgetCx) -> bool {
        self.hook(cx);
        if *action == Action::ToggleLauncher {
            self.toggle(cx);
            return true;
        }
        // KRunner's Alt+Shift+F2: the search opens on the clipboard's text.
        if *action == Action::SearchClipboard {
            if !self.open {
                self.toggle(cx);
            }
            self.given.set(true);
            self.set_query(self.clipboard.clone(), cx);
            return true;
        }
        false
    }

    fn search(&mut self, text: &str, cx: &mut WidgetCx) -> bool {
        self.hook(cx);
        if !self.open {
            self.toggle(cx);
        }
        // Typed before the popup had the keyboard: it all counts.
        self.given.set(true);
        self.set_query(format!("{}{text}", self.query), cx);
        true
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        let slot = v.slot;
        let body = if !self.query.trim().is_empty() {
            self.list(slot)
        } else {
            let content = if self.grid() {
                self.favorites_grid(slot)
            } else {
                self.list(slot)
            };
            Element::new(
                row![self.sidebar(slot), content]
                    .gap(8.0)
                    .align(Align::Stretch),
            )
            .fill()
        };
        let main = Element::new(
            col![self.header(slot), body, self.footer(slot)]
                .gap(6.0)
                .align(Align::Stretch),
        )
        .fill();
        let mut layers = vec![main];
        if let Some(m) = &self.context {
            let of = m.of.and_then(|i| self.row_matches.get(i));
            let title = match of {
                Some(x) => Some(x.text.clone()),
                None => self
                    .data
                    .as_ref()
                    .and_then(|d| d.by_id.get(&m.id).map(|&i| d.apps[i].name.clone())),
            };
            let icon_of = |i: usize| -> String {
                if let Some(x) = of {
                    return x.actions.get(i).map(|a| a.icon.clone()).unwrap_or_default();
                }
                if i == 0 {
                    return if self.favorites.contains(&m.id) {
                        "non-starred-symbolic"
                    } else {
                        "starred-symbolic"
                    }
                    .into();
                }
                self.data
                    .as_ref()
                    .and_then(|d| {
                        d.by_id
                            .get(&m.id)
                            .and_then(|&a| d.apps[a].actions.get(i - 1))
                    })
                    .map(|a| a.icon.clone())
                    .unwrap_or_default()
            };
            let items = self
                .context_items(&m.id)
                .into_iter()
                .enumerate()
                .map(|(i, l)| (l, icon_of(i), Message::ContextPick(i)))
                .collect();
            layers.extend(self.overlay(
                slot,
                self.menu_card(slot, title, items, m.selected),
                false,
            ));
        } else if let Some(sel) = self.session_menu {
            let items = self
                .session_items()
                .into_iter()
                .map(|p| (p.label().to_owned(), p.icon().to_owned(), Message::Power(p)))
                .collect();
            layers.extend(self.overlay(slot, self.menu_card(slot, None, items, sel), true));
        }
        Some(Element::new(stack(layers)).fill())
    }

    fn popup_size(&self) -> (f32, f32) {
        self.size
    }

    fn popup_closed(&mut self) {
        self.open = false;
        self.query.clear();
        self.forget_query();
        self.context = None;
        self.session_menu = None;
        // The end of KRunner's match session.
        #[cfg(not(target_os = "wasi"))]
        runners::dbus::teardown();
    }
}

#[cfg(test)]
mod tests;
