//! Which activities and virtual desktop each window is on, kept across a
//! compositor restart.
//!
//! When the compositor crashes, `caelum-session` starts it again on the
//! same socket and Qt applications reconnect (`QT_WAYLAND_RECONNECT=1`),
//! mapping their windows anew; without this, every one of them would join
//! the current desktop and activity. KWin keeps these through
//! xdg-session-management, which needs the client's help (and Qt 6.11
//! speaks only the older `xx_session_manager_v1`, so in Plasma 6.8 its
//! windows lose them too). Here the compositor needs none:
//!
//! - It keeps a small file in the runtime directory, rewritten one second
//!   after a window maps, changes or goes, or the current desktop or
//!   activity changes: the current desktop and activity, and for each
//!   window its process, application id, title, desktop and activities.
//!   The runtime directory lives as long as the login, so a new login with
//!   another session id ignores it.
//! - Started again, the compositor reads it back: the desktop and activity
//!   that were current become current again, and for two minutes a window
//!   that maps takes the place of a saved one of the same process and
//!   application (the same title first), its desktop and activities, and
//!   is not focused if they hide it. Window rules apply after, as KWin
//!   applies them after session data.
//!
//! The desktop each activity was last used on (`wm/activities.rs`) is kept
//! across logins too, as KWin keeps it in its state config: written with
//! the file above when it changed since the start, to `$XDG_STATE_HOME/
//! caelum/activity-desktops`, and read at every start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smithay::desktop::Window;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use super::WmData;
use crate::state::State;

/// How long after the start a mapping window may take a saved one's place.
const MATCH_FOR: Duration = Duration::from_secs(120);
/// Changes are written this long after the first one.
const WRITE_AFTER: Duration = Duration::from_secs(1);
const HEADER: &str = "caelum-windows 1";
const DESKTOPS_HEADER: &str = "caelum-activity-desktops 1";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub pid: i32,
    pub app_id: String,
    pub title: String,
    /// `None`: on all desktops.
    pub desktop: Option<u32>,
    /// Empty: on all activities.
    pub activities: Vec<String>,
}

/// What the file holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub session: String,
    pub desktop: u32,
    pub activity: String,
    pub windows: Vec<Saved>,
}

#[derive(Default)]
pub struct Restore {
    /// The windows of the compositor that ran before, not yet matched.
    saved: Vec<Saved>,
    until: Option<Instant>,
    timer: Option<RegistrationToken>,
    /// The activity desktops as last read or written.
    desktops: Arc<Mutex<String>>,
}

/// The activities' desktops as saved: an id and a desktop index a line.
fn desktops_text(d: &BTreeMap<String, u32>) -> String {
    let mut out = format!("{DESKTOPS_HEADER}\n");
    for (id, desktop) in d {
        out += &format!("{}\t{desktop}\n", field(id));
    }
    out
}

/// Empty for anything but that format; bad lines are skipped.
fn parse_desktops(text: &str) -> BTreeMap<String, u32> {
    let mut lines = text.lines();
    if lines.next() != Some(DESKTOPS_HEADER) {
        return BTreeMap::new();
    }
    lines
        .filter_map(|l| {
            let (id, d) = l.split_once('\t')?;
            Some((id.to_owned(), d.parse().ok()?))
        })
        .collect()
}

fn desktops_path() -> PathBuf {
    caelum_config::paths::state_dir().join("activity-desktops")
}

/// Tabs and line breaks would end a field.
fn field(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

impl Snapshot {
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "{HEADER}\nsession\t{}\ndesktop\t{}\nactivity\t{}\n",
            field(&self.session),
            self.desktop,
            field(&self.activity)
        );
        for w in &self.windows {
            let desktop = w.desktop.map_or_else(|| "*".to_owned(), |d| d.to_string());
            out += &format!(
                "window\t{}\t{desktop}\t{}\t{}\t{}\n",
                w.pid,
                w.activities
                    .iter()
                    .map(|a| field(a))
                    .collect::<Vec<_>>()
                    .join(","),
                field(&w.app_id),
                field(&w.title)
            );
        }
        out
    }

    /// `None` for anything but this format.
    pub fn parse(text: &str) -> Option<Snapshot> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let mut s = Snapshot::default();
        for line in lines {
            let mut f = line.split('\t');
            match f.next()? {
                "session" => s.session = f.next()?.to_owned(),
                "desktop" => s.desktop = f.next()?.parse().ok()?,
                "activity" => s.activity = f.next()?.to_owned(),
                "window" => {
                    let pid = f.next()?.parse().ok()?;
                    let desktop = match f.next()? {
                        "*" => None,
                        d => Some(d.parse().ok()?),
                    };
                    let activities = f.next()?;
                    s.windows.push(Saved {
                        pid,
                        desktop,
                        activities: activities
                            .split(',')
                            .filter(|a| !a.is_empty())
                            .map(str::to_owned)
                            .collect(),
                        app_id: f.next()?.to_owned(),
                        title: f.next()?.to_owned(),
                    });
                }
                _ => {}
            }
        }
        Some(s)
    }
}

/// The saved window a new one of `pid` and `app_id` titled `title` takes
/// the place of: the first with the same title, else the first of that
/// process and application.
fn find(saved: &[Saved], pid: i32, app_id: &str, title: &str) -> Option<usize> {
    let same = |s: &Saved| s.pid == pid && s.app_id == app_id;
    saved
        .iter()
        .position(|s| same(s) && s.title == title)
        .or_else(|| saved.iter().position(same))
}

/// The login this compositor belongs to.
fn session() -> String {
    std::env::var("XDG_SESSION_ID").unwrap_or_default()
}

impl State {
    fn wm_restore_path(&self) -> PathBuf {
        caelum_config::paths::runtime_dir().join(format!("caelum-{}.windows", self.socket_name))
    }

    /// At start: the previous compositor's state, if it ran in this login,
    /// and the activities' desktops.
    pub fn wm_restore_load(&mut self) {
        let text = std::fs::read_to_string(desktops_path()).unwrap_or_default();
        let desktops = parse_desktops(&text);
        let restarted = self.wm_restore_snapshot();
        // After the snapshot's activity switch, which notes a desktop for
        // the activity it leaves.
        self.wm_activities_desktops_loaded(desktops, !restarted);
        // What the start shows counts as written: the file changes only
        // when a desktop or activity does, not because a compositor read
        // it (a start on the fallback activity would add it).
        let text = desktops_text(&self.wm_activities_desktops());
        self.wm.restore.desktops = Arc::new(Mutex::new(text));
    }

    /// The previous compositor's desktop, activity and windows; whether it
    /// ran in this login.
    fn wm_restore_snapshot(&mut self) -> bool {
        let Some(s) = std::fs::read_to_string(self.wm_restore_path())
            .ok()
            .and_then(|t| Snapshot::parse(&t))
        else {
            return false;
        };
        if s.session != session() {
            return false;
        }
        tracing::info!(
            windows = s.windows.len(),
            "restoring desktops and activities after a restart"
        );
        if s.desktop < self.wm_desktop_count() {
            self.wm.desktop = s.desktop;
        }
        let _ = self.wm_switch_activity(&s.activity);
        self.wm.restore.saved = s.windows;
        self.wm.restore.until = Some(Instant::now() + MATCH_FOR);
        true
    }

    /// Hook (`wm_map`): a window of the previous compositor maps again.
    /// Returns whether it took a saved window's place.
    pub fn wm_restore_window(&mut self, w: &Window) -> bool {
        let r = &mut self.wm.restore;
        if r.until.is_some_and(|t| Instant::now() > t) {
            r.saved.clear();
            r.until = None;
        }
        if self.wm.restore.saved.is_empty() {
            return false;
        }
        let Some(pid) = self.wm_pid(w) else {
            return false;
        };
        let info = self.wm_window_info(w);
        let Some(i) = find(&self.wm.restore.saved, pid, &info.app_id, &info.title) else {
            return false;
        };
        let s = self.wm.restore.saved.remove(i);
        let desktop = s.desktop.filter(|d| *d < self.wm_desktop_count());
        if desktop.is_some() || s.desktop.is_none() {
            WmData::get(w).desktop.set(desktop);
        }
        let activities: Vec<String> = s
            .activities
            .into_iter()
            .filter(|a| self.wm_activity_kept(a))
            .collect();
        super::activities::set_window_activities(w, activities);
        true
    }

    /// Hook: something the file holds changed; it is written a second
    /// later.
    pub fn wm_restore_dirty(&mut self) {
        if self.wm.restore.timer.is_some() {
            return;
        }
        self.wm.restore.timer = self
            .loop_handle
            .insert_source(Timer::from_duration(WRITE_AFTER), |_, _, state| {
                state.wm.restore.timer = None;
                state.wm_restore_write();
                TimeoutAction::Drop
            })
            .ok();
    }

    fn wm_restore_write(&mut self) {
        let windows = self
            .wm
            .stack
            .iter()
            .filter_map(|w| {
                let pid = self.wm_pid(w)?;
                let info = self.wm_window_info(w);
                (!info.xwayland).then_some(Saved {
                    pid,
                    app_id: info.app_id,
                    title: info.title,
                    desktop: info.desktop,
                    activities: info.activities,
                })
            })
            .collect();
        let s = Snapshot {
            session: session(),
            desktop: self.wm.desktop,
            activity: self.wm.activities.current().to_owned(),
            windows,
        };
        let path = self.wm_restore_path();
        let text = desktops_text(&self.wm_activities_desktops());
        let written = self.wm.restore.desktops.clone();
        // In a thread: on a busy disk this took up to 0.7 s, and everything
        // on the screen stood still. The lock also keeps two of them apart.
        let write = move || {
            let mut written = written.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = replace(&path, &s.to_text()) {
                tracing::warn!(path = %path.display(), "cannot save the windows' desktops and activities: {e}");
            }
            if text != *written {
                let path = desktops_path();
                match replace(&path, &text) {
                    Ok(()) => *written = text,
                    Err(e) => {
                        tracing::warn!(path = %path.display(), "cannot save the activities' desktops: {e}")
                    }
                }
            }
        };
        let thread = std::thread::Builder::new().name("restore".into());
        if let Err(e) = thread.spawn(write) {
            tracing::warn!("cannot save the windows' desktops and activities: {e}");
        }
    }
}

/// Writes `text` beside `path` and renames it, so it is never half there.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_added_extension("new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(pid: i32, app_id: &str, title: &str) -> Saved {
        Saved {
            pid,
            app_id: app_id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_file_reads_back_what_was_written() {
        let s = Snapshot {
            session: "3".into(),
            desktop: 2,
            activity: "a".into(),
            windows: vec![
                Saved {
                    desktop: Some(1),
                    activities: vec!["a".into(), "b".into()],
                    ..saved(10, "org.kde.dolphin", "Home\tDolphin")
                },
                saved(11, "org.kde.konsole", ""),
            ],
        };
        let back = Snapshot::parse(&s.to_text()).unwrap();
        assert_eq!(back.windows[0].title, "Home Dolphin");
        assert_eq!(back.windows[0].desktop, Some(1));
        assert_eq!(back.windows[1].desktop, None);
        assert!(back.windows[1].activities.is_empty());
        assert_eq!(
            (back.session.as_str(), back.desktop, back.activity.as_str()),
            ("3", 2, "a")
        );
        assert_eq!(Snapshot::parse("something else\n"), None);
    }

    #[test]
    fn the_activities_desktops_read_back() {
        let d: BTreeMap<String, u32> = [("a1b2".into(), 1), ("c\td".into(), 0)].into();
        let back = parse_desktops(&desktops_text(&d));
        assert_eq!(back, [("a1b2".into(), 1), ("c d".into(), 0)].into());
        assert!(parse_desktops("caelum-windows 1\na\t1\n").is_empty());
        let bad = format!("{DESKTOPS_HEADER}\na\tx\nb\t2\nc\n");
        assert_eq!(parse_desktops(&bad), [("b".into(), 2)].into());
    }

    #[test]
    fn a_window_takes_the_place_of_its_own_process_and_title_first() {
        let v = [
            saved(10, "konsole", "one"),
            saved(10, "konsole", "two"),
            saved(12, "konsole", "two"),
        ];
        assert_eq!(find(&v, 10, "konsole", "two"), Some(1));
        assert_eq!(find(&v, 10, "konsole", "renamed"), Some(0));
        assert_eq!(find(&v, 12, "dolphin", "two"), None);
        assert_eq!(find(&v, 13, "konsole", "one"), None);
    }
}
