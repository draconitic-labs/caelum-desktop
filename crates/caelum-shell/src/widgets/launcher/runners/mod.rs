//! KRunner's runners, as Kickoff runs them on a query. Kickoff (plasma-desktop 6.8.4)
//! hands the search text to KRunner with every default-enabled runner;
//! this module gives the same matches in the same order:
//!
//! - the in-process runners are native ports, run synchronously on the
//!   keystroke ([`Engine::native`]);
//! - the D-Bus runners (Baloo's File Search and others) are called through
//!   KRunner's own `org.kde.krunner1` interface off the UI thread
//!   ([`dbus`]), and the calculator's libqalculate helper likewise
//!   ([`query`]); their matches join when they arrive;
//! - [`merge`] applies `RunnerContext::addMatch`'s duplicate rule and
//!   [`order`] `ResultsModel`'s sort, with runner rank as the tie key so
//!   that arrival order does not matter.

#[cfg(not(target_os = "wasi"))]
mod appstream;
#[cfg(not(target_os = "wasi"))]
mod bookmarks;
#[cfg(not(target_os = "wasi"))]
mod calculator;
mod colors;
mod datetime;
#[cfg(not(target_os = "wasi"))]
pub mod dbus;
#[cfg(not(target_os = "wasi"))]
mod dictionary;
#[cfg_attr(target_os = "wasi", path = "../../../web/exec.rs")]
mod exec;
#[cfg(not(target_os = "wasi"))]
mod help;
#[cfg(not(target_os = "wasi"))]
mod kcm;
#[cfg(not(target_os = "wasi"))]
mod keys;
#[cfg(not(target_os = "wasi"))]
mod kill;
#[cfg(not(target_os = "wasi"))]
mod konsole;
#[cfg(not(target_os = "wasi"))]
mod locations;
mod places;
#[cfg(not(target_os = "wasi"))]
mod recent;
pub mod services;
mod session;
#[cfg(not(target_os = "wasi"))]
mod shell;
#[cfg(not(target_os = "wasi"))]
mod spellcheck;
#[cfg(not(target_os = "wasi"))]
mod sqlite;
mod units;
mod web;
#[cfg(not(target_os = "wasi"))]
mod worker;

pub use exec::execute;

use crate::apps::DesktopEntry;
use std::collections::HashMap;
use std::sync::Arc;

/// `KRunner::QueryMatch::CategoryRelevance`.
pub mod cr {
    pub const LOWEST: u8 = 0;
    pub const LOW: u8 = 30;
    pub const MODERATE: u8 = 50;
    pub const HIGH: u8 = 70;
    pub const HIGHEST: u8 = 100;
}

/// Runner ranks: KRunner loads the in-process plugins by id, then the
/// D-Bus ones; Caelum breaks KRunner's timing-dependent ties in this order.
pub mod rank {
    pub const CALCULATOR: u16 = 0;
    pub const HELP: u16 = 1;
    pub const APPSTREAM: u16 = 2;
    pub const BOOKMARKS: u16 = 3;
    pub const CHARS: u16 = 4;
    pub const COLORS: u16 = 5;
    pub const DICTIONARY: u16 = 6;
    pub const KEYS: u16 = 7;
    pub const KILL: u16 = 8;
    pub const KONSOLE: u16 = 9;
    pub const PLACES: u16 = 12;
    pub const POWER: u16 = 14;
    pub const RECENT: u16 = 15;
    pub const SERVICES: u16 = 16;
    pub const SESSIONS: u16 = 17;
    pub const SHELL: u16 = 18;
    pub const SPELLCHECK: u16 = 19;
    pub const SETTINGS: u16 = 20;
    pub const WEB: u16 = 21;
    pub const LOCATIONS: u16 = 22;
    pub const DATETIME: u16 = 23;
    pub const UNITS: u16 = 24;
    /// D-Bus runners follow, in file name order.
    pub const DBUS: u16 = 100;
}

/// A KConfig value as `KConfigIniBackend::printableToString` (KF 6.32)
/// leaves it: `\s \t \n \r \\` and `\xHH` decoded, `\;` and `\,` kept, a
/// trailing backslash dropped. Any other escape (`\d` in a regex) stops
/// the decoding in place, and the value keeps its full length.
pub fn kconfig_unescape(v: &str) -> String {
    if !v.contains('\\') {
        return v.to_owned();
    }
    let mut s = v.trim_ascii().as_bytes().to_vec();
    let l = s.len();
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let (mut i, mut r) = (0, 0);
    while i < l {
        if s[i] != b'\\' {
            s[r] = s[i];
        } else {
            i += 1;
            if i >= l {
                break;
            }
            s[r] = match s[i] {
                b's' => b' ',
                b't' => b'\t',
                b'n' => b'\n',
                b'r' => b'\r',
                b'\\' => b'\\',
                c @ (b';' | b',') => {
                    s[r] = b'\\';
                    r += 1;
                    c
                }
                b'x' if i + 2 < l => {
                    let (a, b) = (s[i + 1], s[i + 2]);
                    i += 2;
                    match (hex(a), hex(b)) {
                        (Some(a), Some(b)) => a << 4 | b,
                        _ => b'x',
                    }
                }
                b'x' => {
                    i = l - 1;
                    b'x'
                }
                _ => {
                    s[r] = b'\\';
                    return String::from_utf8_lossy(&s).into_owned();
                }
            };
        }
        i += 1;
        r += 1;
    }
    s.truncate(r);
    String::from_utf8_lossy(&s).into_owned()
}

/// `KConfigGroup::readEntry(key, default)` of a boolean: true unless
/// `false`, `no`, `off` or `0`, in any case.
pub fn kconfig_bool(v: Option<&str>, default: bool) -> bool {
    v.map_or(default, |v| {
        !["false", "no", "off", "0"]
            .iter()
            .any(|n| v.eq_ignore_ascii_case(n))
    })
}

/// A runner's `krunnerrc` group `[Runners][<id>]` (its `config()`), as
/// KConfig cascades the file: `$XDG_CONFIG_DIRS` lowest first, then
/// `$XDG_CONFIG_HOME`; a later file and a later line win.
pub fn krunnerrc(id: &str) -> HashMap<String, String> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into())
        .split(':')
        .map(Into::into)
        .collect();
    dirs.reverse();
    dirs.push(caelum_config::paths::config_home());
    let mut e = HashMap::new();
    for d in dirs {
        if let Ok(t) = std::fs::read_to_string(d.join("krunnerrc")) {
            krunnerrc_entries(&t, id, &mut e);
        }
    }
    e
}

fn krunnerrc_entries(text: &str, id: &str, into: &mut HashMap<String, String>) {
    let group = format!("[Runners][{id}]");
    let mut ours = false;
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            ours = l == group;
        } else if ours && let Some((k, v)) = l.split_once('=') {
            into.insert(k.trim().to_owned(), kconfig_unescape(v.trim()));
        }
    }
}

/// `query.size()` in KRunner: UTF-16 code units, for minimum letter counts.
pub fn letters(q: &str) -> usize {
    q.encode_utf16().count()
}

/// What the session allows (logind's `Can*`), for Sessions and Power.
#[derive(Clone, Copy, Debug, Default)]
pub struct Env {
    pub can_sleep: bool,
    pub can_hibernate: bool,
    pub can_restart: bool,
    pub can_shut_down: bool,
}

/// What KRunner knows of a runner from its metadata.
#[derive(Debug)]
pub struct RunnerInfo {
    pub rank: u16,
    /// The runner's name: the category of matches that set none.
    pub name: &'static str,
    /// `X-Plasma-Runner-Unique-Results`.
    pub unique: bool,
    /// `X-Plasma-Runner-Weak-Results`.
    pub weak: bool,
}

/// What activating a match (or one of its actions) does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Run {
    /// Start an application, or one of its `[Desktop Action]`s.
    App { id: String, action: Option<String> },
    /// Open a file or URL with its default application.
    Open(String),
    /// Show the file in the file manager (Open Containing Folder).
    Reveal(String),
    /// Run a program (the Command Line runner): `VAR=x` settings, the
    /// arguments (the program resolved), in a terminal or not.
    Exec {
        env: Vec<String>,
        argv: Vec<String>,
        terminal: bool,
    },
    /// Put this text in the search field (KRunner's query-string update).
    Query(String),
    /// Copy this text to the clipboard.
    Copy(String),
    /// A session or power action, as the leave buttons do.
    Session(super::Power),
    /// Open a settings module with `program <id>`.
    Kcm { program: &'static str, id: String },
    /// Send `signal` to the process.
    Kill { pid: u32, signal: i32 },
    /// Start Konsole with a profile.
    Konsole { profile: String },
    /// Invoke a global shortcut (`invokeShortcut` on its component).
    Shortcut { component: String, action: String },
    /// A D-Bus runner's `Run(id, action)`.
    Remote {
        service: String,
        path: String,
        id: String,
        action: Option<String>,
    },
    /// Copy `text` to the clipboard and say so in a notification
    /// (`KNotification::event(Notification, summary, body, icon)`).
    CopyNotify {
        text: String,
        summary: &'static str,
        body: String,
        icon: &'static str,
    },
}

/// A runner action offered in the match's context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Act {
    pub text: String,
    pub icon: String,
    pub run: Run,
}

/// A `KRunner::QueryMatch`.
#[derive(Clone, Debug)]
pub struct Match {
    pub info: &'static RunnerInfo,
    /// `QueryMatch::id()`: what unique runners deduplicate by.
    pub id: String,
    pub text: String,
    pub subtext: String,
    pub icon: String,
    /// `setMatchCategory`; empty means the runner's name.
    pub category: String,
    pub category_relevance: u8,
    pub relevance: f64,
    pub run: Run,
    pub actions: Vec<Act>,
    /// An application match: its desktop id, for the application context
    /// menu (favourites, jump list).
    pub app: Option<String>,
    /// `QueryMatch::isMultiLine()`: the text is Qt StyledText (`<br>`
    /// breaks the line) and wraps, as Kickoff's label shows it.
    pub multiline: bool,
    /// An icon given as pixels (a D-Bus runner's `icon-data`); it takes
    /// the place of `icon`.
    pub image: Option<wisp::image::Image>,
}

impl Match {
    /// `QueryMatch::matchCategory()`.
    pub fn category(&self) -> &str {
        if self.category.is_empty() {
            self.info.name
        } else {
            &self.category
        }
    }
}

/// `RunnerContextPrivate::addMatch` over matches taken in runner rank order
/// (each runner's own order kept): a unique runner's match whose id is
/// already stored replaces it only if the stored one came from a weak
/// runner. As in KRunner, the stored entry is never updated on a
/// replacement.
pub fn merge(mut all: Vec<Match>) -> Vec<Match> {
    all.sort_by_key(|m| m.info.rank);
    let mut out: Vec<Option<Match>> = Vec::with_capacity(all.len());
    let mut stored: HashMap<String, (usize, bool)> = HashMap::new();
    for m in all {
        if !m.info.unique {
            out.push(Some(m));
            continue;
        }
        let id = if m.id.is_empty() {
            m.info.name.to_owned()
        } else {
            m.id.clone()
        };
        match stored.get(&id) {
            Some(&(at, weak)) => {
                if weak {
                    out[at] = None;
                    out.push(Some(m));
                }
            }
            None => {
                stored.insert(id, (out.len(), m.info.weak));
                out.push(Some(m));
            }
        }
    }
    out.into_iter().flatten().collect()
}

/// `QString` comparison: UTF-16 code units.
fn cmp16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `ResultsModel`'s order (sorted descending by `lessThan`): categories by
/// favourite index (Applications first), then by their highest category
/// relevance, then (Caelum's tie key) the lowest runner rank in them;
/// inside a category by relevance, then by text Z to A as Qt's fallback
/// comparison does, then by runner rank. Returns the matches grouped by
/// category, in order.
pub fn order(ms: Vec<Match>) -> Vec<Match> {
    struct Cat {
        name: String,
        fav: u8,
        rel: u8,
        rank: u16,
        items: Vec<Match>,
    }
    let mut cats: Vec<Cat> = Vec::new();
    for m in ms {
        let name = m.category().to_owned();
        match cats.iter_mut().find(|c| c.name == name) {
            Some(c) => {
                c.rel = c.rel.max(m.category_relevance);
                c.rank = c.rank.min(m.info.rank);
                c.items.push(m);
            }
            None => cats.push(Cat {
                fav: u8::from(m.info.rank != rank::SERVICES),
                rel: m.category_relevance,
                rank: m.info.rank,
                name,
                items: vec![m],
            }),
        }
    }
    cats.sort_by(|a, b| {
        a.fav
            .cmp(&b.fav)
            .then(b.rel.cmp(&a.rel))
            .then(a.rank.cmp(&b.rank))
            .then(cmp16(&a.name, &b.name))
    });
    let mut out = Vec::new();
    for mut c in cats {
        c.items.sort_by(|a, b| {
            b.relevance
                .total_cmp(&a.relevance)
                .then(cmp16(&b.text, &a.text))
                .then(a.info.rank.cmp(&b.info.rank))
        });
        out.extend(c.items);
    }
    out
}

/// The prepared state of the native runners, built off the UI thread with
/// the launcher's data.
pub struct Engine {
    services: Vec<services::Service>,
    web: web::Web,
#[cfg(not(target_os = "wasi"))]
    kcm: Vec<kcm::Module>,
    mimes: Arc<crate::desktop_icons::mime::MimeDb>,
    live: std::sync::RwLock<Live>,
}

/// The sources that change while the launcher runs, re-read each time it
/// opens (`Engine::refresh`), as the runners re-read them on change.
#[derive(Default)]
struct Live {
    places: Vec<places::Entry>,
#[cfg(not(target_os = "wasi"))]
    konsole: Vec<konsole::Profile>,
#[cfg(not(target_os = "wasi"))]
    bookmarks: Vec<bookmarks::Bookmark>,
#[cfg(not(target_os = "wasi"))]
    recent: Option<recent::Recent>,
    /// Unit multipliers with the cached currency rates.
    rates: Vec<f64>,
#[cfg(not(target_os = "wasi"))]
    spell: spellcheck::Config,
#[cfg(not(target_os = "wasi"))]
    dictionary: dictionary::Config,
}

impl Live {
    fn load() -> Live {
        Live {
            places: places::load(),
#[cfg(not(target_os = "wasi"))]
            konsole: konsole::load(),
#[cfg(not(target_os = "wasi"))]
            bookmarks: bookmarks::load(),
#[cfg(not(target_os = "wasi"))]
            recent: recent::Recent::load(),
            rates: units::load(units::units()),
#[cfg(not(target_os = "wasi"))]
            spell: spellcheck::Config::load(),
#[cfg(not(target_os = "wasi"))]
            dictionary: dictionary::Config::load(),
        }
    }
}

impl Engine {
    /// `apps`: the applications KRunner's services runner sees (shown,
    /// `Type=Application`), in index order.
    pub fn new(apps: &[Arc<DesktopEntry>]) -> Engine {
#[cfg(not(target_os = "wasi"))]
        if !cfg!(test) {
            units::keep_rates_fresh();
            datetime::warm();
            keys::reload(app_names(apps.iter()));
            // Their files are read here, not at the first key typed.
            dbus::runners();
        }
        Engine {
            services: apps
                .iter()
                .filter(|e| e.url.is_none())
                .cloned()
                .map(services::Service::new)
                .collect(),
            web: web::Web::load(),
#[cfg(not(target_os = "wasi"))]
            kcm: kcm::load(),
            mimes: crate::desktop_icons::mime::MimeDb::shared(),
            live: std::sync::RwLock::new(Live::load()),
        }
    }

    /// Re-reads places, profiles, bookmarks and the activity, and asks
    /// for the global shortcuts again.
    pub fn refresh(&self) {
#[cfg(not(target_os = "wasi"))]
        if !cfg!(test) {
            keys::reload(app_names(self.services.iter().map(|s| &s.entry)));
        }
        let fresh = Live::load();
        *self.live.write().unwrap_or_else(|e| e.into_inner()) = fresh;
    }

    /// The in-process runners' matches for `query` (trimmed, non-empty),
    /// each runner gated as `RunnerManager` gates it.
    pub fn native(&self, query: &str, env: &Env) -> Vec<Match> {
        let live = self.live.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
#[cfg(not(target_os = "wasi"))]
        calculator::run(query, &mut out);
#[cfg(not(target_os = "wasi"))]
        help::run(query, || self.help(env, &live), &mut out);
#[cfg(not(target_os = "wasi"))]
        bookmarks::run(&live.bookmarks, query, &mut out);
        colors::chars(query, &mut out);
        colors::colors(query, &mut out);
#[cfg(not(target_os = "wasi"))]
        kill::run(query, &mut out);
#[cfg(not(target_os = "wasi"))]
        konsole::run(&live.konsole, query, &mut out);
        places::run(&live.places, query, &mut out);
        session::power(query, env, &mut out);
#[cfg(not(target_os = "wasi"))]
        if let Some(r) = &live.recent {
            r.run(query, &self.mimes, &mut out);
        }
        out.extend(services::run(&self.services, query));
        session::sessions(query, env, &mut out);
#[cfg(not(target_os = "wasi"))]
        if !names_a_path(query) {
            shell::run(query, &mut out);
        }
#[cfg(not(target_os = "wasi"))]
        kcm::run(&self.kcm, query, &mut out);
#[cfg(not(target_os = "wasi"))]
        keys::run(&keys::list(), query, &mut out);
        self.web.run(query, &mut out);
        #[cfg(not(target_os = "wasi"))]
        if !names_a_path(query) {
            locations::run(query, &self.mimes, &mut out);
        }
        datetime::run(query, &mut out);
        units::units().run(query, &live.rates, &mut out);
        out
    }

    /// What the Help Runner lists: the in-process runners, then the D-Bus
    /// runners.
#[cfg(not(target_os = "wasi"))]
    fn help(&self, env: &Env, live: &Live) -> Vec<help::Help> {
        let mut v = help::natives(&help::Sources {
            env,
            web: self.web.syntaxes(),
            spell: live.spell.examples(),
            define: live.dictionary.trigger().to_owned(),
        });
        v.extend(dbus::runners().iter().map(|r| r.help.clone()));
        v
    }

    /// Asks the runners that answer off the UI thread: the D-Bus runners,
    /// the calculator's helper, Software Center, Dictionary and Spell
    /// Checker.
    /// `deliver` gets each one's matches; `done` runs once all have
    /// answered. Returns whether any was asked (`done` runs either way).
#[cfg(not(target_os = "wasi"))]
    pub fn query(
        &self,
        q: &str,
        deliver: impl Fn(Vec<Match>) + Send + Sync + 'static,
        done: impl FnOnce() + Send + 'static,
    ) -> bool {
        let deliver: Arc<dyn Fn(Vec<Match>) + Send + Sync> = Arc::new(deliver);
        // The count starts at one, this call's own share, so that no runner
        // finishing early can run `done` before all are asked.
        let join = Arc::new(Join {
            left: 1.into(),
            done: std::sync::Mutex::new(Some(Box::new(done))),
        });
        let d = deliver.clone();
        let mut asked = dbus::query(q, move |m| d(m), join.part());
        let (spell, dict) = {
            let live = self.live.read().unwrap_or_else(|e| e.into_inner());
            (live.spell.clone(), live.dictionary.clone())
        };
        let spell = move |q: &str, r| spellcheck::query(&spell, q, r);
        let dict = move |q: &str, r| dictionary::query(&dict, q, r);
        let mimes = self.mimes.clone();
        let paths = move |q: &str, r| paths(&mimes, q, r);
        let runners: [&Ask; 5] = [
            &calculator::query,
            &appstream::query,
            &dict,
            &spell,
            &paths,
        ];
        for ask in runners {
            let (finish, d) = (join.part(), deliver.clone());
            let reply: worker::Reply = Box::new(move |m| {
                if !m.is_empty() {
                    d(m);
                }
                finish();
            });
            if ask(q, reply) {
                asked = true;
            } else {
                // Not asked: the reply (and its share) was dropped unrun.
                join.finish();
            }
        }
        join.finish();
        asked
    }

    /// Nothing here answers later.
    #[cfg(target_os = "wasi")]
    pub fn query(
        &self,
        _q: &str,
        _deliver: impl Fn(Vec<Match>) + Send + Sync + 'static,
        done: impl FnOnce() + Send + 'static,
    ) -> bool {
        done();
        false
    }

    /// The web shortcuts runner's offer when a finished query matched
    /// nothing.
    pub fn fallback(&self, query: &str) -> Option<Match> {
        self.web.fallback(query)
    }
}

/// The applications' names and icons, for the Global Shortcuts runner.
/// The compositor's current activity (`Event::ActivitiesChanged`), for
/// Recent Files.
pub fn set_activity(id: &str) {
    #[cfg(not(target_os = "wasi"))]
    recent::set_current(id);
    #[cfg(target_os = "wasi")]
    let _ = id;
}

#[cfg(not(target_os = "wasi"))]
fn app_names<'a>(apps: impl Iterator<Item = &'a Arc<DesktopEntry>>) -> Vec<(String, String)> {
    apps.map(|e| (e.name.clone(), e.icon.clone())).collect()
}

#[cfg(not(target_os = "wasi"))]
/// Whether `q` may name a file. Its drive may be slow to answer (asleep,
/// unplugged, over a network), so [`paths`] looks it up.
fn names_a_path(q: &str) -> bool {
    q.contains(['/', '~'])
}

#[cfg(not(target_os = "wasi"))]
/// The Shell and Locations runners for a query that names a path, off the
/// UI thread.
fn paths(mimes: &Arc<crate::desktop_icons::mime::MimeDb>, q: &str, reply: worker::Reply) -> bool {
    static WORKER: std::sync::OnceLock<worker::Worker> = std::sync::OnceLock::new();
    if !names_a_path(q) {
        return false;
    }
    let worker = WORKER.get_or_init(|| {
        let mimes = mimes.clone();
        worker::Worker::new("caelum-paths", move |_: &mut (), q| {
            let mut out = Vec::new();
            shell::run(q, &mut out);
            locations::run(q, &mimes, &mut out);
            out
        })
    });
    worker.ask(q, reply);
    true
}

#[cfg(not(target_os = "wasi"))]
type Done = std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>;
/// An off-thread runner's `query`: false when it was not asked.
#[cfg(not(target_os = "wasi"))]
type Ask = dyn Fn(&str, worker::Reply) -> bool;

/// Counts the off-thread runners still answering; the last runs `done`.
#[cfg(not(target_os = "wasi"))]
struct Join {
    left: std::sync::atomic::AtomicUsize,
    done: Done,
}

#[cfg(not(target_os = "wasi"))]
impl Join {
    /// A share in the count, to be finished once.
    fn part(self: &Arc<Self>) -> impl FnOnce() + Send + 'static {
        self.left.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let join = self.clone();
        move || join.finish()
    }

    fn finish(&self) {
        if self.left.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1
            && let Some(f) = self.done.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            f();
        }
    }
}

/// The ordered results for a query from all matches so far. Software
/// Center offers nothing to install once something can run (its check of
/// the matches for an `exec://` id).
pub fn results(mut all: Vec<Match>) -> Vec<Match> {
    if all.iter().any(|m| m.id.starts_with("exec://")) {
        all.retain(|m| m.info.rank != rank::APPSTREAM);
    }
    order(merge(all))
}

#[cfg(test)]
mod tests {
    use super::*;

    static WEAK: RunnerInfo = RunnerInfo {
        rank: 18,
        name: "Command Line",
        unique: true,
        weak: true,
    };
    static STRONG: RunnerInfo = RunnerInfo {
        rank: 16,
        name: "Applications",
        unique: true,
        weak: false,
    };
    static OTHER: RunnerInfo = RunnerInfo {
        rank: 20,
        name: "System Settings",
        unique: false,
        weak: false,
    };
    static FILES: RunnerInfo = RunnerInfo {
        rank: 101,
        name: "File Search",
        unique: true,
        weak: true,
    };

    fn m(info: &'static RunnerInfo, id: &str, text: &str, cat: u8, rel: f64) -> Match {
        Match {
            info,
            id: id.into(),
            text: text.into(),
            subtext: String::new(),
            icon: String::new(),
            category: String::new(),
            category_relevance: cat,
            relevance: rel,
            run: Run::Open(String::new()),
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
        }
    }

    /// Software Center stays out once something can run.
    #[test]
    fn kconfig_values() {
        for (raw, want) in [
            ("plain", "plain"),
            ("a\\sb\\tc\\\\d", "a b\tc\\d"),
            ("x\\;y\\,z", "x\\;y\\,z"),
            ("\\x41\\x4aB", "AJB"),
            ("\\xZZq", "xq"),
            ("ab\\", "ab"),
            ("ab\\x4", "abx"),
            // An unknown escape stops in place: the regex survives, and
            // what was already compacted shows twice.
            ("^\\d+$", "^\\d+$"),
            ("\\sx\\q", " x\\\\q"),
        ] {
            assert_eq!(kconfig_unescape(raw), want, "{raw}");
        }
    }

    #[test]
    fn nothing_to_install_when_something_runs() {
        static APPSTREAM: RunnerInfo = RunnerInfo {
            rank: rank::APPSTREAM,
            name: "Software Center",
            unique: false,
            weak: false,
        };
        let get = m(
            &APPSTREAM,
            "org.gimp.GIMP",
            "Get GIMP\u{2026}",
            cr::LOWEST,
            0.7,
        );
        let r = results(vec![get.clone(), m(&OTHER, "x", "Display", cr::LOW, 0.8)]);
        assert_eq!(r.len(), 2);
        let r = results(vec![
            get,
            m(&STRONG, "exec:///usr/bin/gimp", "GIMP", cr::MODERATE, 1.0),
        ]);
        assert_eq!(
            r.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["GIMP"]
        );
    }

    #[test]
    fn strong_beats_weak_in_either_order() {
        let a = m(
            &STRONG,
            "exec:///usr/bin/konsole",
            "Konsole",
            cr::MODERATE,
            5.0,
        );
        let b = m(
            &WEAK,
            "exec:///usr/bin/konsole",
            "Run konsole",
            cr::HIGHEST,
            0.7,
        );
        for v in [vec![a.clone(), b.clone()], vec![b, a]] {
            let r = results(v);
            assert_eq!(r.len(), 1);
            assert_eq!(r[0].text, "Konsole");
        }
    }

    #[test]
    fn categories_then_relevance_then_text_descending() {
        let v = vec![
            m(&OTHER, "x", "Display", cr::LOW, 0.8),
            m(&OTHER, "y", "Desktop", cr::LOW, 0.8),
            m(&FILES, "file:///a", "notes.txt", cr::HIGH, 0.75),
            m(&STRONG, "exec://a", "Dolphin", cr::MODERATE, 100.0),
            m(&OTHER, "z", "Default Applications", cr::HIGH, 0.9),
        ];
        let r: Vec<String> = results(v).into_iter().map(|m| m.text).collect();
        // Applications first (favourite); File Search (High) and System
        // Settings (High, from "Default Applications") tie on category
        // relevance: the lower runner rank first. Equal relevance: Z to A.
        assert_eq!(
            r,
            [
                "Dolphin",
                "Default Applications",
                "Display",
                "Desktop",
                "notes.txt"
            ]
        );
    }
}
