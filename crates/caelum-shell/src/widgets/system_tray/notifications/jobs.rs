//! Application progress: KDE's job views (`org.kde.JobViewServer`, V1 and
//! V2, and the leftovers of `org.kde.kuiserver`), served on the shell's
//! bus thread as plasmashell's notification library serves them
//! (plasma-workspace 6.8 `libnotificationmanager/jobsmodel_p.cpp`,
//! `job_p.cpp`). KIO copies, downloads, Ark, Discover and Spectacle report
//! through `KUiServerV2JobTracker` to whoever owns the name.
//!
//! Each `requestView` gets an object at
//! `/org/kde/notificationmanager/jobs/JobView_<id>` with `org.kde.JobViewV2`
//! and `org.kde.JobViewV3`; every call on it becomes a [`JobMsg`] for the
//! tray item, which keeps one [`Job`] per view and applies [`Update`]s in
//! order. What a job shows (its text, details, remaining
//! time, the folder to open) is derived here from that state.

use crate::bus::{self, Bus, Task};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const NAMES: [&str; 2] = ["org.kde.JobViewServer", "org.kde.kuiserver"];
pub const PATH: &str = "/JobViewServer";
const VIEW: &str = "/org/kde/notificationmanager/jobs/JobView_";
const KUISERVER: &str = "org.kde.kuiserver";

/// `KIO::ERR_USER_CANCELED` (`KJob::KilledJobError`).
pub const ERR_USER_CANCELED: u32 = 1;
/// `KIO::ERR_OWNER_DIED` (`KJob::UserDefinedError + 75`).
pub const ERR_OWNER_DIED: u32 = 175;

/// Amount units, as the V2 setters name them and as indices into
/// [`Job::processed`] and [`Job::total`].
pub const UNITS: [&str; 4] = ["bytes", "files", "dirs", "items"];
pub const BYTES: usize = 0;
pub const FILES: usize = 1;
pub const DIRS: usize = 2;
pub const ITEMS: usize = 3;
/// The V3 `update` keys' unit names, in [`UNITS`] order.
const KEYS: [&str; 4] = ["Bytes", "Files", "Directories", "Items"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JobState {
    #[default]
    Running,
    Suspended,
    Stopped,
}

/// The fields one call sets; `None` keeps the current value (NJ1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Update {
    pub title: Option<String>,
    pub info: Option<String>,
    pub percent: Option<u32>,
    pub dest: Option<String>,
    pub speed: Option<u64>,
    pub elapsed_ms: Option<i64>,
    pub processed: [Option<u64>; 4],
    pub total: [Option<u64>; 4],
    pub labels: [Option<String>; 2],
    pub values: [Option<String>; 2],
    pub suspended: Option<bool>,
    /// V2 `setError`: the code a later `terminate(s)` stops with.
    pub error: Option<u32>,
}

impl Update {
    /// `later` applied after `self`, as one update (`apply_merge`).
    pub fn merge(&mut self, later: Update) {
        fn m<T>(a: &mut Option<T>, b: Option<T>) {
            if b.is_some() {
                *a = b;
            }
        }
        m(&mut self.title, later.title);
        m(&mut self.info, later.info);
        m(&mut self.percent, later.percent);
        m(&mut self.dest, later.dest);
        m(&mut self.speed, later.speed);
        m(&mut self.elapsed_ms, later.elapsed_ms);
        for (a, b) in self.processed.iter_mut().zip(later.processed) {
            m(a, b);
        }
        for (a, b) in self.total.iter_mut().zip(later.total) {
            m(a, b);
        }
        for (a, b) in self.labels.iter_mut().zip(later.labels) {
            m(a, b);
        }
        for (a, b) in self.values.iter_mut().zip(later.values) {
            m(a, b);
        }
        m(&mut self.suspended, later.suspended);
        m(&mut self.error, later.error);
    }

    /// V3 `update` properties (and `requestView` hints): `JobPrivate::update`.
    pub fn from_props(p: &HashMap<String, OwnedValue>) -> Update {
        let s = |k: &str| p.get(k).and_then(|v| as_string(v));
        let n = |k: &str| p.get(k).and_then(|v| as_u64(v));
        let mut u = Update {
            title: s("title"),
            info: s("infoMessage"),
            percent: n("percent").map(|v| v.min(u32::MAX as u64) as u32),
            dest: s("destUrl").map(|d| normalize_url(&d)),
            speed: n("speed"),
            elapsed_ms: n("elapsedTime").map(|v| v.min(i64::MAX as u64) as i64),
            suspended: p.get("suspended").and_then(|v| as_bool(v)),
            ..Update::default()
        };
        for (i, k) in KEYS.iter().enumerate() {
            u.processed[i] = n(&format!("processed{k}"));
            u.total[i] = n(&format!("total{k}"));
        }
        for i in 0..2 {
            u.labels[i] = s(&format!("descriptionLabel{}", i + 1));
            u.values[i] = s(&format!("descriptionValue{}", i + 1));
        }
        u
    }
}

/// One job as the item shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    pub id: u32,
    /// Without `.desktop`; may be empty (V1 views, old applications).
    pub desktop_entry: String,
    pub app_name: String,
    pub app_icon: String,
    pub killable: bool,
    pub suspendable: bool,
    /// Gone without a trace when it succeeds.
    pub transient: bool,
    /// The heading ("Copying").
    pub summary: String,
    /// A status line ("Connecting to server…"), V3 only.
    pub info: String,
    pub percent: u32,
    pub dest: String,
    pub speed: u64,
    pub elapsed_ms: i64,
    pub processed: [u64; 4],
    pub total: [u64; 4],
    pub labels: [String; 2],
    pub values: [String; 2],
    pub state: JobState,
    pub error: u32,
    pub error_text: String,
}

impl Job {
    pub fn apply(&mut self, u: &Update) {
        fn set<T: Clone>(slot: &mut T, v: &Option<T>) {
            if let Some(v) = v {
                *slot = v.clone();
            }
        }
        set(&mut self.summary, &u.title);
        set(&mut self.info, &u.info);
        set(&mut self.percent, &u.percent);
        set(&mut self.dest, &u.dest);
        set(&mut self.speed, &u.speed);
        set(&mut self.elapsed_ms, &u.elapsed_ms);
        for i in 0..4 {
            set(&mut self.processed[i], &u.processed[i]);
            set(&mut self.total[i], &u.total[i]);
        }
        for i in 0..2 {
            set(&mut self.labels[i], &u.labels[i]);
            set(&mut self.values[i], &u.values[i]);
        }
        set(&mut self.error, &u.error);
        if let Some(s) = u.suspended
            && self.state != JobState::Stopped
        {
            self.state = if s {
                JobState::Suspended
            } else {
                JobState::Running
            };
        }
    }

    pub fn running(&self) -> bool {
        self.state != JobState::Stopped
    }

    /// `JobPrivate::updateHasDetails`.
    pub fn has_details(&self) -> bool {
        let [pb, pf, pd, pi] = self.processed;
        let [tb, tf, td, ti] = self.total;
        tb > 0
            || tf > 1
            || td > 1
            || ti > 1
            || pb > 1
            || pf > 1
            || pd > 1
            || pi > 1
            || !self.values[0].is_empty()
            || !self.values[1].is_empty()
            || self.speed > 0
            || self.elapsed_ms > 0
    }

    /// The heading with the state (`Summary.qml`).
    pub fn heading(&self) -> String {
        let s = &self.summary;
        match (self.state, self.error != 0, s.is_empty()) {
            (JobState::Suspended, _, false) => format!("{s} (Paused)"),
            (JobState::Stopped, true, false) => format!("{s} (Failed)"),
            (JobState::Stopped, true, true) => "Job Failed".into(),
            (JobState::Stopped, false, false) => format!("{s} (Finished)"),
            (JobState::Stopped, false, true) => "Job Finished".into(),
            _ => s.clone(),
        }
    }

    /// `JobPrivate::descriptionUrl`: the second field ("Destination"),
    /// else the first.
    pub fn description_url(&self) -> Option<String> {
        local_file_or_url(&self.values[1]).or_else(|| local_file_or_url(&self.values[0]))
    }

    /// `JobPrivate::destUrl`: the destination, or for a single file the
    /// folder of the second field.
    pub fn dest_url(&self) -> Option<String> {
        if !self.dest.is_empty() {
            return Some(self.dest.clone());
        }
        if self.total[FILES] == 1 {
            return local_file_or_url(&self.values[1]).map(|u| parent_url(&u));
        }
        None
    }

    /// `Job::effectiveDestUrl`: what "Open" opens once the job finished
    /// well: the file for a single file, else the destination folder; never
    /// the trash.
    pub fn effective_dest(&self) -> Option<String> {
        if self.state != JobState::Stopped || self.error != 0 {
            return None;
        }
        let url = if self.total[FILES] == 1 {
            self.description_url()
        } else {
            (!self.dest.is_empty()).then(|| self.dest.clone())
        }?;
        (!url.starts_with("trash:")).then_some(url)
    }

    /// The body (`JobPrivate::text`), with the destination as plain text
    /// (Plasma links it; the card opens it on a click instead).
    pub fn text(&self, places: &[Place]) -> String {
        if !self.error_text.is_empty() {
            return self.error_text.clone();
        }
        if !self.info.is_empty() {
            return self.info.clone();
        }
        let dest = self
            .dest_url()
            .map(|u| pretty_url(&u, places))
            .unwrap_or_default();
        let [_, pf, _, pi] = self.processed;
        let [_, tf, _, ti] = self.total;
        if tf > 1 {
            let (n, of) = (pf > 0 && pf <= tf, if pf > 0 { pf } else { tf });
            return match (dest.is_empty(), n) {
                (false, true) => format!("{pf} of {tf} files to {dest}"),
                (false, false) => format!("{} to {dest}", count(of, "file")),
                (true, true) => format!("{pf} of {tf} files"),
                (true, false) => count(of, "file"),
            };
        }
        if ti > 1 {
            return if pi > 0 && pi <= ti {
                format!("{pi} of {ti} items")
            } else {
                count(if pi > 0 { pi } else { ti }, "item")
            };
        }
        if tf == 1 || ti == 1 {
            let url = self.description_url();
            let name = url.as_deref().map(file_name).unwrap_or_default();
            return match (dest.is_empty(), name.is_empty(), &url) {
                (false, false, _) => format!("{name} to {dest}"),
                (false, true, _) if ti > 0 => format!("{} to {dest}", count(ti, "item")),
                (false, true, _) => format!("{} to {dest}", count(tf, "file")),
                (true, _, Some(u)) => pretty_url(u, places),
                (true, _, None) if ti > 0 => count(ti, "item"),
                (true, _, None) => count(tf, "file"),
            };
        }
        if tf == 0 {
            return match (dest.is_empty(), pf > 0) {
                (false, true) => format!("{} to {dest}", count(pf, "file")),
                (false, false) => format!("to {dest}"),
                (true, true) => count(pf, "file"),
                (true, false) => String::new(),
            };
        }
        String::new()
    }

    /// "12 s remaining", "3 min remaining", "2 h remaining"
    /// (`HeadingButtons.qml`): running, with a speed and bytes left,
    /// between half a second and five hours.
    pub fn remaining(&self) -> Option<String> {
        if self.state != JobState::Running || self.speed == 0 {
            return None;
        }
        let left = self.total[BYTES].checked_sub(self.processed[BYTES])?;
        if left == 0 {
            return None;
        }
        let eta = left as f64 / self.speed as f64;
        match eta {
            e if e < 0.5 => None,
            e if e < 60.0 => Some(format!("{} s remaining", e.round())),
            e if e < 3600.0 => Some(format!("{} min remaining", (e / 60.0).round())),
            e if e < 5.0 * 3600.0 => Some(format!("{} h remaining", (e / 3600.0).round())),
            _ => None,
        }
    }

    /// The details grid's rows (`JobDetails.qml`): `(label, value)`, the
    /// label empty for the amount and speed rows.
    pub fn details(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for i in 0..2 {
            if !self.labels[i].is_empty() && !self.values[i].is_empty() {
                rows.push((format!("{}:", self.labels[i]), self.values[i].clone()));
            } else if !self.values[i].is_empty() {
                rows.push((String::new(), self.values[i].clone()));
            }
        }
        let names = ["", "file", "folder", "item"];
        for (u, name) in names.iter().enumerate() {
            let (p, t) = (self.processed[u], self.total[u]);
            if p == 0 && t <= 1 {
                continue;
            }
            let row = match (u, p > 0 && t > 0 && p <= t) {
                (BYTES, true) => format!("{} of {}", bytes(p), bytes(t)),
                (BYTES, false) => bytes(if p > 0 { p } else { t }),
                (_, true) => format!("{p} of {}", count(t, name)),
                (_, false) => count(if p > 0 { p } else { t }, name),
            };
            rows.push((String::new(), row));
        }
        if self.speed > 0 {
            rows.push((String::new(), format!("{}/s", bytes(self.speed))));
        }
        rows
    }
}

/// "1 file", "3 files".
fn count(n: u64, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

fn bytes(n: u64) -> String {
    super::super::volume::services::bytes(n)
}

/// A place from `user-places.xbel` (local ones only): its path and title.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub path: String,
    pub title: String,
}

/// Dolphin's local places, for naming destinations as Plasma does
/// (`Documents/x` rather than `/home/me/Documents/x`): the file:// bookmarks
/// of `~/.local/share/user-places.xbel`, else Home; the root filesystem
/// is a place of its own (KFilePlacesModel lists it as a device).
pub fn load_places() -> Vec<Place> {
    let file = caelum_config::paths::data_home().join("user-places.xbel");
    let mut out = std::fs::read_to_string(file)
        .map(|t| parse_places(&t))
        .unwrap_or_default();
    if out.is_empty()
        && let Ok(home) = std::env::var("HOME")
    {
        out.push(Place {
            path: home,
            title: "Home".into(),
        });
    }
    out.push(Place {
        path: "/".into(),
        title: "/".into(),
    });
    out
}

pub fn parse_places(xml: &str) -> Vec<Place> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, opts) else {
        return Vec::new();
    };
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name("bookmark"))
        .filter_map(|b| {
            let path = local_path(b.attribute("href")?)?;
            let title = b
                .children()
                .find(|n| n.has_tag_name("title"))
                .and_then(|n| n.text())
                .unwrap_or_default()
                .to_owned();
            (!title.is_empty()).then_some(Place { path, title })
        })
        .collect()
}

/// `JobPrivate::prettyUrl`: the closest place's title and the rest of the
/// path; a path straight from the root stays absolute; a remote URL loses
/// its user info.
pub fn pretty_url(url: &str, places: &[Place]) -> String {
    let Some(path) = local_path(url) else {
        return strip_user_info(url);
    };
    let path = path.strip_suffix("/.").unwrap_or(&path);
    let under = |p: &Place| {
        p.path == "/" || path == p.path || path.starts_with(&format!("{}/", p.path))
    };
    let Some(place) = places
        .iter()
        .filter(|p| under(p))
        .max_by_key(|p| p.path.len())
    else {
        return tilde_collapse(path);
    };
    let inside = &path[place.path.len().min(path.len())..];
    let inside = if inside.starts_with('/') {
        inside.to_owned()
    } else {
        format!("/{inside}")
    };
    if inside == "/" {
        place.title.clone()
    } else if place.path == "/" {
        inside
    } else {
        format!("{}{inside}", place.title)
    }
}

fn tilde_collapse(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && (path == h || path.starts_with(&format!("{h}/"))) => {
            format!("~{}", &path[h.len()..])
        }
        _ => path.to_owned(),
    }
}

fn strip_user_info(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (auth, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match auth.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{tail}"),
        None => url.to_owned(),
    }
}

fn has_scheme(s: &str) -> bool {
    s.split_once(':').is_some_and(|(sc, _)| {
        !sc.is_empty()
            && sc.starts_with(|c: char| c.is_ascii_alphabetic())
            && sc
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    })
}

/// A local path from a `file://` URL or an absolute path.
pub fn local_path(url: &str) -> Option<String> {
    if url.starts_with("file://") {
        return Some(super::server::icon_ref(url));
    }
    (url.starts_with('/')).then(|| url.to_owned())
}

/// `JobPrivate::localFileOrUrl`: a URL as is, a path as a file URL,
/// anything else (a device name) nothing.
fn local_file_or_url(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else if s.starts_with('/') {
        Some(format!("file://{s}"))
    } else if has_scheme(s) {
        Some(s.to_owned())
    } else {
        None
    }
}

/// QUrl's `StripTrailingSlash`, and `file` for a bare path (`setDestUrl`).
fn normalize_url(s: &str) -> String {
    let s = s.trim();
    let s = if s.starts_with('/') {
        format!("file://{s}")
    } else {
        s.to_owned()
    };
    match s.strip_suffix('/') {
        Some(t) if !t.ends_with(':') && !t.ends_with("//") => t.to_owned(),
        _ => s,
    }
}

fn file_name(url: &str) -> String {
    url.rsplit('/').next().unwrap_or_default().to_owned()
}

/// The URL of the folder holding `url` (`RemoveFilename | StripTrailingSlash`).
fn parent_url(url: &str) -> String {
    match url.rfind('/') {
        Some(i) if url[..i].ends_with(':') || url[..i].ends_with("//") => url[..=i].to_owned(),
        Some(i) => url[..i].to_owned(),
        None => url.to_owned(),
    }
}

fn unwrap<'a, 'b>(v: &'b Value<'a>) -> &'b Value<'a> {
    match v {
        Value::Value(b) => unwrap(b),
        other => other,
    }
}

fn as_string(v: &Value) -> Option<String> {
    match unwrap(v) {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn as_u64(v: &Value) -> Option<u64> {
    match *unwrap(v) {
        Value::U8(n) => Some(n as u64),
        Value::U16(n) => Some(n as u64),
        Value::U32(n) => Some(n as u64),
        Value::U64(n) => Some(n),
        Value::I16(n) => u64::try_from(n).ok(),
        Value::I32(n) => u64::try_from(n).ok(),
        Value::I64(n) => u64::try_from(n).ok(),
        Value::F64(f) if f >= 0.0 => Some(f as u64),
        _ => None,
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match *unwrap(v) {
        Value::Bool(b) => Some(b),
        Value::U8(n) => Some(n != 0),
        Value::I32(n) => Some(n != 0),
        Value::U32(n) => Some(n != 0),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The server

/// What the server hands the tray item.
#[derive(Debug)]
pub enum JobMsg {
    /// A view was asked for. `v1`: `app_name` may be a desktop file id to
    /// look up (`requestView(appName, appIconName, capabilities)`).
    /// `process`: the sender's process name, for a job with no name.
    New {
        job: Box<Job>,
        immediate: bool,
        v1: bool,
        process: String,
    },
    Update(u32, Box<Update>),
    /// `terminate`: the error code (`None`: the one `setError` set) and text.
    Terminate(u32, Option<u32>, String),
}

type Deliver = Box<dyn Fn(JobMsg) + Send + Sync>;

/// A view still running: who asked for it, and where it writes.
struct Live {
    sender: String,
    dest: String,
}

struct Shared {
    deliver: Deliver,
    next_id: AtomicU32,
    live: Mutex<HashMap<u32, Live>>,
    watches: Mutex<HashMap<String, Task<()>>>,
    /// The last `jobUrlsChanged` list.
    urls: Mutex<Vec<String>>,
    /// `requiresJobTracker`: jobs are not shown, applications show their own.
    requires_tracker: std::sync::atomic::AtomicBool,
}

impl Shared {
    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Running jobs' destinations (`JobsModelPrivate::jobUrls`); emits
    /// `jobUrlsChanged` when they changed.
    fn urls_changed(&self) {
        let live = Self::lock(&self.live);
        let mut ids: Vec<&u32> = live.keys().collect();
        ids.sort();
        let now: Vec<String> = ids
            .into_iter()
            .map(|i| live[i].dest.clone())
            .filter(|d| !d.is_empty())
            .collect();
        drop(live);
        let mut last = Self::lock(&self.urls);
        if *last != now {
            *last = now.clone();
            bus::emit(Bus::Session, PATH, KUISERVER, "jobUrlsChanged", (now,));
        }
    }

    /// The view ended: forget it, unwatch its sender when it has no other.
    fn ended(self: &Arc<Self>, id: u32) {
        let gone = Self::lock(&self.live).remove(&id);
        if let Some(l) = gone {
            let others = Self::lock(&self.live)
                .values()
                .any(|o| o.sender == l.sender);
            if !others {
                Self::lock(&self.watches).remove(&l.sender);
            }
        }
        unregister(id);
        self.urls_changed();
    }

    /// Ends every running view of `sender`, which left the bus.
    fn owner_died(self: &Arc<Self>, sender: &str) {
        let ids: Vec<u32> = Self::lock(&self.live)
            .iter()
            .filter(|(_, l)| l.sender == sender)
            .map(|(i, _)| *i)
            .collect();
        for id in ids {
            (self.deliver)(JobMsg::Terminate(
                id,
                Some(ERR_OWNER_DIED),
                "Application closed unexpectedly.".into(),
            ));
            self.ended(id);
        }
    }

    fn watch(self: &Arc<Self>, sender: &str) {
        if sender.is_empty() || Self::lock(&self.watches).contains_key(sender) {
            return;
        }
        let weak = Arc::downgrade(self);
        let name = sender.to_owned();
        let task = bus::watch_name(Bus::Session, sender, move |owner| {
            if owner.is_some() {
                return;
            }
            let (weak, name) = (weak.clone(), name.clone());
            // Not inside the watch's own task: ending it drops that task.
            bus::spawn(async move {
                if let Some(s) = weak.upgrade() {
                    s.owner_died(&name);
                }
            })
            .detach();
        });
        Self::lock(&self.watches).insert(sender.to_owned(), task);
    }
}

fn view_path(id: u32) -> String {
    format!("{VIEW}{id}")
}

/// Removes a view's objects (after the call that ended it returned).
fn unregister(id: u32) {
    bus::spawn(async move {
        if let Ok(conn) = bus::connection(Bus::Session).await {
            let path = view_path(id);
            let s = conn.object_server();
            let _ = s.remove::<ViewV2, _>(path.as_str()).await;
            let _ = s.remove::<ViewV3, _>(path.as_str()).await;
        }
    })
    .detach();
}

/// The sender's process name (`Utils::processNameFromPid`), for a view
/// that names no application.
async fn process_name(conn: &zbus::Connection, sender: &str) -> String {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return String::new();
    };
    let Ok(name) = zbus::names::BusName::try_from(sender) else {
        return String::new();
    };
    match dbus.get_connection_unix_process_id(name).await {
        Ok(pid) => std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_view(
    shared: &Arc<Shared>,
    conn: &zbus::Connection,
    sender: String,
    desktop_entry: String,
    app_name: String,
    app_icon: String,
    capabilities: i32,
    hints: &HashMap<String, OwnedValue>,
    v1: bool,
) -> zbus::fdo::Result<OwnedObjectPath> {
    let id = super::server::next_id(&shared.next_id);
    let path = view_path(id);
    let hint = |k: &str| hints.get(k).and_then(|v| as_string(v)).unwrap_or_default();
    let flag = |k: &str| hints.get(k).and_then(|v| as_bool(v)).unwrap_or(false);
    let mut job = Job {
        id,
        desktop_entry: desktop_entry.trim_end_matches(".desktop").to_owned(),
        app_name: if v1 {
            app_name
        } else {
            hint("application-display-name")
        },
        app_icon: if v1 {
            app_icon
        } else {
            hint("application-icon-name")
        },
        killable: capabilities & 1 != 0,
        suspendable: capabilities & 2 != 0,
        transient: flag("transient"),
        ..Job::default()
    };
    // The current state comes along (KJobWidgets 5.22+).
    let initial = Update::from_props(hints);
    job.apply(&initial);
    let process = if job.app_name.is_empty() {
        process_name(conn, &sender).await
    } else {
        String::new()
    };
    let server = conn.object_server();
    server
        .at(
            path.as_str(),
            ViewV2 {
                id,
                shared: shared.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
    server
        .at(
            path.as_str(),
            ViewV3 {
                id,
                shared: shared.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
    Shared::lock(&shared.live).insert(
        id,
        Live {
            sender: sender.clone(),
            dest: job.dest.clone(),
        },
    );
    shared.watch(&sender);
    (shared.deliver)(JobMsg::New {
        job: Box::new(job),
        immediate: flag("immediate"),
        v1,
        process,
    });
    shared.urls_changed();
    OwnedObjectPath::try_from(path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
}

fn sender(hdr: &Header<'_>) -> String {
    hdr.sender().map(|s| s.to_string()).unwrap_or_default()
}

pub struct ServerV1 {
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.kde.JobViewServer")]
impl ServerV1 {
    #[zbus(name = "requestView")]
    async fn request_view(
        &self,
        app_name: String,
        app_icon_name: String,
        capabilities: i32,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        open_view(
            &self.shared,
            conn,
            sender(&hdr),
            String::new(),
            app_name,
            app_icon_name,
            capabilities,
            &HashMap::new(),
            true,
        )
        .await
    }
}

pub struct ServerV2 {
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.kde.JobViewServerV2")]
impl ServerV2 {
    #[zbus(name = "requestView")]
    async fn request_view(
        &self,
        desktop_entry: String,
        capabilities: i32,
        hints: HashMap<String, OwnedValue>,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        open_view(
            &self.shared,
            conn,
            sender(&hdr),
            desktop_entry,
            String::new(),
            String::new(),
            capabilities,
            &hints,
            false,
        )
        .await
    }
}

/// `org.kde.kuiserver`: what is left of the old job server's API.
pub struct Kuiserver {
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.kde.kuiserver")]
impl Kuiserver {
    #[zbus(name = "registerService")]
    fn register_service(&self, _service: String, _object_path: String) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "kuiserver proxy mode is not supported".into(),
        ))
    }

    #[zbus(name = "emitJobUrlsChanged")]
    fn emit_job_urls_changed(&self) {
        let urls = Shared::lock(&self.shared.urls).clone();
        bus::emit(Bus::Session, PATH, KUISERVER, "jobUrlsChanged", (urls,));
    }

    #[zbus(name = "requiresJobTracker")]
    fn requires_job_tracker(&self) -> bool {
        self.shared.requires_tracker.load(Ordering::Relaxed)
    }

    #[zbus(name = "registeredJobContacts")]
    fn registered_job_contacts(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(signal, name = "jobUrlsChanged")]
    async fn job_urls_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        urls: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "requiresJobTrackerChanged")]
    async fn requires_job_tracker_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        requires: bool,
    ) -> zbus::Result<()>;
}

/// `org.kde.JobViewV2` on one view.
pub struct ViewV2 {
    id: u32,
    shared: Arc<Shared>,
}

impl ViewV2 {
    fn send(&self, u: Update) {
        (self.shared.deliver)(JobMsg::Update(self.id, Box::new(u)));
    }

    fn amount(&self, amount: u64, unit: &str, total: bool) {
        let Some(i) = UNITS.iter().position(|u| *u == unit) else {
            return;
        };
        let mut u = Update::default();
        if total {
            u.total[i] = Some(amount);
        } else {
            u.processed[i] = Some(amount);
        }
        self.send(u);
    }
}

#[zbus::interface(name = "org.kde.JobViewV2")]
impl ViewV2 {
    // KJobWidgets calls the view's methods by their camelCase names; zbus
    // would publish `Terminate`.
    #[zbus(name = "terminate")]
    fn terminate(&self, error_message: String) {
        (self.shared.deliver)(JobMsg::Terminate(self.id, None, error_message));
        self.shared.ended(self.id);
    }

    #[zbus(name = "setSuspended")]
    fn set_suspended(&self, suspended: bool) {
        self.send(Update {
            suspended: Some(suspended),
            ..Update::default()
        });
    }

    #[zbus(name = "setTotalAmount")]
    fn set_total_amount(&self, amount: u64, unit: String) {
        self.amount(amount, &unit, true);
    }

    #[zbus(name = "setProcessedAmount")]
    fn set_processed_amount(&self, amount: u64, unit: String) {
        self.amount(amount, &unit, false);
    }

    #[zbus(name = "setPercent")]
    fn set_percent(&self, percent: u32) {
        self.send(Update {
            percent: Some(percent),
            ..Update::default()
        });
    }

    #[zbus(name = "setSpeed")]
    fn set_speed(&self, bytes_per_second: u64) {
        self.send(Update {
            speed: Some(bytes_per_second),
            ..Update::default()
        });
    }

    /// V1/V2 put the heading here (`JobPrivate::setInfoMessage`).
    #[zbus(name = "setInfoMessage")]
    fn set_info_message(&self, message: String) {
        self.send(Update {
            title: Some(message),
            ..Update::default()
        });
    }

    #[zbus(name = "setDescriptionField")]
    fn set_description_field(&self, number: u32, name: String, value: String) -> bool {
        if let i @ 0..=1 = number as usize {
            let mut u = Update::default();
            u.labels[i] = Some(name);
            u.values[i] = Some(value);
            self.send(u);
        }
        false
    }

    #[zbus(name = "clearDescriptionField")]
    fn clear_description_field(&self, number: u32) {
        self.set_description_field(number, String::new(), String::new());
    }

    #[zbus(name = "setDestUrl")]
    fn set_dest_url(&self, dest_url: OwnedValue) {
        if let Some(d) = as_string(&dest_url) {
            self.shared_dest(&d);
            self.send(Update {
                dest: Some(normalize_url(&d)),
                ..Update::default()
            });
        }
    }

    #[zbus(name = "setError")]
    fn set_error(&self, error_code: u32) {
        self.send(Update {
            error: Some(error_code),
            ..Update::default()
        });
    }

    #[zbus(signal, name = "suspendRequested")]
    async fn suspend_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "resumeRequested")]
    async fn resume_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "cancelRequested")]
    async fn cancel_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

impl ViewV2 {
    fn shared_dest(&self, d: &str) {
        if let Some(l) = Shared::lock(&self.shared.live).get_mut(&self.id) {
            l.dest = normalize_url(d);
        }
        self.shared.urls_changed();
    }
}

/// `org.kde.JobViewV3` on one view.
pub struct ViewV3 {
    id: u32,
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.kde.JobViewV3")]
impl ViewV3 {
    #[zbus(name = "terminate")]
    fn terminate(&self, error_code: u32, error_message: String, _hints: HashMap<String, OwnedValue>) {
        (self.shared.deliver)(JobMsg::Terminate(self.id, Some(error_code), error_message));
        self.shared.ended(self.id);
    }

    #[zbus(name = "update")]
    fn update(&self, properties: HashMap<String, OwnedValue>) {
        let u = Update::from_props(&properties);
        if let Some(d) = &u.dest {
            if let Some(l) = Shared::lock(&self.shared.live).get_mut(&self.id) {
                l.dest = d.clone();
            }
            self.shared.urls_changed();
        }
        (self.shared.deliver)(JobMsg::Update(self.id, Box::new(u)));
    }

    #[zbus(signal, name = "updateRequested")]
    async fn update_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "suspendRequested")]
    async fn suspend_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "resumeRequested")]
    async fn resume_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "cancelRequested")]
    async fn cancel_requested(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

/// What the user asked of a running job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Suspend,
    Resume,
    Cancel,
}

/// Emits the request on both interfaces of the view: KJobWidgets' V2
/// tracker listens on `JobViewV3`, the V1 tracker on `JobViewV2`.
pub fn ask(id: u32, what: Ask) {
    let member = match what {
        Ask::Suspend => "suspendRequested",
        Ask::Resume => "resumeRequested",
        Ask::Cancel => "cancelRequested",
    };
    bus::spawn(async move {
        if let Ok(conn) = bus::connection(Bus::Session).await {
            let path = view_path(id);
            for iface in ["org.kde.JobViewV2", "org.kde.JobViewV3"] {
                let _ = conn
                    .emit_signal(
                        None::<zbus::names::BusName>,
                        path.as_str(),
                        iface,
                        member,
                        &(),
                    )
                    .await;
            }
        }
    })
    .detach();
}

/// Serves the job server and takes its names (where the shell may own
/// names). Returns whether it owns `org.kde.JobViewServer`.
pub async fn run(deliver: impl Fn(JobMsg) + Send + Sync + 'static) -> bool {
    if !bus::may_own_names(Bus::Session) {
        return false;
    }
    let shared = Arc::new(Shared {
        deliver: Box::new(deliver),
        next_id: AtomicU32::new(0),
        live: Mutex::new(HashMap::new()),
        watches: Mutex::new(HashMap::new()),
        urls: Mutex::new(Vec::new()),
        requires_tracker: std::sync::atomic::AtomicBool::new(false),
    });
    let served = async {
        bus::serve(
            Bus::Session,
            PATH,
            ServerV1 {
                shared: shared.clone(),
            },
        )
        .await?;
        bus::serve(
            Bus::Session,
            PATH,
            ServerV2 {
                shared: shared.clone(),
            },
        )
        .await?;
        bus::serve(
            Bus::Session,
            PATH,
            Kuiserver {
                shared: shared.clone(),
            },
        )
        .await
    };
    if let Err(e) = served.await {
        eprintln!("caelum-shell: {}: {e}", NAMES[0]);
        return false;
    }
    let mut owned = false;
    for (i, name) in NAMES.iter().enumerate() {
        match bus::request_name(Bus::Session, name).await {
            Ok(
                zbus::fdo::RequestNameReply::PrimaryOwner
                | zbus::fdo::RequestNameReply::AlreadyOwner,
            ) => owned |= i == 0,
            Ok(reply) => eprintln!("caelum-shell: {name}: {reply:?} (another server has it)"),
            Err(e) => eprintln!("caelum-shell: {name}: {e}"),
        }
    }
    owned
}

/// Gives the names up (jobs no longer shown in notifications), so
/// applications show their own progress windows again.
pub async fn release() {
    let Ok(conn) = bus::connection(Bus::Session).await else {
        return;
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else {
        return;
    };
    for name in NAMES {
        if let Ok(n) = zbus::names::WellKnownName::try_from(name) {
            let _ = dbus.release_name(n).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Vec<Place> {
        vec![
            Place {
                path: "/home/u".into(),
                title: "Home".into(),
            },
            Place {
                path: "/home/u/Documents".into(),
                title: "Documents".into(),
            },
            Place {
                path: "/".into(),
                title: "/".into(),
            },
        ]
    }

    /// NJ1: two updates applied one after the other equal their merge.
    #[test]
    fn updates_merge_like_they_apply() {
        let a = Update {
            title: Some("Copying".into()),
            percent: Some(10),
            processed: [Some(5), None, None, None],
            ..Update::default()
        };
        let b = Update {
            percent: Some(20),
            suspended: Some(true),
            ..Update::default()
        };
        let mut one = Job::default();
        one.apply(&a);
        one.apply(&b);
        let mut merged = a.clone();
        merged.merge(b);
        let mut two = Job::default();
        two.apply(&merged);
        assert_eq!(one, two);
        assert_eq!((one.percent, one.state), (20, JobState::Suspended));
        // Applying the same update again changes nothing.
        let before = two.clone();
        two.apply(&merged);
        assert_eq!(two, before);
    }

    /// The texts of a KIO copy, as `JobPrivate::text` builds them.
    #[test]
    fn copy_texts_name_the_destination_place() {
        let p = places();
        let mut j = Job {
            dest: "file:///home/u/Documents/x".into(),
            total: [0, 10, 0, 0],
            ..Job::default()
        };
        assert_eq!(j.text(&p), "10 files to Documents/x");
        j.processed[FILES] = 3;
        assert_eq!(j.text(&p), "3 of 10 files to Documents/x");
        j.dest.clear();
        assert_eq!(j.text(&p), "3 of 10 files");
        // One file: the destination is the second field's folder.
        let one = Job {
            total: [300, 1, 0, 0],
            labels: ["Source".into(), "Destination".into()],
            values: ["/tmp/a.iso".into(), "/home/u/Downloads/a.iso".into()],
            ..Job::default()
        };
        assert_eq!(one.text(&p), "a.iso to Home/Downloads");
        assert_eq!(pretty_url("file:///usr/share", &p), "/usr/share");
        assert_eq!(pretty_url("file:///home/u", &p), "Home");
        assert_eq!(
            pretty_url("sftp://me@host/srv", &p),
            "sftp://host/srv"
        );
        let err = Job {
            error: 2,
            error_text: "Disk full".into(),
            ..one.clone()
        };
        assert_eq!(err.text(&p), "Disk full");
    }

    #[test]
    fn headings_remaining_time_and_what_opens() {
        let mut j = Job {
            summary: "Copying".into(),
            total: [100_000_000, 3, 0, 0],
            processed: [40_000_000, 1, 0, 0],
            speed: 2_000_000,
            dest: "file:///home/u/Documents".into(),
            ..Job::default()
        };
        assert_eq!(j.remaining().as_deref(), Some("30 s remaining"));
        j.speed = 200_000;
        assert_eq!(j.remaining().as_deref(), Some("5 min remaining"));
        j.state = JobState::Suspended;
        assert_eq!(j.heading(), "Copying (Paused)");
        assert_eq!(j.remaining(), None);
        assert_eq!(j.effective_dest(), None);
        j.state = JobState::Stopped;
        assert_eq!(j.heading(), "Copying (Finished)");
        assert_eq!(j.effective_dest().as_deref(), Some("file:///home/u/Documents"));
        j.error = 5;
        assert_eq!(j.heading(), "Copying (Failed)");
        assert_eq!(j.effective_dest(), None);
        let single = Job {
            state: JobState::Stopped,
            total: [5, 1, 0, 0],
            values: ["/a/x.png".into(), "/home/u/x.png".into()],
            ..Job::default()
        };
        assert_eq!(
            single.effective_dest().as_deref(),
            Some("file:///home/u/x.png")
        );
        let trash = Job {
            state: JobState::Stopped,
            dest: "trash:/".into(),
            ..Job::default()
        };
        assert_eq!(trash.effective_dest(), None);
    }

    #[test]
    fn details_rows_follow_job_details_qml() {
        let j = Job {
            labels: ["Source".into(), "Destination".into()],
            values: ["/a".into(), "/b".into()],
            total: [2048, 3, 1, 0],
            processed: [1024, 1, 0, 0],
            speed: 1024,
            ..Job::default()
        };
        assert!(j.has_details());
        let rows: Vec<String> = j.details().into_iter().map(|(l, v)| format!("{l}{v}")).collect();
        assert_eq!(
            rows,
            [
                "Source:/a",
                "Destination:/b",
                "1.0 KiB of 2.0 KiB",
                "1 of 3 files",
                "1.0 KiB/s"
            ]
        );
        assert!(!Job::default().has_details());
    }

    #[test]
    fn props_parse_from_the_v3_map() {
        let mut p = HashMap::new();
        p.insert("title".to_owned(), OwnedValue::from(zbus::zvariant::Str::from("Copying")));
        p.insert("percent".to_owned(), OwnedValue::from(42u32));
        p.insert("totalBytes".to_owned(), OwnedValue::from(300u64));
        p.insert(
            "destUrl".to_owned(),
            OwnedValue::from(zbus::zvariant::Str::from("file:///home/u/dst/")),
        );
        p.insert("suspended".to_owned(), OwnedValue::from(false));
        let u = Update::from_props(&p);
        assert_eq!(u.title.as_deref(), Some("Copying"));
        assert_eq!((u.percent, u.total[BYTES]), (Some(42), Some(300)));
        assert_eq!(u.dest.as_deref(), Some("file:///home/u/dst"));
        assert_eq!(u.suspended, Some(false));
        assert_eq!(normalize_url("/x/y"), "file:///x/y");
        assert_eq!(normalize_url("file:///"), "file:///");
        assert_eq!(parent_url("file:///home/u/x.png"), "file:///home/u");
        assert_eq!(parent_url("file:///x.png"), "file:///");
    }

    #[test]
    fn places_come_from_dolphin_s_bookmarks() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xbel>
<xbel>
 <bookmark href="file:///home/u"><title>Home</title></bookmark>
 <bookmark href="file:///home/u/My%20Docs"><title>Docs</title></bookmark>
 <bookmark href="trash:/"><title>Trash</title></bookmark>
</xbel>"#;
        let p = parse_places(xml);
        assert_eq!(
            p.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["/home/u", "/home/u/My Docs"]
        );
        assert_eq!(pretty_url("file:///home/u/My%20Docs/a", &p), "Docs/a");
    }
}
