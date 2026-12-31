//! `notifications`: the notification server's popups and history
//! (Plasma's `org.kde.plasma.notifications`), and applications' progress.
//!
//! The servers ([`server`] for notifications, [`jobs`] for KDE's job
//! views) run on the bus thread and hand each call here. Popups are layer
//! surfaces of their own, opened when shown and closed when they expire or
//! are dismissed; each is measured in the panel's layout pass
//! first, so it opens at its exact height (N2), and a running job's popup
//! is measured again only when something that sets its height changes
//! (notification-jobs NJ2). One timer per popup closes it; its countdown
//! ring repaints itself only when its arc changes (N3). The history lives
//! in the tray popup, grouped by application, with Do Not Disturb and the
//! unread badge; while jobs run the icon shows their progress ring.
//!
//! What pops up and what is kept follows the user's Notifications
//! settings ([`policy`], kept live by [`settings`]).

pub mod card;
pub mod jobs;
pub mod policy;
pub mod server;
pub mod settings;

use super::cell::{Cell as PressCell, Press};
use super::icon::{self, Icon};
use super::{Category, ItemContext, ItemCx, ItemView, Status, TrayItem};
use crate::bus::{self, Task};
use crate::widget::Msg;
use caelum_config::Edge;
use caelum_config::notifications::{Notifications as Settings, PopupPosition};
use caelum_ipc::Event;
use card::{Clamp, Countdown, Flow, Hover, Measure, Pie, Ring};
use jobs::{Ask, Job, JobMsg, JobState};
use server::{Closed, Note, Picture, ServerMsg, Urgency};
use std::any::Any;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::{Anchor, KeyboardMode, Layer, LayerOptions, WindowId};

/// Kirigami's grid unit at the user's font size; Plasma sizes popups in it.
const GRID: f32 = 18.0;
/// Kirigami's `smallSpacing`: centred popups' spacing.
const SMALL_SPACING: f32 = 4.0;
/// `popupEdgeDistance: gridUnit * 2`.
const EDGE: f32 = GRID * 2.0;
/// `popupMaximumScreenFill`.
const MAX_FILL: f32 = 0.8;
const HISTORY_CAP: usize = 200;
const PICTURE: f32 = 48.0;
/// Measuring retries (16 ms apart) before falling back to an estimate.
const MEASURE_TRIES: u8 = 30;
/// Cards measured in one layout of the panel.
const MEASURE_AT_ONCE: usize = 4;
/// A history group shows this many before "Show N More" (`groupLimit`).
const GROUP_LIMIT: usize = 2;
/// `JobsModelPrivate::requestView`: a view asked for at once shows after
/// 50 ms (or with its first heading, or when it ends); any other after
/// 500 ms, so quick jobs never show.
const SHOW_IMMEDIATE: Duration = Duration::from_millis(50);
const SHOW_DELAYED: Duration = Duration::from_millis(500);
/// `JobPrivate::kill`: an application gets 2 s to honour a cancel.
const KILL_WAIT: Duration = Duration::from_secs(2);

pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(Notifications::new(cx.config.notifications.clone()))
}

/// What a popup or a history entry shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Id {
    Note(u32),
    Job(u32),
}

struct Record {
    note: Arc<Note>,
    picture: Option<Image>,
    at: Instant,
    /// Kept after its popup: not transient, and the history takes it.
    in_history: bool,
    /// Its popup timed out; non-resident actions no longer work.
    expired: bool,
    /// The sender's desktop entry as the app index knows it ("" if none).
    entry: String,
    /// It can be configured at all (else it falls under `@other`).
    configurable: bool,
    /// It arrived in Do Not Disturb without a popup: kept whatever the
    /// rules say, so nothing is lost.
    quiet: bool,
}

struct JobRec {
    job: Job,
    /// Past its show delay; before that only the server knows it.
    shown: bool,
    immediate: bool,
    /// Created, and again when it ends (`Job::resetUpdated`).
    at: Instant,
    /// Minimized from the popups into the history.
    dismissed: bool,
    /// Its popup timed out.
    expired: bool,
    /// Details open.
    expanded: bool,
    /// The generation of the 2 s timer after a cancel.
    cancel: Option<u64>,
}

struct Popup {
    id: Id,
    /// Measured card height; 0 until measured.
    height: Rc<Cell<f32>>,
    remeasure: bool,
    tries: u8,
    window: Option<WindowId>,
    margin: i32,
    opened_h: f32,
    /// `None`: never expires.
    timeout: Option<Duration>,
    countdown: Option<Countdown>,
    /// Expiry timers carry this; a stale one is ignored.
    generation: u64,
    hovered: bool,
    reply: String,
    /// What a job card's height depends on (NJ2).
    key: u64,
}

/// The item's own messages.
enum NMsg {
    /// Whether the server owns `org.freedesktop.Notifications`.
    Owner(bool),
    Place,
    Expire(Id, u64),
    Hover(Id, bool),
    Press(u32, Press),
    Close(Id),
    Invoke(u32, String),
    ReplyText(u32, String),
    ReplySend(u32),
    ToggleDnd,
    ClearAll,
    ShowJob(u32),
    KillTimeout(u32, u64),
    JobAsk(u32, Ask),
    Details(u32),
    /// Minimize a running job's popup into the history, or bring it back.
    Dismiss(u32, bool),
    /// Open a file or folder, with this application when known.
    Open(String, Option<String>),
    /// A press on a job's destination: a left one opens it.
    Link(String, Press),
    /// System Settings saved `plasmanotifyrc`.
    PlasmaChanged,
    /// "Show N More" / "Show Fewer" on a history group.
    Group(String),
    CloseGroup(String),
}

/// Settings read off the UI thread.
struct Loaded(Option<Settings>);

pub struct Notifications {
    settings: Settings,
    records: Vec<Record>,
    jobs: Vec<JobRec>,
    /// In stacking order from the screen edge: critical, jobs, normal,
    /// low (Plasma's `sortScore`), oldest first within each.
    popups: Vec<Popup>,
    /// A [`NMsg::Place`] is on its way.
    placing: bool,
    /// The history was opened from the panel: the bell stays there until it
    /// closes, though nothing is unread any more, instead of leaving the
    /// next icon under the pointer.
    kept: bool,
    unread: u32,
    /// When the history was last closed; newer entries are unread.
    last_read: Instant,
    dnd: bool,
    inhibited: bool,
    /// A fullscreen window has focus / screens are mirrored, as last
    /// changed: turning Do Not Disturb off clears them until they change.
    fullscreen: bool,
    mirrored: bool,
    /// What `fullscreen` and `mirrored` were computed from last.
    focus_seen: Option<(Option<u64>, bool)>,
    mirror_seen: Option<bool>,
    /// Notifications whose popups the filter hid (Do Not Disturb, the
    /// settings): they come back when it allows them again.
    hidden: Vec<u32>,
    owner: Option<bool>,
    generation: u64,
    server: Option<Task<()>>,
    job_server: Option<Task<()>>,
    watch: Option<Task<()>>,
    /// History groups opened with "Show N More".
    open_groups: HashSet<String>,
    /// The panel's edge, seen when the panel lays the item out.
    edge: Cell<Edge>,
    places: OnceCell<Vec<jobs::Place>>,
    notifyrc: RefCell<HashMap<String, bool>>,
    /// Applications already recorded as seen this session.
    seen: HashSet<String>,
}

impl Notifications {
    fn new(settings: Settings) -> Notifications {
        Notifications {
            settings,
            records: Vec::new(),
            jobs: Vec::new(),
            popups: Vec::new(),
            placing: false,
            kept: false,
            unread: 0,
            last_read: Instant::now(),
            dnd: false,
            inhibited: false,
            fullscreen: false,
            mirrored: false,
            focus_seen: None,
            mirror_seen: None,
            hidden: Vec::new(),
            owner: None,
            generation: 0,
            server: None,
            job_server: None,
            watch: None,
            open_groups: HashSet::new(),
            edge: Cell::new(Edge::Bottom),
            places: OnceCell::new(),
            notifyrc: RefCell::new(HashMap::new()),
            seen: HashSet::new(),
        }
    }

    fn record(&self, id: u32) -> Option<&Record> {
        self.records.iter().find(|r| r.note.id == id)
    }

    fn job(&self, id: u32) -> Option<&JobRec> {
        self.jobs.iter().find(|j| j.job.id == id)
    }

    fn job_mut(&mut self, id: u32) -> Option<&mut JobRec> {
        self.jobs.iter_mut().find(|j| j.job.id == id)
    }

    /// Do Not Disturb (`Globals.qml checkInhibition`): the switch,
    /// applications' inhibitions (screen sharing among them), a focused
    /// fullscreen window, mirrored screens.
    fn quiet(&self) -> bool {
        let d = &self.settings.do_not_disturb;
        self.dnd
            || self.inhibited
            || (d.when_fullscreen && self.fullscreen)
            || (d.when_screens_mirrored && self.mirrored)
    }

    fn default_timeout(&self) -> Duration {
        Duration::from_millis(self.settings.popup_timeout_ms.max(1) as u64)
    }

    fn places(&self) -> &[jobs::Place] {
        self.places.get_or_init(jobs::load_places)
    }

    /// The sender's desktop entry as the app index knows it, and whether
    /// the entry is one the menus show (`Notification::Private::
    /// processHints`: an unknown entry is dropped). `None`: not known, or
    /// the index has not loaded yet (the hint is then taken as it is).
    fn resolve(hint: &str) -> (String, Option<bool>) {
        let hint = hint.trim_end_matches(".desktop");
        if hint.is_empty() {
            return (String::new(), None);
        }
        let Some(index) = crate::apps::try_index() else {
            return (hint.to_owned(), None);
        };
        let found = index
            .get(&format!("{hint}.desktop"))
            .or_else(|| index.get(&format!("{}.desktop", hint.to_lowercase())));
        match found {
            Some(e) => (
                e.id.trim_end_matches(".desktop").to_owned(),
                Some(!e.no_display),
            ),
            None => (String::new(), None),
        }
    }

    fn notifyrc_has_events(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        *self
            .notifyrc
            .borrow_mut()
            .entry(name.to_owned())
            .or_insert_with(|| settings::notifyrc_has_events(name))
    }

    fn note_behavior(&self, r: &Record) -> policy::Behavior {
        policy::behavior(
            &self.settings,
            &r.entry,
            r.configurable,
            &r.note.notify_rc,
            false,
        )
    }

    fn job_behavior(&self, j: &Job) -> policy::Behavior {
        policy::behavior(&self.settings, &j.desktop_entry, true, "", true)
    }

    /// Whether the history shows it now (the settings may have changed
    /// since it arrived, and apply at once, as in Plasma).
    fn note_in_history(&self, r: &Record) -> bool {
        r.in_history
            && policy::history(
                &self.settings,
                self.note_behavior(r),
                r.quiet,
                r.note.urgency,
            )
    }

    fn job_in_history(&self, j: &JobRec) -> bool {
        j.shown
            && policy::history(
                &self.settings,
                self.job_behavior(&j.job),
                false,
                Urgency::Normal,
            )
    }

    fn notify(&mut self, note: Note, cx: &mut ItemCx) {
        let id = note.id;
        let (entry, service) = Self::resolve(&note.desktop_entry);
        let configurable = note.settings.is_some()
            || self.notifyrc_has_events(&note.notify_rc)
            || service.unwrap_or(!entry.is_empty());
        let picture = match &note.picture {
            Some(Picture::Pixels(img)) => Some(img.clone()),
            // Resolved now, so the measured card keeps its size; the
            // server has just loaded it ([`server::in_order`]), unless its
            // file does not answer.
            Some(Picture::Icon(name)) => crate::icons::soon(name, PICTURE as u32),
            None => None,
        };
        let mut r = Record {
            note: Arc::new(note),
            picture,
            at: Instant::now(),
            in_history: false,
            expired: false,
            entry,
            configurable,
            quiet: false,
        };
        let b = self.note_behavior(&r);
        let quiet = self.quiet();
        let pops = policy::popup(&self.settings, b, quiet, r.note.urgency);
        r.quiet = quiet && !pops;
        r.in_history =
            !r.note.transient && policy::history(&self.settings, b, r.quiet, r.note.urgency);
        let keep = r.in_history;
        let timeout = policy::note_timeout(
            r.note.urgency == Urgency::Critical,
            r.note.timeout,
            !r.note.urls.is_empty(),
            self.default_timeout(),
        );
        // Plasma lists the applications it showed a popup for on the
        // Notifications page (`registerKnownApplication`).
        if pops
            && service == Some(true)
            && r.note.notify_rc.is_empty()
            && self.seen.insert(r.entry.clone())
        {
            let e = r.entry.clone();
            cx.spawn(move || {
                let home = caelum_config::paths::config_home();
                let dirs = caelum_config::notifications::config_dirs();
                if let Err(err) = settings::register_seen(&home, &dirs, &e) {
                    eprintln!("caelum-shell: plasmanotifyrc: {err}");
                }
            });
        }
        match self.records.iter_mut().find(|x| x.note.id == id) {
            Some(x) => *x = r,
            None => {
                self.records.push(r);
                if keep {
                    self.unread += 1;
                }
                let kept = self.records.iter().filter(|r| r.in_history).count();
                if kept > HISTORY_CAP
                    && let Some(i) = self.records.iter().position(|r| r.in_history && r.expired)
                {
                    self.records.remove(i);
                }
            }
        }
        if pops {
            // A popup that appears plays the notification's sound hint
            // (`Notifications::playSoundHint`); one replaced in place doesn't.
            if !self.popups.iter().any(|p| p.id == Id::Note(id))
                && let Some(r) = self.record(id)
            {
                crate::sound::play_note(&r.note.sound);
            }
            self.show_popup(Id::Note(id), timeout, cx);
        } else {
            // A replaced notification that may no longer pop up.
            self.drop_popup(Id::Note(id), cx);
        }
    }

    /// `sortScore`: critical 3, jobs 2, normal 1, low 0.
    fn score(&self, id: Id) -> u8 {
        match id {
            Id::Job(_) => 2,
            Id::Note(n) => match self.record(n).map(|r| r.note.urgency) {
                Some(Urgency::Critical) => 3,
                Some(Urgency::Low) => 0,
                _ => 1,
            },
        }
    }

    /// Adds a popup at its place in the stack, or restarts one shown
    /// already (measured again, its timeout from the start).
    fn show_popup(&mut self, id: Id, timeout: Option<Duration>, cx: &mut ItemCx) {
        let key = self.height_key(id);
        match self.popups.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.remeasure = true;
                p.tries = 0;
                p.height.set(0.0);
                p.timeout = timeout;
                p.countdown = None;
                p.key = key;
            }
            None => {
                let s = self.score(id);
                let at = self
                    .popups
                    .iter()
                    .position(|p| self.score(p.id) < s)
                    .unwrap_or(self.popups.len());
                self.popups.insert(
                    at,
                    Popup {
                        id,
                        height: Rc::new(Cell::new(0.0)),
                        remeasure: true,
                        tries: 0,
                        window: None,
                        margin: 0,
                        opened_h: 0.0,
                        timeout,
                        countdown: None,
                        generation: 0,
                        hovered: false,
                        reply: String::new(),
                        key,
                    },
                );
            }
        }
        self.place_soon(Duration::ZERO, cx);
    }

    /// Where popups go (`Globals.qml popupLocation`): `(top, side)` with
    /// side -1 left, 0 centred, 1 right. Close to the widget follows the
    /// panel's edge, at the tray's end of a top or bottom panel (the tray
    /// sits at the right end) and at the bottom of a side panel.
    fn location(&self) -> (bool, i8) {
        match self.settings.popup_position {
            PopupPosition::CloseToWidget => match self.edge.get() {
                Edge::Top => (true, 1),
                Edge::Bottom => (false, 1),
                Edge::Left => (false, -1),
                Edge::Right => (false, 1),
            },
            PopupPosition::TopLeft => (true, -1),
            PopupPosition::TopCenter => (true, 0),
            PopupPosition::TopRight => (true, 1),
            PopupPosition::BottomLeft => (false, -1),
            PopupPosition::BottomCenter => (false, 0),
            PopupPosition::BottomRight => (false, 1),
        }
    }

    /// `popupWidth`: 22 grid units centred, else 18.
    fn popup_w(&self) -> f32 {
        if self.location().1 == 0 {
            GRID * 22.0
        } else {
            GRID * 18.0
        }
    }

    /// Places the popups after `delay`, once for everything that changes
    /// until then: clearing the history opened and closed the popups below
    /// for every one it took away.
    fn place_soon(&mut self, delay: Duration, cx: &mut ItemCx) {
        if !self.placing {
            self.placing = true;
            cx.after(delay, NMsg::Place);
        }
    }

    /// Opens, moves or closes popup surfaces to match the stack: the first
    /// nearest the edge, `EDGE` from it, spaced as Plasma spaces them, at
    /// most `MAX_FILL` of the screen and `⌈h / 4 grid⌉` popups, always one.
    fn place(&mut self, cx: &mut ItemCx) {
        let screen_h = cx
            .desktop()
            .outputs
            .iter()
            .find(|o| o.enabled)
            .map(|o| o.work_area.h as f32)
            .filter(|h| *h > 0.0)
            .unwrap_or(1080.0);
        let limit = (screen_h / (GRID * 4.0)).ceil().max(1.0) as usize;
        let (top, side) = self.location();
        let width = self.popup_w();
        let spacing = if side == 0 { SMALL_SPACING } else { GRID };
        let now = Instant::now();
        let mut y = EDGE;
        let mut waiting = false;
        for i in 0..self.popups.len() {
            let next_gen = self.generation + 1;
            let p = &mut self.popups[i];
            if p.remeasure {
                if p.height.get() <= 0.0 {
                    p.tries += 1;
                    if p.tries <= MEASURE_TRIES {
                        waiting = true;
                        break;
                    }
                    p.height.set(estimate_height());
                }
                p.remeasure = false;
            }
            let h = p.height.get();
            if i > 0 && (i >= limit || y + h > screen_h * MAX_FILL) {
                // No room yet: it waits, unmapped, for the ones before it.
                for q in &mut self.popups[i..] {
                    if let Some(w) = q.window.take() {
                        cx.close_surface(w);
                    }
                }
                break;
            }
            let m = y.round() as i32;
            if p.window.is_none() || p.margin != m || (p.opened_h - h).abs() > 0.5 {
                if let Some(w) = p.window.take() {
                    cx.close_surface(w);
                }
                p.window = Some(cx.open_surface(popup_options(p.id, top, side, m, width, h)));
                p.margin = m;
                p.opened_h = h;
            }
            if p.countdown.is_none()
                && let Some(t) = p.timeout
            {
                p.countdown = Some(Countdown::Until(now + t));
                p.generation = next_gen;
                self.generation = next_gen;
                cx.after(t, NMsg::Expire(p.id, next_gen));
            }
            y += h + spacing;
        }
        if waiting {
            self.place_soon(Duration::from_millis(16), cx);
        }
    }

    /// Closes every popup surface and measures and places them again (the
    /// position or width changed).
    fn replace_all(&mut self, cx: &mut ItemCx) {
        for p in &mut self.popups {
            if let Some(w) = p.window.take() {
                cx.close_surface(w);
            }
            p.remeasure = true;
            p.tries = 0;
            p.height.set(0.0);
        }
        self.place_soon(Duration::ZERO, cx);
    }

    fn drop_popup(&mut self, id: Id, cx: &mut ItemCx) {
        if let Some(i) = self.popups.iter().position(|p| p.id == id) {
            let p = self.popups.remove(i);
            if let Some(w) = p.window {
                cx.close_surface(w);
            }
            self.place_soon(Duration::ZERO, cx);
        }
    }

    /// Closes a notification for good (dismissed, or closed by its app).
    fn close(&mut self, id: u32, reason: Closed, cx: &mut ItemCx) {
        if self.forget(id, cx) {
            server::emit_closed(id, reason);
        }
    }

    /// Drops the notification and its popup; returns whether it was known.
    fn forget(&mut self, id: u32, cx: &mut ItemCx) -> bool {
        let known = self.record(id).is_some();
        self.records.retain(|r| r.note.id != id);
        self.drop_popup(Id::Note(id), cx);
        known
    }

    /// The close button: a notification closes; a job that ended goes
    /// (`JobsModel::close`).
    fn close_id(&mut self, id: Id, cx: &mut ItemCx) {
        match id {
            Id::Note(n) => self.close(n, Closed::Dismissed, cx),
            Id::Job(j) => {
                if self.job(j).is_some_and(|r| !r.job.running()) {
                    self.remove_job(j, cx);
                }
            }
        }
    }

    fn expire(&mut self, id: Id, cx: &mut ItemCx) {
        let n = match id {
            Id::Note(n) => n,
            Id::Job(j) => {
                // `JobsModel::expire`: out of the popups, still in history.
                if let Some(r) = self.job_mut(j) {
                    r.expired = true;
                }
                return self.drop_popup(id, cx);
            }
        };
        let Some(r) = self.records.iter_mut().find(|r| r.note.id == n) else {
            return self.drop_popup(id, cx);
        };
        let resident = r.note.resident;
        if r.in_history {
            r.expired = !resident;
        } else {
            self.records.retain(|r| r.note.id != n);
        }
        self.drop_popup(id, cx);
        if !resident {
            server::emit_closed(n, Closed::Expired);
        }
    }

    /// An action (or the default one) was chosen.
    /// The application hears of it after an activation token, and of the
    /// close after the action ([`server::emit_action`]).
    fn invoke(&mut self, id: u32, key: &str, cx: &mut ItemCx) {
        let Some(r) = self.record(id) else { return };
        let resident = r.note.resident;
        server::emit_action(id, key, (!resident).then_some(Closed::Dismissed));
        if !resident {
            self.forget(id, cx);
        }
    }

    fn pause(&mut self, id: Id, paused: bool, cx: &mut ItemCx) {
        let next_gen = self.generation + 1;
        let Some(p) = self.popups.iter_mut().find(|p| p.id == id) else {
            return;
        };
        let now = Instant::now();
        match (paused, p.countdown) {
            (true, Some(Countdown::Until(t))) => {
                p.countdown = Some(Countdown::Paused(t.saturating_duration_since(now)));
                p.generation = next_gen;
                self.generation = next_gen;
            }
            (false, Some(Countdown::Paused(left))) => {
                p.countdown = Some(Countdown::Until(now + left));
                p.generation = next_gen;
                self.generation = next_gen;
                cx.after(left, NMsg::Expire(id, next_gen));
            }
            _ => {}
        }
    }

    /// Runs `f`, then re-filters the popups if Do Not Disturb changed.
    fn quiet_change(&mut self, cx: &mut ItemCx, f: impl FnOnce(&mut Self)) {
        let was = self.quiet();
        f(self);
        if self.quiet() != was {
            self.refilter(cx);
            crate::sound::set_quiet(self.quiet());
        }
    }

    /// Applies the popup filter to what is open, as Plasma's popup model
    /// does when Do Not Disturb or the settings change: popups it no longer
    /// allows close (their notifications stay in the history) and come
    /// back, with a fresh timeout, once it allows them again, unless they
    /// were closed meanwhile; jobs' popups follow it both ways. What
    /// arrived during Do Not Disturb never had a popup and gets none.
    fn refilter(&mut self, cx: &mut ItemCx) {
        let quiet = self.quiet();
        let allowed = |me: &Self, r: &Record| {
            policy::popup(&me.settings, me.note_behavior(r), quiet, r.note.urgency)
        };
        let hide: Vec<u32> = self
            .popups
            .iter()
            .filter_map(|p| match p.id {
                Id::Note(n) => self.record(n).filter(|r| !allowed(self, r)).map(|_| n),
                Id::Job(_) => None,
            })
            .collect();
        for n in hide {
            self.drop_popup(Id::Note(n), cx);
            self.hidden.push(n);
        }
        for n in std::mem::take(&mut self.hidden) {
            let Some(r) = self.record(n).filter(|r| !r.expired) else {
                continue;
            };
            if !allowed(self, r) {
                self.hidden.push(n);
                continue;
            }
            let timeout = policy::note_timeout(
                r.note.urgency == Urgency::Critical,
                r.note.timeout,
                !r.note.urls.is_empty(),
                self.default_timeout(),
            );
            self.show_popup(Id::Note(n), timeout, cx);
        }
        let jobs: Vec<u32> = self.jobs.iter().map(|j| j.job.id).collect();
        for id in jobs {
            self.job_popup(id, false, cx);
        }
    }

    // -- Jobs ---------------------------------------------------------------

    fn job_msg(&mut self, m: &JobMsg, cx: &mut ItemCx) {
        match m {
            JobMsg::New {
                job,
                immediate,
                v1,
                process,
            } => self.job_new((**job).clone(), *immediate, *v1, process, cx),
            JobMsg::Update(id, u) => self.job_update(*id, u, cx),
            JobMsg::Terminate(id, code, text) => self.job_terminate(*id, *code, text, cx),
        }
    }

    /// The application's name and icon (`JobsModelPrivate::requestView`):
    /// V1 names a desktop file (or `org.kde.<name>`) whose name and icon
    /// win; V2's hints win and its entry fills the gaps; the process name
    /// is the last resort.
    fn job_new(&mut self, mut job: Job, immediate: bool, v1: bool, process: &str, cx: &mut ItemCx) {
        if let Some(index) = crate::apps::try_index() {
            if v1 {
                let n = job.app_name.clone();
                let e = index
                    .get(&format!("{n}.desktop"))
                    .or_else(|| index.get(&format!("org.kde.{n}.desktop")));
                if let Some(e) = e {
                    job.desktop_entry = e.id.trim_end_matches(".desktop").to_owned();
                    job.app_name = e.name.clone();
                    job.app_icon = e.icon.clone();
                }
            } else if let Some(e) = (!job.desktop_entry.is_empty())
                .then(|| index.get(&format!("{}.desktop", job.desktop_entry)))
                .flatten()
            {
                if job.app_name.is_empty() {
                    job.app_name = e.name.clone();
                }
                if job.app_icon.is_empty() {
                    job.app_icon = e.icon.clone();
                }
            }
        }
        if job.app_name.is_empty() {
            job.app_name = process.to_owned();
        }
        let id = job.id;
        let show_now = immediate && !job.summary.is_empty();
        self.jobs.push(JobRec {
            job,
            shown: false,
            immediate,
            at: Instant::now(),
            dismissed: false,
            expired: false,
            expanded: false,
            cancel: None,
        });
        if show_now {
            self.job_show(id, cx);
        } else {
            let delay = if immediate {
                SHOW_IMMEDIATE
            } else {
                SHOW_DELAYED
            };
            cx.after(delay, NMsg::ShowJob(id));
        }
    }

    fn job_update(&mut self, id: u32, u: &jobs::Update, cx: &mut ItemCx) {
        let Some(r) = self.job_mut(id) else { return };
        r.job.apply(u);
        if !r.shown {
            if r.immediate && !r.job.summary.is_empty() {
                self.job_show(id, cx);
            }
            return;
        }
        self.job_changed(id, cx);
    }

    /// Measures the job's popup again when its height can have changed
    /// (NJ2); anything else only repaints.
    fn job_changed(&mut self, id: u32, cx: &mut ItemCx) {
        let key = self.height_key(Id::Job(id));
        if let Some(p) = self.popups.iter_mut().find(|p| p.id == Id::Job(id))
            && p.key != key
        {
            p.key = key;
            p.remeasure = true;
            p.tries = 0;
            p.height.set(0.0);
            self.place_soon(Duration::ZERO, cx);
        }
    }

    fn job_show(&mut self, id: u32, cx: &mut ItemCx) {
        let Some(r) = self.job_mut(id) else { return };
        if r.shown {
            return;
        }
        if r.job.state == JobState::Stopped {
            // It ended before it was worth showing.
            return self.remove_job(id, cx);
        }
        r.shown = true;
        self.job_popup(id, true, cx);
    }

    /// Shows the job's popup as the filters allow, or hides it. `restart`:
    /// a popup already shown starts over (measured, its timeout anew).
    fn job_popup(&mut self, id: u32, restart: bool, cx: &mut ItemCx) {
        let Some(r) = self.job(id) else { return };
        let b = self.job_behavior(&r.job);
        let wanted = r.shown
            && !r.dismissed
            && !r.expired
            && policy::popup(&self.settings, b, self.quiet(), Urgency::Normal);
        if !wanted {
            return self.drop_popup(Id::Job(id), cx);
        }
        if !restart && self.popups.iter().any(|p| p.id == Id::Job(id)) {
            return;
        }
        let timeout = policy::job_timeout(
            !r.job.running(),
            r.job.error != 0,
            self.settings.jobs.permanent_popups,
            self.default_timeout(),
        );
        self.show_popup(Id::Job(id), timeout, cx);
    }

    fn job_terminate(&mut self, id: u32, code: Option<u32>, text: &str, cx: &mut ItemCx) {
        let Some(r) = self.job_mut(id) else { return };
        if !r.shown {
            if !r.immediate {
                return self.remove_job(id, cx);
            }
            // Shown as it stops (`requestShow` before the state changes).
            r.shown = true;
        }
        if let Some(c) = code {
            r.job.error = c;
        }
        r.job.error_text = text.to_owned();
        r.job.state = JobState::Stopped;
        self.job_finish(id, cx);
    }

    /// `JobPrivate::finish`: a cancelled job, or a transient one that
    /// succeeded, goes without a trace; any other pops up again as
    /// finished or failed.
    fn job_finish(&mut self, id: u32, cx: &mut ItemCx) {
        let Some(r) = self.job_mut(id) else { return };
        let e = r.job.error;
        if e == jobs::ERR_USER_CANCELED || (e == 0 && r.job.transient) {
            return self.remove_job(id, cx);
        }
        r.cancel = None;
        r.at = Instant::now();
        r.dismissed = false;
        r.expanded = false;
        self.job_popup(id, true, cx);
    }

    fn remove_job(&mut self, id: u32, cx: &mut ItemCx) {
        self.jobs.retain(|j| j.job.id != id);
        self.drop_popup(Id::Job(id), cx);
    }

    /// What a card's height depends on (NJ2): for a job, its heading,
    /// text, state, buttons, details and what it can open; the percentage,
    /// speed and time left only repaint.
    fn height_key(&self, id: Id) -> u64 {
        let Id::Job(j) = id else { return 0 };
        let Some(r) = self.job(j) else { return 0 };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let job = &r.job;
        job.heading().hash(&mut h);
        job.text(self.places()).hash(&mut h);
        (job.state, job.killable, job.suspendable, job.has_details()).hash(&mut h);
        job.effective_dest().hash(&mut h);
        r.expanded.hash(&mut h);
        if r.expanded {
            job.details().hash(&mut h);
        }
        h.finish()
    }

    /// The running jobs the tray counts (`JobAggregator`): their number,
    /// the mean of their percentages (NJ3, clamped), and their heading
    /// when they all share one.
    fn aggregate(&self) -> Option<(usize, u32, String)> {
        let running: Vec<&Job> = self
            .jobs
            .iter()
            .filter(|j| j.job.running() && self.job_in_history(j))
            .map(|j| &j.job)
            .collect();
        let first = running.first()?;
        let n = running.len();
        let sum: u64 = running.iter().map(|j| j.percent.min(100) as u64).sum();
        let common = if running.iter().all(|j| j.summary == first.summary) {
            first.summary.clone()
        } else {
            String::new()
        };
        Some((n, (sum / n as u64) as u32, common))
    }

    // -- Settings -------------------------------------------------------------

    fn apply_settings(&mut self, s: Settings, cx: &mut ItemCx) {
        if s == self.settings {
            return;
        }
        if let Some(path) = settings::config_path() {
            let stored = s.clone();
            cx.spawn(move || {
                if let Err(e) = settings::store(&path, &stored) {
                    eprintln!("caelum-shell: notifications settings: {e}");
                }
            });
        }
        let old = std::mem::replace(&mut self.settings, s);
        self.refilter(cx);
        if old.popup_position != self.settings.popup_position {
            self.replace_all(cx);
        }
        if old.jobs.in_notifications != self.settings.jobs.in_notifications {
            if self.settings.jobs.in_notifications {
                self.start_jobs(cx);
            } else {
                // Applications show their own progress windows again.
                self.job_server = None;
                bus::spawn(jobs::release()).detach();
                let ids: Vec<u32> = self.jobs.iter().map(|j| j.job.id).collect();
                for id in ids {
                    self.remove_job(id, cx);
                }
            }
        }
    }

    fn start_jobs(&mut self, cx: &mut ItemCx) {
        let p = cx.proxy();
        self.job_server = Some(bus::spawn(async move {
            jobs::run(move |m| p.send(m)).await;
        }));
    }

    /// The switch and the middle click: on, or off from every source
    /// (`revokeInhibitions`): applications' inhibitions are dropped, and
    /// a fullscreen window or mirrored screens count again only after
    /// they change.
    fn toggle_dnd(&mut self, cx: &mut ItemCx) {
        self.quiet_change(cx, |me| {
            if me.quiet() {
                me.dnd = false;
                me.fullscreen = false;
                me.mirrored = false;
                if me.inhibited {
                    me.inhibited = false;
                    server::revoke();
                }
            } else {
                me.dnd = true;
            }
        });
    }

    // -- Views ----------------------------------------------------------------

    /// The header's application icon: the desktop entry's, else the given
    /// icon, else the bell. Fixed in size, so loading never moves the
    /// layout.
    fn app_icon(&self, entry: &str, fallback: &str) -> Option<Image> {
        let size = 16;
        let from_entry = (!entry.is_empty())
            .then(crate::apps::try_index)
            .flatten()
            .and_then(|i| {
                let e = i
                    .get(&format!("{}.desktop", entry.trim_end_matches(".desktop")))
                    .or_else(|| i.for_app_id(entry))?;
                Some(e.icon.clone())
            });
        let names = [
            from_entry.as_deref().unwrap_or(""),
            fallback,
            "preferences-desktop-notification-bell",
        ];
        for n in names.into_iter().filter(|n| !n.is_empty()) {
            // A name still loading draws space rather than the next choice.
            match n.starts_with('/') {
                true => match icon::themed(n, size, None) {
                    Some(img) => return Some(img),
                    None => continue,
                },
                false => match crate::icons::poll(n, size) {
                    Poll::Ready(Some(img)) => return Some(img),
                    Poll::Ready(None) => continue,
                    Poll::Pending => return None,
                },
            }
        }
        None
    }

    /// A card's first row: the application's icon and name (unless
    /// `grouped` under a group's header), `right` (the age or time left),
    /// then the buttons.
    #[allow(clippy::too_many_arguments)]
    fn header(
        &self,
        grouped: bool,
        entry: &str,
        app_icon: &str,
        app_name: &str,
        right: Option<String>,
        buttons: Vec<Element<Msg>>,
        v: &ItemView,
    ) -> Element<Msg> {
        let t = v.palette;
        let muted = crate::theme::color(t.text_inactive);
        let small = (crate::theme::pt_to_px(t.font_size) * 0.85).round();
        let mut header: Vec<Element<Msg>> = Vec::new();
        if grouped {
            header.push(gap(0.0).fill_width());
        } else {
            header.push(match self.app_icon(entry, app_icon) {
                Some(img) => Element::new(image(&img)).size_px(16.0, 16.0),
                None => gap(16.0),
            });
            header.push(
                Element::new(text(app_name.to_owned()).size(small).color(muted).no_wrap())
                    .fill_width(),
            );
        }
        if let Some(r) = right {
            header.push(text(r).size(small).color(muted).no_wrap().into());
        }
        header.extend(buttons);
        row(header).gap(6.0).align(Align::Center).into()
    }

    fn small_button(kind: IconKind, msg: Msg, v: &ItemView) -> Element<Msg> {
        let fg = crate::theme::color(v.palette.text);
        Element::new(
            button(icon(kind).size(12.0).color(fg))
                .ghost()
                .padding(4.0)
                .radius(11.0)
                .on_press(msg),
        )
        .size_px(22.0, 22.0)
    }

    /// Plasma's configure button, for a sender with its own `settings`
    /// action.
    fn configure_button(id: u32, v: &ItemView) -> Element<Msg> {
        let pic: Element<Msg> = match crate::icons::poll("configure", 16) {
            Poll::Ready(Some(img)) => Element::new(image(&img)).size_px(14.0, 14.0),
            _ => gap(14.0),
        };
        Element::new(
            button(pic)
                .ghost()
                .padding(4.0)
                .radius(11.0)
                .on_press(v.addr().msg(NMsg::Invoke(id, "settings".to_owned()))),
        )
        .size_px(22.0, 22.0)
    }

    fn text_button(label: impl Into<String>, msg: Msg, v: &ItemView) -> Element<Msg> {
        let small = (crate::theme::pt_to_px(v.palette.font_size) * 0.85).round();
        button(text(label.into()).size(small))
            .outline()
            .padding((8.0, 4.0))
            .on_press(msg)
            .into()
    }

    /// The card's frame: padding, background, border, and the urgency
    /// stripe of critical notifications.
    fn frame(body: Element<Msg>, critical: bool, popup: bool, v: &ItemView) -> Element<Msg> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let card: Element<Msg> = if critical {
            // Plasma's urgency stripe along the leading edge.
            row![
                Element::new(
                    container(gap(0.0))
                        .background(crate::theme::color(t.negative))
                        .radius(1.5)
                )
                .width(Length::Px(3.0))
                .fill_height(),
                body.fill_width()
            ]
            .gap(8.0)
            .into()
        } else {
            body
        };
        let bg = if popup { t.window } else { t.view };
        Element::new(
            container(card)
                .padding(10.0)
                .background(crate::theme::color(bg))
                .border(1.0, fg.with_alpha(0.15))
                .radius(t.corner_radius),
        )
        .fill_width()
    }

    /// One notification's card, for a popup (`popup` set) or the history
    /// (`grouped`: under its group's header).
    fn note_card(
        &self,
        r: &Record,
        popup: Option<&Popup>,
        grouped: bool,
        v: &ItemView,
    ) -> Element<Msg> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let font = crate::theme::pt_to_px(t.font_size);
        let small = (font * 0.85).round();
        let line_h = (font * 1.4).round();
        let addr = v.addr();
        let n = &r.note;
        let id = n.id;
        let live = !r.expired || n.resident;

        // Header: application, time (history), configure, and close with
        // the countdown around it.
        let close = button(icon(IconKind::Close).size(12.0).color(fg))
            .ghost()
            .padding(4.0)
            .radius(11.0)
            .on_press(addr.msg(NMsg::Close(Id::Note(id))));
        let ring = self.settings.show_popup_timeout;
        let close: Element<Msg> = match popup.and_then(|p| p.countdown.map(|c| (c, p.timeout))) {
            Some((countdown, Some(total))) if ring => Element::new(
                stack![
                    Element::new(Ring {
                        countdown,
                        total,
                        color: fg.with_alpha(0.6),
                        size: 22.0,
                    }),
                    close
                ]
                .align(Align::Center, Align::Center),
            )
            .size_px(22.0, 22.0),
            _ => Element::new(close).size_px(22.0, 22.0),
        };
        let mut buttons = Vec::new();
        if live && n.settings.is_some() {
            buttons.push(Self::configure_button(id, v));
        }
        buttons.push(close);
        let age = popup.is_none().then(|| ago(r.at.elapsed()));
        // Plasma's heading: "App · origin".
        let name = if n.origin.is_empty() {
            n.app_name.clone()
        } else {
            format!("{} · {}", n.app_name, n.origin)
        };
        let header = self.header(grouped, &r.entry, &n.app_icon, &name, age, buttons, v);

        // Summary and body, with the picture beside them.
        let lines = if popup.is_some() { 8 } else { 5 };
        let mut words: Vec<Element<Msg>> = Vec::new();
        if !n.summary.is_empty() {
            words.push(text(head(&n.summary, lines)).semibold().color(fg).into());
        }
        if !n.body.is_empty() {
            words.push(Clamp::wrap(
                text(head(&n.body, lines)).color(fg),
                lines as f32 * line_h,
            ));
        }
        let mut middle: Vec<Element<Msg>> = vec![Element::new(column(words).gap(2.0)).fill_width()];
        if let Some(img) = &r.picture {
            middle.push(Element::new(image(img)).size_px(PICTURE, PICTURE));
        }
        let middle = PressCell::new(row(middle).gap(8.0))
            .on_press(move |p| addr.msg(NMsg::Press(id, p)))
            .plain()
            .el()
            .fill_width();

        let mut parts: Vec<Element<Msg>> = vec![header, middle];
        if live && !n.actions.is_empty() {
            let buttons: Vec<Element<Msg>> = n
                .actions
                .iter()
                .map(|(key, label)| {
                    Self::text_button(label.clone(), addr.msg(NMsg::Invoke(id, key.clone())), v)
                })
                .collect();
            parts.push(Flow::wrap(buttons, 6.0));
        }
        if let (true, Some(reply), Some(p)) = (live, &n.reply, popup) {
            let typed = p.reply.clone();
            let input = text_input(typed.clone())
                .placeholder(if reply.placeholder.is_empty() {
                    "Type a reply…".to_owned()
                } else {
                    reply.placeholder.clone()
                })
                .on_input(move |s| addr.msg(NMsg::ReplyText(id, s)))
                .on_submit(move || addr.msg(NMsg::ReplySend(id)));
            let send = button(text(reply.submit.clone()).size(small))
                .padding((8.0, 4.0))
                .on_press_maybe((!typed.is_empty()).then(|| addr.msg(NMsg::ReplySend(id))));
            parts.push(
                row![Element::new(input).fill_width(), send]
                    .gap(6.0)
                    .align(Align::Center)
                    .into(),
            );
        }
        let body = column(parts).gap(6.0).into();
        Self::frame(body, n.urgency == Urgency::Critical, popup.is_some(), v)
    }

    /// A job's card (Plasma's `JobItem`): its heading with the state, the
    /// text, while it runs the progress row and Details / Pause / Cancel,
    /// and once it ended well "Open with …" or "Open Containing Folder".
    fn job_card(
        &self,
        r: &JobRec,
        popup: Option<&Popup>,
        grouped: bool,
        v: &ItemView,
    ) -> Element<Msg> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let muted = crate::theme::color(t.text_inactive);
        let font = crate::theme::pt_to_px(t.font_size);
        let small = (font * 0.85).round();
        let line_h = (font * 1.4).round();
        let addr = v.addr();
        let job = &r.job;
        let id = job.id;
        let running = job.running();

        // A running job's popup minimizes into the history (and can come
        // back from there); one that ended closes.
        let mut buttons = Vec::new();
        if !running {
            buttons.push(Self::small_button(
                IconKind::Close,
                addr.msg(NMsg::Close(Id::Job(id))),
                v,
            ));
        } else if popup.is_some() && self.settings.jobs.permanent_popups {
            buttons.push(Self::small_button(
                IconKind::Minus,
                addr.msg(NMsg::Dismiss(id, true)),
                v,
            ));
        } else if popup.is_none() && r.dismissed {
            buttons.push(Self::small_button(
                IconKind::Restore,
                addr.msg(NMsg::Dismiss(id, false)),
                v,
            ));
        }
        let right = job
            .remaining()
            .or_else(|| popup.is_none().then(|| ago(r.at.elapsed())));
        // The entry's name once the app index has it (a view asked for
        // before it loaded got the process's name).
        let index = (!job.desktop_entry.is_empty())
            .then(crate::apps::try_index)
            .flatten();
        let name = index
            .as_ref()
            .and_then(|i| i.get(&format!("{}.desktop", job.desktop_entry)))
            .map_or(job.app_name.as_str(), |e| e.name.as_str());
        let header = self.header(
            grouped,
            &job.desktop_entry,
            &job.app_icon,
            name,
            right,
            buttons,
            v,
        );

        let mut parts: Vec<Element<Msg>> = vec![header];
        let heading = job.heading();
        if !heading.is_empty() {
            parts.push(text(heading).semibold().color(fg).into());
        }
        let body = job.text(self.places());
        if !body.is_empty() {
            let words = Clamp::wrap(text(body).color(fg), 5.0 * line_h).fill_width();
            parts.push(match job.dest_url() {
                // Plasma links the destination; here the line opens it.
                Some(d) => PressCell::new(words)
                    .on_press(move |p| addr.msg(NMsg::Link(d.clone(), p)))
                    .plain()
                    .el()
                    .fill_width(),
                None => words,
            });
        }
        if running {
            // `SpeedChart.qml`: indeterminate until anything is counted.
            let counted = (job.processed[jobs::BYTES] > 0 && job.total[jobs::BYTES] > 0)
                || job.processed[jobs::FILES] > 0;
            let busy = job.percent < 1 && job.state == JobState::Running && !counted;
            let bar: Element<Msg> = if busy {
                Progress::indeterminate().height(6.0).into()
            } else {
                progress(job.percent.min(100) as f32 / 100.0)
                    .height(6.0)
                    .into()
            };
            // The percentage hides while the bar is busy, but its line
            // stays (as in Plasma), so the card keeps its height.
            let label = text(format!("{}%", job.percent))
                .size(small)
                .color(if busy { fg.with_alpha(0.0) } else { fg })
                .no_wrap();
            parts.push(
                row![bar.fill_width(), label]
                    .gap(12.0)
                    .align(Align::Center)
                    .into(),
            );
            let mut acts: Vec<Element<Msg>> = Vec::new();
            if job.has_details() {
                let label = if r.expanded {
                    "Hide Details"
                } else {
                    "Details"
                };
                acts.push(Self::text_button(label, addr.msg(NMsg::Details(id)), v));
            }
            acts.push(gap(0.0).fill_width());
            if job.suspendable {
                let (label, ask) = if job.state == JobState::Suspended {
                    ("Resume", Ask::Resume)
                } else {
                    ("Pause", Ask::Suspend)
                };
                acts.push(Self::text_button(label, addr.msg(NMsg::JobAsk(id, ask)), v));
            }
            if job.killable {
                acts.push(Self::text_button(
                    "Cancel",
                    addr.msg(NMsg::JobAsk(id, Ask::Cancel)),
                    v,
                ));
            }
            parts.push(row(acts).gap(6.0).align(Align::Center).into());
            if r.expanded {
                let rows: Vec<Element<Msg>> = job
                    .details()
                    .into_iter()
                    .map(|(label, value)| {
                        row![
                            Element::new(text(label).size(small).color(muted).no_wrap())
                                .width(Length::Px(GRID * 5.0)),
                            Clamp::wrap(text(value).size(small).color(fg), 5.0 * line_h)
                                .fill_width()
                        ]
                        .gap(6.0)
                        .into()
                    })
                    .collect();
                parts.push(column(rows).gap(2.0).into());
            }
        } else if let Some(url) = job.effective_dest() {
            let mut acts: Vec<Element<Msg>> = vec![gap(0.0).fill_width()];
            if job.total[jobs::FILES] == 1 {
                let (label, app) = open_with(&url);
                if let Some(dir) = job.dest_url() {
                    acts.push(Self::text_button(
                        "Open Containing Folder",
                        addr.msg(NMsg::Open(dir, None)),
                        v,
                    ));
                }
                acts.push(Self::text_button(label, addr.msg(NMsg::Open(url, app)), v));
            } else {
                acts.push(Self::text_button(
                    "Open Containing Folder",
                    addr.msg(NMsg::Open(url, None)),
                    v,
                ));
            }
            parts.push(row(acts).gap(6.0).align(Align::Center).into());
        }
        Self::frame(column(parts).gap(6.0).into(), false, popup.is_some(), v)
    }

    fn card(
        &self,
        id: Id,
        popup: Option<&Popup>,
        grouped: bool,
        v: &ItemView,
    ) -> Option<Element<Msg>> {
        match id {
            Id::Note(n) => Some(self.note_card(self.record(n)?, popup, grouped, v)),
            Id::Job(j) => Some(self.job_card(self.job(j)?, popup, grouped, v)),
        }
    }

    fn popup_card(&self, p: &Popup, v: &ItemView) -> Option<Element<Msg>> {
        let addr = v.addr();
        let id = p.id;
        let card = self.card(id, Some(p), false, v)?;
        Some(Hover::wrap(card, p.hovered, move |h| {
            addr.msg(NMsg::Hover(id, h))
        }))
    }

    /// The history, newest first, grouped by application (Plasma's
    /// `GroupApplicationsFlat`: same name and desktop entry); a sender
    /// without a name stands alone.
    fn history_groups(&self) -> Vec<Group> {
        let mut items: Vec<(Id, Instant, &str, &str, &str)> = Vec::new();
        for r in self.records.iter().filter(|r| self.note_in_history(r)) {
            let n = &r.note;
            items.push((Id::Note(n.id), r.at, &n.app_name, &r.entry, &n.app_icon));
        }
        for j in self.jobs.iter().filter(|j| self.job_in_history(j)) {
            let b = &j.job;
            items.push((
                Id::Job(b.id),
                j.at,
                &b.app_name,
                &b.desktop_entry,
                &b.app_icon,
            ));
        }
        items.sort_by_key(|i| std::cmp::Reverse(i.1));
        let mut groups: Vec<Group> = Vec::new();
        let mut at: HashMap<String, usize> = HashMap::new();
        for (id, when, name, entry, icon) in items {
            let key = if name.is_empty() {
                format!("{id:?}")
            } else {
                format!("{name}\u{1f}{entry}")
            };
            match at.get(&key) {
                Some(&i) => groups[i].members.push((id, when)),
                None => {
                    at.insert(key.clone(), groups.len());
                    groups.push(Group {
                        key,
                        name: name.to_owned(),
                        entry: entry.to_owned(),
                        icon: icon.to_owned(),
                        members: vec![(id, when)],
                    });
                }
            }
        }
        groups
    }

    /// NJ5: whether a member shows in a collapsed group: the newest
    /// `GROUP_LIMIT`, anything unread, and every running job.
    fn member_shown(&self, i: usize, id: Id, when: Instant) -> bool {
        i < GROUP_LIMIT
            || match id {
                Id::Note(_) => when > self.last_read,
                Id::Job(j) => self.job(j).is_some_and(|r| r.job.running()),
            }
    }

    fn history_view(&self, v: &ItemView) -> Vec<Element<Msg>> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let muted = crate::theme::color(t.text_inactive);
        let small = (crate::theme::pt_to_px(t.font_size) * 0.85).round();
        let addr = v.addr();
        let mut out = Vec::new();
        for g in self.history_groups() {
            if g.members.len() == 1 {
                out.extend(self.card(g.members[0].0, None, false, v));
                continue;
            }
            let open = self.open_groups.contains(&g.key);
            let close = Self::small_button(
                IconKind::Close,
                addr.msg(NMsg::CloseGroup(g.key.clone())),
                v,
            );
            let mut parts: Vec<Element<Msg>> =
                vec![self.header(false, &g.entry, &g.icon, &g.name, None, vec![close], v)];
            let mut hidden = 0;
            for (i, &(id, when)) in g.members.iter().enumerate() {
                if open || self.member_shown(i, id, when) {
                    parts.extend(self.card(id, None, true, v));
                } else {
                    hidden += 1;
                }
            }
            if hidden > 0 || open {
                let (label, kind) = if open {
                    ("Show Fewer".to_owned(), IconKind::ChevronUp)
                } else {
                    (format!("Show {hidden} More"), IconKind::ChevronDown)
                };
                parts.push(
                    button(
                        row![
                            icon(kind).size(12.0).color(fg),
                            text(label).size(small).color(fg)
                        ]
                        .gap(6.0)
                        .align(Align::Center),
                    )
                    .ghost()
                    .padding((8.0, 4.0))
                    .on_press(addr.msg(NMsg::Group(g.key.clone())))
                    .into(),
                );
            }
            out.push(
                Element::new(
                    container(column(parts).gap(6.0))
                        .padding(6.0)
                        .border(1.0, muted.with_alpha(0.2))
                        .radius(t.corner_radius),
                )
                .fill_width(),
            );
        }
        out
    }
}

/// What can show of `s` in `lines` lines of a card: some send a whole log,
/// and all of it was laid out with every frame.
fn head(s: &str, lines: usize) -> String {
    const LINE: usize = 100;
    match s.char_indices().nth(lines * LINE) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_owned(),
    }
}

/// One application's entries in the history, newest first.
struct Group {
    key: String,
    name: String,
    entry: String,
    icon: String,
    members: Vec<(Id, Instant)>,
}

/// "Open with <application>" for a file, from the default application for
/// its type (Plasma's `FileInfo`), else "Open".
fn open_with(url: &str) -> (String, Option<String>) {
    let name = url.rsplit('/').next().unwrap_or_default();
    let Some(index) = crate::apps::try_index() else {
        return ("Open".into(), None);
    };
    let mime = crate::desktop_icons::mime::MimeDb::shared().for_name(name);
    let entry = crate::apps::default_for(&mime, &index, &crate::apps::desktop_names())
        .and_then(|id| index.get(&id).cloned());
    match entry {
        Some(e) => (format!("Open with {}", e.name), Some(e.id.clone())),
        None => ("Open".into(), None),
    }
}

/// A rough card height when measuring is impossible (no panel laid out).
fn estimate_height() -> f32 {
    GRID * 6.0
}

/// A popup's layer surface on the `top` or bottom edge, `side` -1 left,
/// 0 centred, 1 right, `offset` from the edge. The namespace names the
/// popup: reopened at a new place (a layer surface cannot move), the
/// compositor sees the same popup move and glides it there (KWin's sliding
/// notifications).
fn popup_options(id: Id, top: bool, side: i8, offset: i32, width: f32, h: f32) -> WindowOptions {
    let v = if top { Anchor::TOP } else { Anchor::BOTTOM };
    let anchor = match side {
        -1 => v | Anchor::LEFT,
        1 => v | Anchor::RIGHT,
        _ => v,
    };
    let e = EDGE as i32;
    let (top_m, bottom_m) = if top { (offset, 0) } else { (0, offset) };
    let (left_m, right_m) = match side {
        -1 => (e, 0),
        1 => (0, e),
        _ => (0, 0),
    };
    let layer = LayerOptions::new(Layer::Overlay, anchor)
        .margin([top_m, right_m, bottom_m, left_m])
        .keyboard(KeyboardMode::OnDemand)
        .namespace(format!(
            "caelum-notification:{}",
            match id {
                Id::Note(n) => n.to_string(),
                Id::Job(n) => format!("job-{n}"),
            }
        ));
    WindowOptions::new("caelum-notification")
        .size(width, h)
        .layer(layer)
        .transparent(true)
}

/// "Just now", "5 min ago", "3 h ago", "2 days ago".
fn ago(d: Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        0 => "Just now".to_owned(),
        1..=59 => format!("{m} min ago"),
        60..=1439 => format!("{} h ago", m / 60),
        _ => match m / 1440 {
            1 => "Yesterday".to_owned(),
            days => format!("{days} days ago"),
        },
    }
}

impl TrayItem for Notifications {
    fn title(&self) -> String {
        "Notifications".to_owned()
    }

    /// `CompactRepresentation.qml`'s states: jobs, then Do Not Disturb,
    /// then unread.
    fn icon(&self) -> Icon {
        Icon::name(if self.aggregate().is_some() {
            "notification-progress-inactive"
        } else if self.quiet() {
            "notifications-disabled-symbolic"
        } else if self.unread > 0 {
            "notification-active-symbolic"
        } else {
            "notification-inactive-symbolic"
        })
    }

    /// While jobs run: the progress icon under the ring of their mean
    /// progress (thickness 5), their count in the middle, and a spinner
    /// at 0 %.
    fn view(&self, v: &ItemView) -> Option<Element<Msg>> {
        self.edge.set(v.edge);
        let (n, percent, _) = self.aggregate()?;
        let size = v.icon_size;
        let px = size.round() as u32;
        let pic: Element<Msg> = match self.icon().image(px) {
            Some(img) => Element::new(image(&img)).size_px(size, size),
            None => gap(size),
        };
        let label = n.to_string();
        let font = size * if label.len() > 1 { 0.67 } else { 0.75 } * 0.75;
        let mut layers: Vec<Element<Msg>> = vec![
            pic,
            Element::new(Pie {
                percent,
                color: crate::theme::color(v.palette.accent),
                thickness: 5.0,
            })
            .size_px(size, size),
        ];
        if percent == 0 {
            layers.push(Element::new(Spinner::new(size)).size_px(size, size));
        }
        layers.push(
            text(label)
                .size(font.max(5.0))
                .bold()
                .color(crate::theme::color(v.palette.text))
                .no_wrap()
                .into(),
        );
        Some(Element::new(stack(layers).align(Align::Center, Align::Center)).size_px(size, size))
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        let resident = self.records.iter().any(|r| r.in_history && r.note.resident);
        let seen = self.kept || self.unread > 0;
        if seen || self.quiet() || resident || self.aggregate().is_some() {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn badge(&self) -> Option<String> {
        (self.unread > 0).then(|| self.unread.min(99).to_string())
    }

    /// Plasma's tooltip lines (`main.qml toolTipSubText`).
    fn tooltip(&self) -> Option<super::Tooltip> {
        let mut lines = Vec::new();
        if let Some((n, p, summary)) = self.aggregate() {
            let jobs = if n == 1 {
                "1 running job".to_owned()
            } else {
                format!("{n} running jobs")
            };
            lines.push(match (summary.is_empty(), p > 0) {
                (false, true) => format!("{summary} ({p}%)"),
                (false, false) => summary,
                (true, true) => format!("{jobs} ({p}%)"),
                (true, false) => jobs,
            });
        }
        if self.owner == Some(false) {
            lines.push("Notification service not available".to_owned());
        } else {
            match self.unread {
                0 => {}
                1 => lines.push("1 unread notification".to_owned()),
                n => lines.push(format!("{n} unread notifications")),
            }
            if self.quiet() {
                lines.push("Do not disturb mode active; middle-click to exit".to_owned());
            } else {
                if lines.is_empty() {
                    lines.push("No unread notifications".to_owned());
                }
                lines.push("Middle-click to enter do not disturb mode".to_owned());
            }
        }
        Some(super::Tooltip {
            title: self.title(),
            text: lines.join("\n"),
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        let (p, q) = (cx.proxy(), cx.proxy());
        // systemd readiness waits until the name is ours or refused.
        let gate = crate::ready::gate(server::NAME);
        let claim = async move {
            let owned = server::run(move |m| p.send(m)).await;
            drop(gate);
            owned
        };
        self.server = Some(bus::run(claim, move |owned| q.send(NMsg::Owner(owned))));
        if self.settings.jobs.in_notifications {
            self.start_jobs(cx);
        }
        crate::sound::set_quiet(self.quiet());
        let w = cx.proxy();
        self.watch = Some(settings::watch(move || w.send(NMsg::PlasmaChanged)));
        // A config written before these settings existed takes them from
        // plasmanotifyrc once, as the first-run import would have.
        if let Some(path) = settings::config_path() {
            cx.spawn(move || {
                Loaded(settings::missing(&path).then(|| {
                    let n = settings::read_plasma();
                    if let Err(e) = settings::store(&path, &n) {
                        eprintln!("caelum-shell: notifications settings: {e}");
                    }
                    n
                }))
            });
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        if let Some(m) = msg.downcast_ref::<ServerMsg>() {
            match m {
                ServerMsg::Notify(note) => self.notify((**note).clone(), cx),
                ServerMsg::Close(id) => self.close(*id, Closed::Closed, cx),
                ServerMsg::Inhibited(b) => self.quiet_change(cx, |me| me.inhibited = *b),
            }
            return;
        }
        if let Some(m) = msg.downcast_ref::<JobMsg>() {
            return self.job_msg(m, cx);
        }
        if let Some(Loaded(s)) = msg.downcast_ref::<Loaded>() {
            if let Some(s) = s {
                self.apply_settings(s.clone(), cx);
            }
            return;
        }
        let Some(m) = msg.downcast_ref::<NMsg>() else {
            return;
        };
        match m {
            NMsg::Owner(b) => self.owner = Some(*b),
            NMsg::Place => {
                self.placing = false;
                self.place(cx);
            }
            NMsg::Expire(id, at) => {
                if self.popups.iter().any(|p| {
                    p.id == *id
                        && p.generation == *at
                        && matches!(p.countdown, Some(Countdown::Until(_)))
                }) {
                    self.expire(*id, cx);
                }
            }
            NMsg::Hover(id, inside) => {
                let typing = self
                    .popups
                    .iter()
                    .any(|p| p.id == *id && !p.reply.is_empty());
                if let Some(p) = self.popups.iter_mut().find(|p| p.id == *id) {
                    p.hovered = *inside;
                }
                if !typing {
                    self.pause(*id, *inside, cx);
                }
            }
            NMsg::Press(id, press) => match press {
                Press::Left => {
                    if self
                        .record(*id)
                        .is_some_and(|r| r.note.default_action && (!r.expired || r.note.resident))
                    {
                        self.invoke(*id, "default", cx);
                    }
                }
                Press::Middle => self.close(*id, Closed::Dismissed, cx),
                Press::Right => {}
            },
            NMsg::Close(id) => self.close_id(*id, cx),
            NMsg::Invoke(id, key) => self.invoke(*id, key, cx),
            NMsg::ReplyText(id, s) => {
                if let Some(p) = self.popups.iter_mut().find(|p| p.id == Id::Note(*id)) {
                    p.reply = s.clone();
                }
                // Typing holds the popup open like hovering does.
                self.pause(Id::Note(*id), true, cx);
            }
            NMsg::ReplySend(id) => {
                let Some(text) = self
                    .popups
                    .iter()
                    .find(|p| p.id == Id::Note(*id))
                    .map(|p| p.reply.clone())
                else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                server::emit_replied(*id, &text);
                if !self.record(*id).is_some_and(|r| r.note.resident) {
                    self.close(*id, Closed::Dismissed, cx);
                }
            }
            NMsg::ToggleDnd => self.toggle_dnd(cx),
            NMsg::ClearAll => {
                let ids: Vec<(u32, bool)> = self
                    .records
                    .iter()
                    .filter(|r| r.in_history)
                    .map(|r| (r.note.id, r.expired))
                    .collect();
                for (id, expired) in ids {
                    self.records.retain(|r| r.note.id != id);
                    if !expired {
                        server::emit_closed(id, Closed::Dismissed);
                    }
                    self.drop_popup(Id::Note(id), cx);
                }
                // Jobs that ended go too; running ones stay.
                let ended: Vec<u32> = self
                    .jobs
                    .iter()
                    .filter(|j| !j.job.running())
                    .map(|j| j.job.id)
                    .collect();
                for id in ended {
                    self.remove_job(id, cx);
                }
                self.unread = 0;
            }
            NMsg::ShowJob(id) => self.job_show(*id, cx),
            NMsg::KillTimeout(id, generation) => {
                let Some(r) = self.job_mut(*id) else { return };
                if r.job.running() && r.cancel == Some(*generation) {
                    r.job.error = jobs::ERR_USER_CANCELED;
                    r.job.state = JobState::Stopped;
                    self.job_finish(*id, cx);
                }
            }
            NMsg::JobAsk(id, ask) => {
                jobs::ask(*id, *ask);
                let next = self.generation + 1;
                if *ask == Ask::Cancel
                    && let Some(r) = self.job_mut(*id)
                    && r.cancel.is_none()
                {
                    r.cancel = Some(next);
                    self.generation = next;
                    cx.after(KILL_WAIT, NMsg::KillTimeout(*id, next));
                }
            }
            NMsg::Details(id) => {
                if let Some(r) = self.job_mut(*id) {
                    r.expanded = !r.expanded;
                }
                self.job_changed(*id, cx);
            }
            NMsg::Dismiss(id, hide) => {
                if let Some(r) = self.job_mut(*id) {
                    r.dismissed = *hide;
                }
                self.job_popup(*id, true, cx);
            }
            NMsg::Open(url, app) => open(url, app.as_deref()),
            NMsg::Link(url, press) => {
                if *press == Press::Left {
                    open(url, None);
                }
            }
            NMsg::PlasmaChanged => cx.spawn(|| Loaded(Some(settings::read_plasma()))),
            NMsg::Group(key) => {
                if !self.open_groups.remove(key) {
                    self.open_groups.insert(key.clone());
                }
            }
            NMsg::CloseGroup(key) => {
                let members: Vec<Id> = self
                    .history_groups()
                    .into_iter()
                    .filter(|g| &g.key == key)
                    .flat_map(|g| g.members.into_iter().map(|m| m.0))
                    .collect();
                for id in members {
                    self.close_id(id, cx);
                }
            }
        }
    }

    /// Fullscreen and mirrored screens as `Globals.qml` tracks them: each
    /// counts from its next change.
    fn compositor(&mut self, ev: &Event, cx: &mut ItemCx) {
        let d = cx.desktop();
        let mirror = matches!(ev, Event::Snapshot { .. } | Event::OutputsChanged { .. })
            .then(|| policy::mirrored(&d.outputs))
            .filter(|m| self.mirror_seen != Some(*m));
        let focus = matches!(
            ev,
            Event::Snapshot { .. }
                | Event::ActiveWindow { .. }
                | Event::WindowChanged { .. }
                | Event::WindowAdded { .. }
                | Event::WindowRemoved { .. }
        )
        .then(|| {
            let full = d
                .active_window
                .and_then(|a| d.windows.iter().find(|w| w.id == a))
                .is_some_and(|w| w.fullscreen);
            (d.active_window, full)
        })
        .filter(|f| self.focus_seen != Some(*f));
        if mirror.is_none() && focus.is_none() {
            return;
        }
        self.quiet_change(cx, |me| {
            if let Some(m) = mirror {
                me.mirror_seen = Some(m);
                me.mirrored = m;
            }
            if let Some(f) = focus {
                me.focus_seen = Some(f);
                me.fullscreen = f.1;
            }
        });
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        self.kept = self.status() == Status::Active;
        self.unread = 0;
        // Groups start collapsed each time the history opens.
        self.open_groups.clear();
        cx.toggle_popup();
    }

    /// Middle click: Do Not Disturb, as Plasma.
    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        self.toggle_dnd(cx);
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let muted = crate::theme::color(t.text_inactive);
        let font = crate::theme::pt_to_px(t.font_size);
        let addr = v.addr();
        let cards = self.history_view(v);
        let any = !cards.is_empty();
        let header = row![
            Element::new(
                text("Notifications")
                    .size((font * 1.2).round())
                    .semibold()
                    .color(fg)
            )
            .fill_width(),
            switch(self.quiet(), "Do not disturb").on_change(move |_| addr.msg(NMsg::ToggleDnd)),
            button(text("Clear All"))
                .ghost()
                .padding((8.0, 4.0))
                .on_press_maybe(any.then(|| addr.msg(NMsg::ClearAll)))
        ]
        .gap(8.0)
        .align(Align::Center);
        let body: Element<Msg> = if !any {
            let note = match self.owner {
                Some(false) => "Another notification server is running",
                _ if self.quiet() => "Do not disturb",
                _ => "No unread notifications",
            };
            let pic: Element<Msg> = match Icon::name("notification-inactive").image(64) {
                Some(img) => Element::new(image(&img)).size_px(64.0, 64.0),
                None => gap(64.0),
            };
            Element::new(
                column(vec![pic, text(note).color(muted).into()])
                    .gap(12.0)
                    .align(Align::Center),
            )
            .center()
            .fill()
        } else {
            Element::new(scroll(Element::new(column(cards).gap(8.0)).fill_width())).fill()
        };
        Some(
            column(vec![header.into(), hdivider().into(), body])
                .gap(8.0)
                .into(),
        )
    }

    fn popup_closed(&mut self) {
        self.kept = false;
        self.unread = 0;
        self.last_read = Instant::now();
    }

    fn surface(&self, id: WindowId, v: &ItemView) -> Option<Element<Msg>> {
        let p = self.popups.iter().find(|p| p.window == Some(id))?;
        self.popup_card(p, v)
    }

    fn surface_closed(&mut self, id: WindowId, _cx: &mut ItemCx) {
        // The compositor closed it (its output went away): measure and
        // place it again with the next change.
        if let Some(p) = self.popups.iter_mut().find(|p| p.window == Some(id)) {
            p.window = None;
        }
    }

    /// The next cards without a height, once each, and none past the first
    /// that waits for room: this runs with every layout of the panel, and
    /// laying out all of a hundred waiting cards held the panel for a third
    /// of a second each time.
    fn measure(&self, v: &ItemView) -> Option<Element<Msg>> {
        self.edge.set(v.edge);
        let width = self.popup_w();
        let cards: Vec<Element<Msg>> = self
            .popups
            .iter()
            .take_while(|p| p.window.is_some() || p.remeasure)
            .filter(|p| p.height.get() <= 0.0)
            .take(MEASURE_AT_ONCE)
            .filter_map(|p| {
                Some(Measure::wrap(
                    self.popup_card(p, v)?,
                    width,
                    p.height.clone(),
                ))
            })
            .collect();
        (!cards.is_empty()).then(|| stack(cards).into())
    }
}

/// Opens a file or folder: with `app` (a desktop file id) when given,
/// else with its default application.
fn open(url: &str, app: Option<&str>) {
    let entry = app.and_then(|a| crate::apps::try_index()?.get(a).cloned());
    let result = match entry {
        Some(e) => crate::apps::launch(
            &e,
            &crate::apps::Launch {
                uris: std::slice::from_ref(&url.to_owned()),
                ..Default::default()
            },
        ),
        None => crate::apps::open_uri(url),
    };
    if let Err(e) = result {
        eprintln!("caelum-shell: open {url}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wisp::SurfaceRole;

    #[test]
    fn ages_read_like_plasma() {
        assert_eq!(ago(Duration::from_secs(20)), "Just now");
        assert_eq!(ago(Duration::from_secs(5 * 60)), "5 min ago");
        assert_eq!(ago(Duration::from_secs(3 * 3600)), "3 h ago");
        assert_eq!(ago(Duration::from_secs(30 * 3600)), "Yesterday");
    }

    fn layer(o: WindowOptions) -> LayerOptions {
        match o.role {
            SurfaceRole::Layer(l) => l,
            _ => panic!("a layer surface"),
        }
    }

    #[test]
    fn popups_anchor_where_the_settings_say() {
        let l = layer(popup_options(Id::Note(1), true, 0, 36, GRID * 22.0, 100.0));
        assert_eq!(l.anchor, Anchor::TOP);
        assert_eq!(l.margin, [36, 0, 0, 0]);
        let l = layer(popup_options(
            Id::Note(1),
            false,
            -1,
            50,
            GRID * 18.0,
            100.0,
        ));
        assert_eq!(l.anchor, Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(l.margin, [0, 0, 50, EDGE as i32]);
        let l = layer(popup_options(Id::Job(1), false, 1, 36, GRID * 18.0, 100.0));
        assert_eq!(l.anchor, Anchor::BOTTOM | Anchor::RIGHT);
        assert_eq!(l.margin, [0, EDGE as i32, 36, 0]);
        assert_eq!(
            l.namespace, "caelum-notification:job-1",
            "jobs and notes never share a name"
        );
    }

    #[test]
    fn close_to_the_widget_follows_the_panel() {
        let mut n = Notifications::new(Settings::default());
        assert_eq!(n.location(), (false, 1));
        n.edge.set(Edge::Top);
        assert_eq!(n.location(), (true, 1));
        n.edge.set(Edge::Left);
        assert_eq!(n.location(), (false, -1));
        n.settings.popup_position = PopupPosition::TopCenter;
        assert_eq!(n.location(), (true, 0));
        assert_eq!(n.popup_w(), GRID * 22.0);
    }
}
