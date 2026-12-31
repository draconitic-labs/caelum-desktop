//! Notification settings: Plasma's Notifications page (`plasmanotifyrc`,
//! with `/etc/xdg/plasmanotifyrc` under it), as libnotificationmanager
//! 6.8 reads it (`kcfg/*.kcfg`, `Settings::Private::groupBehavior`).
//!
//! `[DoNotDisturb] Until` and `NotificationSoundsMuted` are plasmashell's
//! own state, and `Seen` only lists applications on the page; none of them
//! are settings here.

use crate::kconfig::{Cascade, KConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The name applications without a desktop entry are configured under.
pub const OTHER: &str = "@other";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    pub popup_position: PopupPosition,
    /// How long a popup stays when its sender leaves it to the server, in ms.
    pub popup_timeout_ms: u32,
    /// The countdown ring around a popup's close button.
    pub show_popup_timeout: bool,
    pub low_priority_popups: bool,
    pub low_priority_history: bool,
    /// Critical notifications still pop up in Do Not Disturb.
    pub critical_in_do_not_disturb: bool,
    pub do_not_disturb: DoNotDisturb,
    pub jobs: NotificationJobs,
    /// Unread counts on task manager buttons.
    pub badges_in_task_manager: bool,
    /// By desktop entry (`org.kde.dolphin`), and [`OTHER`].
    pub apps: BTreeMap<String, NotifyBehavior>,
    /// By KNotification component (the `x-kde-appname` hint).
    pub services: BTreeMap<String, NotifyBehavior>,
}

impl Default for Notifications {
    fn default() -> Self {
        Notifications {
            popup_position: PopupPosition::CloseToWidget,
            popup_timeout_ms: 5000,
            show_popup_timeout: true,
            low_priority_popups: true,
            low_priority_history: false,
            critical_in_do_not_disturb: true,
            do_not_disturb: DoNotDisturb::default(),
            jobs: NotificationJobs::default(),
            badges_in_task_manager: true,
            apps: BTreeMap::new(),
            services: BTreeMap::new(),
        }
    }
}

/// Where popups appear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopupPosition {
    /// Near the notifications icon: the panel's edge, the icon's half.
    #[default]
    CloseToWidget,
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl PopupPosition {
    const KDE: [(&'static str, PopupPosition); 7] = [
        ("CloseToWidget", PopupPosition::CloseToWidget),
        ("TopLeft", PopupPosition::TopLeft),
        ("TopCenter", PopupPosition::TopCenter),
        ("TopRight", PopupPosition::TopRight),
        ("BottomLeft", PopupPosition::BottomLeft),
        ("BottomCenter", PopupPosition::BottomCenter),
        ("BottomRight", PopupPosition::BottomRight),
    ];

    /// KConfigXT writes an enum as its choice name; an index also reads.
    pub fn from_kde(s: &str) -> Option<PopupPosition> {
        let s = s.trim();
        if let Ok(i) = s.parse::<usize>() {
            return Self::KDE.get(i).map(|c| c.1);
        }
        Self::KDE.iter().find(|c| c.0.eq_ignore_ascii_case(s)).map(|c| c.1)
    }
}

/// When Do Not Disturb turns on by itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DoNotDisturb {
    /// One screen shows what another does (a projector).
    pub when_screens_mirrored: bool,
    /// An application shares the screen (through the portal).
    pub when_screen_sharing: bool,
    /// The focused window is fullscreen.
    pub when_fullscreen: bool,
}

impl Default for DoNotDisturb {
    fn default() -> Self {
        DoNotDisturb { when_screens_mirrored: true, when_screen_sharing: true, when_fullscreen: true }
    }
}

/// Application progress (copies, downloads) in notifications.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationJobs {
    pub in_notifications: bool,
    /// A running job's popup stays until the job ends.
    pub permanent_popups: bool,
}

impl Default for NotificationJobs {
    fn default() -> Self {
        NotificationJobs { in_notifications: true, permanent_popups: true }
    }
}

/// One application's or service's choices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyBehavior {
    pub show_popups: bool,
    /// Popups even in Do Not Disturb (only with `show_popups`).
    pub show_popups_in_do_not_disturb: bool,
    pub show_in_history: bool,
    pub show_badges: bool,
}

impl Default for NotifyBehavior {
    fn default() -> Self {
        NotifyBehavior { show_popups: true, show_popups_in_do_not_disturb: false, show_in_history: true, show_badges: true }
    }
}

impl NotifyBehavior {
    /// `groupBehavior`: "show popups in dnd mode implies the show popups".
    pub fn popups_in_do_not_disturb(&self) -> bool {
        self.show_popups && self.show_popups_in_do_not_disturb
    }
}

/// `plasmanotifyrc` as KConfig reads it: the user's file, `kdedefaults`,
/// then each of `$XDG_CONFIG_DIRS` (default `/etc/xdg`, where Plasma ships
/// its per-application defaults).
pub fn cascade(config_home: &Path, config_dirs: &[PathBuf]) -> Cascade {
    let mut files = vec![KConfig::open(&config_home.join("plasmanotifyrc")), KConfig::open(&config_home.join("kdedefaults/plasmanotifyrc"))];
    files.extend(config_dirs.iter().map(|d| KConfig::open(&d.join("plasmanotifyrc"))));
    Cascade(files)
}

/// `$XDG_CONFIG_DIRS`, or `/etc/xdg`.
pub fn config_dirs() -> Vec<PathBuf> {
    let dirs = std::env::var("XDG_CONFIG_DIRS").unwrap_or_default();
    let dirs: Vec<PathBuf> = dirs.split(':').filter(|d| d.starts_with('/')).map(PathBuf::from).collect();
    if dirs.is_empty() { vec![PathBuf::from("/etc/xdg")] } else { dirs }
}

/// The settings from the cascade (missing keys keep Plasma's defaults).
pub fn read(c: &Cascade) -> Notifications {
    let mut n = Notifications::default();
    let flag = |group: &str, key: &str, slot: &mut bool| {
        if let Some(v) = c.get(&[group], key).and_then(kde_bool) {
            *slot = v;
        }
    };
    flag("Notifications", "CriticalInDndMode", &mut n.critical_in_do_not_disturb);
    flag("Notifications", "LowPriorityPopups", &mut n.low_priority_popups);
    flag("Notifications", "LowPriorityHistory", &mut n.low_priority_history);
    flag("Notifications", "ShowPopupTimeout", &mut n.show_popup_timeout);
    if let Some(p) = c.get(&["Notifications"], "PopupPosition").and_then(PopupPosition::from_kde) {
        n.popup_position = p;
    }
    if let Some(ms) = c.get(&["Notifications"], "PopupTimeout").and_then(|v| v.trim().parse::<u32>().ok()) {
        n.popup_timeout_ms = ms;
    }
    flag("DoNotDisturb", "WhenScreensMirrored", &mut n.do_not_disturb.when_screens_mirrored);
    flag("DoNotDisturb", "WhenScreenSharing", &mut n.do_not_disturb.when_screen_sharing);
    flag("DoNotDisturb", "WhenFullscreen", &mut n.do_not_disturb.when_fullscreen);
    flag("Jobs", "InNotifications", &mut n.jobs.in_notifications);
    flag("Jobs", "PermanentPopups", &mut n.jobs.permanent_popups);
    flag("Badges", "InTaskManager", &mut n.badges_in_task_manager);
    n.apps = behaviors(c, "Applications");
    n.services = behaviors(c, "Services");
    n
}

/// Every `[parent][name]` group of the cascade that sets a behaviour; one
/// that sets none (only `Seen`) is left out, its defaults apply.
fn behaviors(c: &Cascade, parent: &str) -> BTreeMap<String, NotifyBehavior> {
    let mut names: Vec<String> = Vec::new();
    for file in &c.0 {
        for g in file.groups() {
            if g.len() == 2 && g[0] == parent && !names.contains(&g[1]) {
                names.push(g[1].clone());
            }
        }
    }
    let mut out = BTreeMap::new();
    for name in names {
        let get = |key: &str| c.get(&[parent, &name], key).and_then(kde_bool);
        let keys = [get("ShowPopups"), get("ShowPopupsInDndMode"), get("ShowInHistory"), get("ShowBadges")];
        if keys.iter().all(Option::is_none) {
            continue;
        }
        let d = NotifyBehavior::default();
        out.insert(
            name,
            NotifyBehavior {
                show_popups: keys[0].unwrap_or(d.show_popups),
                show_popups_in_do_not_disturb: keys[1].unwrap_or(d.show_popups_in_do_not_disturb),
                show_in_history: keys[2].unwrap_or(d.show_in_history),
                show_badges: keys[3].unwrap_or(d.show_badges),
            },
        );
    }
    out
}

/// KConfig's booleans: `true`, `on`, `yes`, `1` and their opposites.
pub(crate) fn kde_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's files: a user file with only `Seen` entries over
    /// Plasma 6.8.4's `/etc/xdg/plasmanotifyrc`.
    #[test]
    fn reads_the_user_file_over_the_system_defaults() {
        let user = KConfig::parse("[Applications][com.discordapp.Discord]\nSeen=true\n\n[Applications][google-chrome]\nSeen=true\n");
        let system = KConfig::parse(
            "[Applications][org.kde.spectacle]\nShowPopupsInDndMode=true\n\n[Applications][vlc]\nShowInHistory=false\n\n\
             [Applications][@other]\nShowInHistory=false\n# Badges wouldn't work anyway\nShowBadges=false\n\n\
             [Services][libnotificationmanager]\nShowInHistory=false\n",
        );
        let n = read(&Cascade(vec![user, KConfig::default(), system]));
        let rest = Notifications { apps: BTreeMap::new(), services: BTreeMap::new(), ..n.clone() };
        assert_eq!(rest, Notifications::default());
        assert_eq!(n.apps.keys().collect::<Vec<_>>(), ["@other", "org.kde.spectacle", "vlc"]);
        assert!(n.apps["org.kde.spectacle"].popups_in_do_not_disturb());
        assert!(!n.apps[OTHER].show_in_history && !n.apps[OTHER].show_badges && n.apps[OTHER].show_popups);
        assert!(!n.services["libnotificationmanager"].show_in_history);
    }

    #[test]
    fn the_page_s_choices_win_key_by_key() {
        let user = KConfig::parse(
            "[Notifications]\nPopupPosition=TopCenter\nPopupTimeout=12000\nLowPriorityHistory=true\n\n[DoNotDisturb]\nWhenFullscreen=false\n\
             Until=2027,1,1,0,0,0.000\n\n[Jobs]\nPermanentPopups=false\n\n[Applications][vlc]\nShowPopups=false\n",
        );
        let system = KConfig::parse("[Applications][vlc]\nShowInHistory=false\n");
        let n = read(&Cascade(vec![user, system]));
        assert_eq!(n.popup_position, PopupPosition::TopCenter);
        assert_eq!(n.popup_timeout_ms, 12000);
        assert!(n.low_priority_history && !n.do_not_disturb.when_fullscreen && n.do_not_disturb.when_screen_sharing);
        assert!(!n.jobs.permanent_popups && n.jobs.in_notifications);
        let vlc = &n.apps["vlc"];
        assert!(!vlc.show_popups && !vlc.show_in_history);
        assert_eq!(PopupPosition::from_kde("3"), Some(PopupPosition::TopRight));
    }

    #[test]
    fn a_stale_dnd_choice_needs_popups() {
        let b = NotifyBehavior { show_popups: false, show_popups_in_do_not_disturb: true, ..NotifyBehavior::default() };
        assert!(!b.popups_in_do_not_disturb());
    }

    #[test]
    fn round_trips_through_toml() {
        let mut n = Notifications::default();
        n.apps.insert(OTHER.into(), NotifyBehavior { show_in_history: false, ..NotifyBehavior::default() });
        n.popup_position = PopupPosition::BottomCenter;
        let text = toml::to_string(&n).unwrap();
        assert_eq!(toml::from_str::<Notifications>(&text).unwrap(), n, "{text}");
    }
}
