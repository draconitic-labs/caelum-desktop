//! KWin's Windows runner (`src/plugins/krunner-integration/
//! windowsrunnerinterface.cpp`, KWin 6.8.4): `org.kde.krunner1` on
//! `/WindowsRunner` of `org.kde.KWin`, where
//! `/usr/share/krunner/dbusplugins/kwin-runner-windows.desktop` sends
//! KRunner, Kickoff and Caelum's launcher (caelum-shell's `runners/dbus.rs`).
//! It finds open windows by caption or application, and desktops by name.
//! A query ending in a keyword (`close`, `min`, `max`, `fullscreen`,
//! `keep above`, ...) acts on the window instead of activating it, and
//! `window name=… appname=… desktop=…` filters the windows.
//!
//! The matching is KWin's, step for step, over the windows the main loop
//! sends ([`Win`], in creation order like KWin's `Workspace::windows()`)
//! and the desktops this thread mirrors (ids as `/VirtualDesktopManager`
//! gives them). Caelum treats every managed window as a normal window, as
//! `getWindowInfo` does. It has no shading and no keep-below, so those
//! actions do nothing, as shading does in KWin.

use smithay::reexports::calloop::channel::Sender;
use std::collections::HashMap;
use zbus::zvariant::{OwnedValue, Value};

use super::dbus::Call;
use super::desktops::Desktops;

/// `KRunner::QueryMatch::CategoryRelevance::Highest` and the runner's
/// `LowCategoryRelevance` (`dbusutils_p.h`).
const HIGHEST: i32 = 100;
const LOW: i32 = 30;

/// `WindowsRunnerAction`; its number starts a match id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Activate,
    Close,
    Minimize,
    Maximize,
    Fullscreen,
    Shade,
    KeepAbove,
    KeepBelow,
    ActivateDesktop,
}

impl Action {
    /// `WindowsRunnerAction(parts[0].toInt())`: text that is not a number
    /// reads as 0, Activate.
    fn from_id(s: &str) -> Option<Action> {
        use Action::*;
        let all = [
            Activate,
            Close,
            Minimize,
            Maximize,
            Fullscreen,
            Shade,
            KeepAbove,
            KeepBelow,
            ActivateDesktop,
        ];
        all.get(s.trim().parse::<usize>().unwrap_or(0)).copied()
    }
}

/// The keywords a query may end with, in the order `Match` tries them.
const KEYWORDS: [(&str, Action); 10] = [
    ("activate", Action::Activate),
    ("close", Action::Close),
    ("min", Action::Minimize),
    ("minimize", Action::Minimize),
    ("max", Action::Maximize),
    ("maximize", Action::Maximize),
    ("fullscreen", Action::Fullscreen),
    ("shade", Action::Shade),
    ("keep above", Action::KeepAbove),
    ("keep below", Action::KeepBelow),
];

/// A window as the runner sees it.
#[derive(Clone, Debug, Default)]
pub struct Win {
    /// The IPC id; its uuid ([`super::window_uuid`]) is KWin's `internalId`.
    pub id: u64,
    pub caption: String,
    /// `resourceClass()`: the app id, or the X11 class.
    pub app: String,
    /// The icon name (filled on the D-Bus thread).
    pub icon: String,
    /// `None`: on all desktops.
    pub desktop: Option<u32>,
    /// `isMaximizable()`: the client allows resizing.
    pub maximizable: bool,
}

/// A `RemoteMatch` before it is put on the bus.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub text: String,
    pub icon: String,
    pub category_relevance: i32,
    pub relevance: f64,
    pub subtext: String,
}

/// `RemoteMatch` on the bus: `(sssida{sv})`.
pub type RemoteMatch = (
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, OwnedValue>,
);

/// `Qt::CaseInsensitive` compares case-folded characters one by one.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

fn starts_ci(s: &str, p: &str) -> bool {
    fold(s).starts_with(&fold(p))
}

fn ends_ci(s: &str, p: &str) -> bool {
    fold(s).ends_with(&fold(p))
}

fn contains_ci(s: &str, p: &str) -> bool {
    fold(s).contains(&fold(p))
}

/// `QString::lastIndexOf` (case-sensitive), in UTF-16 units; -1 if absent.
fn last_index_of(s: &str, p: &str) -> isize {
    s.rfind(p)
        .map_or(-1, |b| s[..b].encode_utf16().count() as isize)
}

/// `QString::left(n)`: the whole string when `n` is negative or past the end.
fn left(s: &str, n: isize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    match usize::try_from(n) {
        Ok(n) if n < u.len() => String::from_utf16_lossy(&u[..n]),
        _ => s.to_owned(),
    }
}

/// `QString::mid(pos)`: empty past the end.
fn mid(s: &str, pos: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    u.get(pos..)
        .map(String::from_utf16_lossy)
        .unwrap_or_default()
}

/// `window->desktops().contains(d) || window->isOnAllDesktops()`.
fn on(w: &Win, d: u32) -> bool {
    w.desktop.is_none_or(|x| x == d)
}

/// `actionSupported`.
fn supported(w: &Win, action: Action) -> bool {
    match action {
        Action::Maximize => w.maximizable,
        Action::Shade => false,
        _ => true,
    }
}

fn desktop_match(desks: &Desktops, i: usize, action: Action, relevance: f64) -> Found {
    let name = desks.names[i].clone();
    Found {
        id: format!("{}_{}", action as i32, desks.ids[i]),
        subtext: format!("Switch to desktop {name}"),
        text: name,
        icon: "user-desktop".into(),
        category_relevance: HIGHEST,
        relevance,
    }
}

fn window_match(
    w: &Win,
    desks: &Desktops,
    action: Action,
    relevance: f64,
    category_relevance: i32,
) -> Found {
    // The current desktop, unless the window is only on another one.
    let target = match w.desktop {
        Some(d) if d != desks.current => d,
        _ => desks.current,
    };
    let on = desks
        .names
        .get(target as usize)
        .cloned()
        .unwrap_or_default();
    let subtext = match action {
        Action::Close => format!("Close running window on {on}"),
        Action::Minimize => format!("(Un)minimize running window on {on}"),
        Action::Maximize => format!("Maximize/restore running window on {on}"),
        Action::Fullscreen => format!("Toggle fullscreen for running window on {on}"),
        Action::Shade => format!("(Un)shade running window on {on}"),
        Action::KeepAbove => format!("Toggle keep above for running window on {on}"),
        Action::KeepBelow => format!("Toggle keep below running window on {on}"),
        Action::Activate | Action::ActivateDesktop => format!("Activate running window on {on}"),
    };
    Found {
        id: format!("{}_{}", action as i32, super::window_uuid(w.id)),
        text: w.caption.clone(),
        icon: w.icon.clone(),
        category_relevance,
        relevance,
        subtext,
    }
}

/// `WindowsRunner::Match`.
pub fn matches(query: &str, wins: &[Win], desks: &Desktops) -> Vec<Found> {
    let mut wins: Vec<&Win> = wins.iter().collect();
    wins.sort_by_key(|w| w.id);
    let mut out = Vec::new();

    let mut term = query.to_owned();
    let mut action = Action::Activate;
    if let Some(&(keyword, a)) = KEYWORDS.iter().find(|(k, _)| ends_ci(&term, k)) {
        action = a;
        term = left(&term, last_index_of(&term, keyword) - 1);
    }

    // "window", then name=, appname=, desktop= restrict the list.
    if starts_ci(&term, "window") {
        let keywords: Vec<&str> = term.split(' ').collect();
        let mut name = String::new();
        let mut app = String::new();
        let mut target: Option<u32> = None;
        for k in &keywords {
            if k.ends_with('=') {
                continue;
            }
            let value = || k.split('=').nth(1).unwrap_or_default().to_owned();
            if starts_ci(k, "name=") {
                name = value();
            } else if starts_ci(k, "appname=") {
                app = value();
            } else if starts_ci(k, "desktop=") {
                let id = value();
                let number = id.trim().parse::<u32>().unwrap_or(0);
                for (i, n) in desks.names.iter().enumerate() {
                    if contains_ci(n, &id) || i as u32 + 1 == number {
                        target = Some(i as u32);
                    }
                }
            } else if name.is_empty() && !k.contains('=') && (!app.is_empty() || target.is_some()) {
                name = (*k).to_owned();
            }
        }
        for w in &wins {
            if !name.is_empty() && !starts_ci(&w.caption, &name) {
                continue;
            }
            if !app.is_empty() && !contains_ci(&w.app, &app) {
                continue;
            }
            if target.is_some_and(|d| !on(w, d)) {
                continue;
            }
            if name.is_empty() && app.is_empty() && target.is_none() {
                let test = mid(&term, keywords[0].encode_utf16().count() + 1);
                if !contains_ci(&w.caption, &test) && !contains_ci(&w.app, &test) {
                    continue;
                }
            }
            if supported(w, action) {
                out.push(window_match(w, desks, action, 1.0, HIGHEST));
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    // "desktop" alone lists every desktop.
    let mut desktop_added = false;
    if starts_ci(&term, "desktop") && term.split(' ').count() == 1 {
        for i in 0..desks.names.len() {
            out.push(desktop_match(desks, i, Action::ActivateDesktop, 1.0));
            desktop_added = true;
        }
    }

    for w in &wins {
        if starts_ci(&w.caption, &term) || starts_ci(&w.app, &term) {
            out.push(window_match(w, desks, action, 0.8, HIGHEST));
        } else if (contains_ci(&w.caption, &term) || contains_ci(&w.app, &term))
            && supported(w, action)
        {
            out.push(window_match(w, desks, action, 0.7, LOW));
        }
    }

    for (i, n) in desks.names.iter().enumerate() {
        if !contains_ci(n, &term) {
            continue;
        }
        if !desktop_added && i as u32 != desks.current {
            out.push(desktop_match(desks, i, Action::ActivateDesktop, 0.8));
        }
        // The windows on that desktop, lower.
        for w in &wins {
            if on(w, i as u32) && supported(w, action) {
                out.push(window_match(w, desks, action, 0.5, LOW));
            }
        }
    }
    out
}

/// What `Run(id, actionId)` asks: `<action>_<object>`, anything else
/// nothing (the object is a desktop id or a window uuid).
pub fn parse_run(id: &str) -> Option<(Action, &str)> {
    let parts: Vec<&str> = id.split('_').collect();
    let [action, object] = parts.as_slice() else {
        return None;
    };
    Some((Action::from_id(action)?, object))
}

fn remote(f: Found) -> RemoteMatch {
    let mut props = HashMap::new();
    let subtext = Value::from(f.subtext)
        .try_to_owned()
        .expect("no file descriptors in a string");
    props.insert("subtext".to_owned(), subtext);
    (
        f.id,
        f.text,
        f.icon,
        f.category_relevance,
        f.relevance,
        props,
    )
}

/// The object on `/WindowsRunner`.
pub struct WindowsRunner {
    pub calls: Sender<Call>,
    pub mirror: super::settings_dbus::Shared,
}

impl WindowsRunner {
    fn desktops(&self) -> Desktops {
        self.mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .desktops
            .clone()
    }
}

#[zbus::interface(name = "org.kde.krunner1")]
impl WindowsRunner {
    /// The runner has no actions of its own.
    #[zbus(name = "Actions")]
    fn actions(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    #[zbus(name = "Match")]
    async fn find(&self, query: String) -> Vec<RemoteMatch> {
        let (reply, answer) = async_channel::bounded(1);
        if self.calls.send(Call::Windows { reply }).is_err() {
            return Vec::new();
        }
        let mut wins = answer.recv().await.unwrap_or_default();
        // Desktop files are read here, off the compositor's loop.
        for w in &mut wins {
            w.icon = crate::wm::icons::icon_name(&w.app);
        }
        matches(&query, &wins, &self.desktops())
            .into_iter()
            .map(remote)
            .collect()
    }

    #[zbus(name = "Run")]
    fn run(&self, id: String, _action_id: String) {
        let Some((action, object)) = parse_run(&id) else {
            return;
        };
        if action == Action::ActivateDesktop {
            if let Some(i) = self.desktops().index_of(object) {
                super::settings_dbus::switch_desktop(
                    &self.mirror,
                    &self.calls,
                    Some(i as i32 + 1),
                    0,
                );
            }
        } else if let Some(id) = super::window_id(object) {
            let _ = self.calls.send(Call::WindowsRun { id, action });
        }
    }
}

impl crate::state::State {
    /// The managed windows, for [`Call::Windows`].
    pub(super) fn kwin_windows(&self) -> Vec<Win> {
        self.wm
            .stack
            .iter()
            .map(|w| Win {
                id: crate::shell::window_id(w),
                caption: crate::wm::caption(w),
                app: crate::wm::app_id(w),
                icon: String::new(),
                desktop: crate::wm::WmData::get(w).desktop.get(),
                maximizable: self.wm_resizable(w),
            })
            .collect()
    }

    /// `WindowsRunner::Run` on a window.
    pub(super) fn kwin_windows_run(&mut self, id: u64, action: Action) {
        let Some(w) = self.wm_window_by_id(id) else {
            return;
        };
        let d = crate::wm::WmData::get(&w);
        match action {
            Action::Activate => self.wm_activate(&w),
            Action::Close => self.wm_close(&w),
            Action::Minimize => self.wm_set_minimized(&w, !d.minimized.get()),
            Action::Maximize => self.wm_toggle_maximize(&w),
            Action::Fullscreen => self.wm_toggle_fullscreen(&w),
            Action::KeepAbove => self.wm_set_keep_above(&w, !d.keep_above.get()),
            Action::KeepBelow => self.wm_set_keep_below(&w, !d.keep_below.get()),
            Action::Shade | Action::ActivateDesktop => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desks() -> Desktops {
        Desktops {
            ids: vec!["{d1}".into(), "{d2}".into(), "{d3}".into()],
            names: vec!["Desktop 1".into(), "Work".into(), "Desktop 3".into()],
            rows: 1,
            current: 0,
        }
    }

    fn win(id: u64, caption: &str, app: &str, desktop: Option<u32>) -> Win {
        Win {
            id,
            caption: caption.into(),
            app: app.into(),
            icon: app.into(),
            desktop,
            maximizable: true,
        }
    }

    fn wins() -> Vec<Win> {
        vec![
            win(3, "Inbox - Thunderbird", "org.mozilla.Thunderbird", Some(1)),
            win(1, "Mozilla Firefox", "firefox", Some(0)),
            win(2, "~ : bash — Konsole", "org.kde.konsole", None),
        ]
    }

    fn ids(v: &[Found]) -> Vec<String> {
        v.iter()
            .map(|f| {
                format!(
                    "{} {} {} {}",
                    f.id, f.text, f.category_relevance, f.relevance
                )
            })
            .collect()
    }

    #[test]
    fn caption_and_app_prefixes_rank_above_contains() {
        let got = matches("fire", &wins(), &desks());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, format!("0_{}", super::super::window_uuid(1)));
        assert_eq!((got[0].category_relevance, got[0].relevance), (100, 0.8));
        assert_eq!(got[0].subtext, "Activate running window on Desktop 1");
        assert_eq!(got[0].icon, "firefox");
        // "box" is inside the caption only: low, 0.7.
        let got = matches("box", &wins(), &desks());
        assert_eq!(
            ids(&got),
            [format!(
                "0_{} Inbox - Thunderbird 30 0.7",
                super::super::window_uuid(3)
            )]
        );
        // A window only on another desktop names that desktop.
        assert_eq!(got[0].subtext, "Activate running window on Work");
    }

    #[test]
    fn keyword_actions() {
        let got = matches("konsole close", &wins(), &desks());
        assert_eq!(got.len(), 1);
        assert!(got[0].id.starts_with("1_{"));
        assert_eq!(got[0].subtext, "Close running window on Desktop 1");
        // "min" is tried before "minimize"; both are Minimize.
        assert!(
            matches("firefox minimize", &wins(), &desks())[0]
                .id
                .starts_with("2_")
        );
        assert!(
            matches("Firefox MAX", &wins(), &desks()).is_empty(),
            "lastIndexOf is case-sensitive: the term keeps \"MAX\""
        );
        // A fixed-size window is not offered for maximizing, except on a prefix.
        let mut w = wins();
        w[1].maximizable = false;
        assert_eq!(matches("refox max", &w, &desks()), []);
        assert_eq!(matches("firefox max", &w, &desks()).len(), 1);
        // Keep below is offered on a contained match, as in KWin.
        let below = matches("bash keep below", &wins(), &desks());
        assert_eq!(below.len(), 1);
        assert_eq!(below[0].id, format!("7_{}", super::super::window_uuid(2)));
        assert_eq!(
            below[0].subtext,
            "Toggle keep below running window on Desktop 1"
        );
        // Shading is unsupported: only a prefix lists it, as in KWin.
        assert_eq!(matches("zilla shade", &wins(), &desks()), []);
        assert!(
            matches("mozilla shade", &wins(), &desks())[0]
                .id
                .starts_with("5_")
        );
    }

    #[test]
    fn window_keyword_filters() {
        let all = matches("window", &wins(), &desks());
        assert_eq!(
            all.iter().map(|f| f.text.as_str()).collect::<Vec<_>>(),
            [
                "Mozilla Firefox",
                "~ : bash — Konsole",
                "Inbox - Thunderbird"
            ]
        );
        assert!(
            all.iter()
                .all(|f| f.category_relevance == 100 && f.relevance == 1.0)
        );
        let got = matches("window appname=konsole", &wins(), &desks());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "~ : bash — Konsole");
        // desktop= by name or 1-based number; windows on all desktops count.
        let got = matches("window desktop=work", &wins(), &desks());
        assert_eq!(
            got.iter().map(|f| f.text.as_str()).collect::<Vec<_>>(),
            ["~ : bash — Konsole", "Inbox - Thunderbird"]
        );
        assert_eq!(
            ids(&got),
            ids(&matches("window desktop=2", &wins(), &desks()))
        );
        // A bare word names the window once another filter is set.
        let got = matches("window desktop=1 moz", &wins(), &desks());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "Mozilla Firefox");
        // Without filters, the rest of the term is searched.
        let got = matches("window thunder", &wins(), &desks());
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn desktops() {
        let got = matches("desktop", &wins(), &desks());
        let desktops: Vec<_> = got
            .iter()
            .filter(|f| f.icon == "user-desktop")
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(desktops, ["8_{d1}", "8_{d2}", "8_{d3}"]);
        assert_eq!(got[0].subtext, "Switch to desktop Desktop 1");
        // Each desktop's name contains "desktop": its windows follow at 0.5.
        let work = matches("wor", &wins(), &desks());
        assert_eq!(work[0].id, "8_{d2}");
        assert_eq!(work[0].relevance, 0.8);
        assert_eq!(
            work.iter()
                .skip(1)
                .map(|f| (f.text.as_str(), f.relevance))
                .collect::<Vec<_>>(),
            [("~ : bash — Konsole", 0.5), ("Inbox - Thunderbird", 0.5)]
        );
        // The current desktop is not offered.
        assert!(
            matches("desktop 1", &wins(), &desks())
                .iter()
                .all(|f| f.id != "8_{d1}")
        );
    }

    #[test]
    fn run_ids() {
        let uuid = super::super::window_uuid(7);
        assert_eq!(
            parse_run(&format!("6_{uuid}")),
            Some((Action::KeepAbove, uuid.as_str()))
        );
        assert_eq!(parse_run("8_{d2}"), Some((Action::ActivateDesktop, "{d2}")));
        assert_eq!(parse_run("x_{d2}"), Some((Action::Activate, "{d2}")));
        assert_eq!(parse_run("9_{d2}"), None);
        assert_eq!(parse_run("1_a_b"), None);
        assert_eq!(
            super::super::window_id(parse_run(&format!("0_{uuid}")).unwrap().1),
            Some(7)
        );
    }

    #[test]
    fn wire_type() {
        use zbus::zvariant::Type;
        assert_eq!(<Vec<RemoteMatch>>::SIGNATURE.to_string(), "a(sssida{sv})");
        let r = remote(matches("fire", &wins(), &desks()).remove(0));
        let subtext = r.5.get("subtext").map(|v| match &**v {
            Value::Str(s) => s.as_str().to_owned(),
            _ => String::new(),
        });
        assert_eq!(
            subtext.as_deref(),
            Some("Activate running window on Desktop 1")
        );
    }
}
