//! Which notifications pop up, which stay in the history, and when Do Not
//! Disturb turns on by itself: the user's Notifications settings
//! ([`caelum_config::notifications`]) applied as plasmashell 6.8 applies
//! them (`notificationfilterproxymodel.cpp` with the popup and history
//! models' settings, `Globals.qml checkInhibition`). The decision functions
//! are the Lean model's.

use super::server::Urgency;
use caelum_config::notifications::{NotifyBehavior, Notifications, OTHER};
use caelum_ipc::OutputInfo;
use std::time::Duration;

/// An application's and its KNotification component's choices together:
/// either one hiding popups or history hides them (the blacklist wins);
/// either one allowing popups in Do Not Disturb allows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Behavior {
    pub show_popups: bool,
    pub popups_in_dnd: bool,
    pub show_in_history: bool,
}

/// The behaviour for a sender: `entry` is its resolved desktop entry (empty
/// when it has none), `configurable` whether it can be configured at all
/// (a desktop entry, a notifyrc with events, or a "settings" action), and
/// `service` its notifyrc name (`x-kde-appname`). Senders that are neither
/// named nor configurable fall under `@other`; jobs never do.
pub fn behavior(s: &Notifications, entry: &str, configurable: bool, service: &str, job: bool) -> Behavior {
    let d = NotifyBehavior::default();
    let entry = if entry.is_empty() && !configurable && !job { OTHER } else { entry };
    let app = (!entry.is_empty()).then(|| s.apps.get(entry)).flatten().unwrap_or(&d);
    let svc = (!service.is_empty()).then(|| s.services.get(service)).flatten().unwrap_or(&d);
    Behavior {
        show_popups: app.show_popups && svc.show_popups,
        popups_in_dnd: app.popups_in_do_not_disturb() || svc.popups_in_do_not_disturb(),
        show_in_history: app.show_in_history && svc.show_in_history,
    }
}

/// NJ4 `popup`: blacklist first, then the Do Not Disturb whitelist, then
/// urgency (critical unless DND forbids it, normal outside DND, low with
/// the setting and outside DND).
pub fn popup(s: &Notifications, b: Behavior, dnd: bool, u: Urgency) -> bool {
    if !b.show_popups {
        return false;
    }
    if dnd && b.popups_in_dnd {
        return true;
    }
    match u {
        Urgency::Critical => !dnd || s.critical_in_do_not_disturb,
        Urgency::Normal => !dnd,
        Urgency::Low => !dnd && s.low_priority_popups,
    }
}

/// NJ4 `history`: what arrived in Do Not Disturb without a popup (`quiet`)
/// stays whatever the rules say; otherwise the history blacklist and the
/// low-priority setting decide.
pub fn history(s: &Notifications, b: Behavior, quiet: bool, u: Urgency) -> bool {
    if quiet {
        return true;
    }
    if !b.show_in_history {
        return false;
    }
    u != Urgency::Low || s.low_priority_history
}

/// NJ9: some enabled output's rectangle contains another's
/// (`MirroredScreensTracker::checkScreensMirrored`).
pub fn mirrored(outputs: &[OutputInfo]) -> bool {
    let on: Vec<_> = outputs.iter().filter(|o| o.enabled).map(|o| o.logical).collect();
    let contains = |a: &caelum_ipc::Rect, b: &caelum_ipc::Rect| {
        a.x <= b.x && b.x + b.w <= a.x + a.w && a.y <= b.y && b.y + b.h <= a.y + a.h
    };
    on.iter()
        .enumerate()
        .any(|(i, a)| on.iter().enumerate().any(|(j, b)| i != j && contains(a, b)))
}

/// NJ6: a job popup's timeout, `None` for one that stays. `stopped`,
/// `error`: the job's state; `permanent`: the PermanentPopups setting.
pub fn job_timeout(stopped: bool, error: bool, permanent: bool, default: Duration) -> Option<Duration> {
    // `TimeoutRole`: -1 (the default) for a job that ended well, else 0.
    let model_default = stopped && !error;
    // `dismissTimeout`: running jobs expire when popups are not permanent.
    let dismiss = !permanent && !stopped;
    (model_default || dismiss).then_some(default)
}

/// The popup's timeout for a notification: its own, the default (5 s
/// more with files to act on), or none for critical ones and 0.
pub fn note_timeout(critical: bool, requested: i32, urls: bool, default: Duration) -> Option<Duration> {
    match (critical, requested) {
        (true, _) | (false, 0) => None,
        (false, t) if t < 0 && urls => Some(default + Duration::from_secs(5)),
        (false, t) if t < 0 => Some(default),
        (false, t) => Some(Duration::from_millis(t as u64)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_ipc::Rect;

    fn sample() -> Notifications {
        // Plasma 6.8.4's /etc/xdg/plasmanotifyrc under an empty user file.
        let mut n = Notifications::default();
        let no_history = NotifyBehavior { show_in_history: false, ..NotifyBehavior::default() };
        n.apps.insert("org.kde.spectacle".into(), NotifyBehavior { show_popups_in_do_not_disturb: true, ..NotifyBehavior::default() });
        n.apps.insert("vlc".into(), no_history.clone());
        n.apps.insert(OTHER.into(), NotifyBehavior { show_badges: false, ..no_history.clone() });
        n.services.insert("libnotificationmanager".into(), no_history);
        n
    }

    /// The Lean model's table (NJ4), on the user's effective settings.
    #[test]
    fn rules_for_do_not_disturb() {
        let s = sample();
        let send = behavior(&s, "", false, "", false);
        assert!(popup(&s, send, false, Urgency::Normal), "notify-send pops up");
        assert!(!history(&s, send, false, Urgency::Normal), "but stays out of history");
        assert!(history(&s, send, true, Urgency::Normal), "unless it came in quietly");
        let shot = behavior(&s, "org.kde.spectacle", true, "spectacle", false);
        assert!(popup(&s, shot, true, Urgency::Normal), "screenshots pop up in DND");
        let dolphin = behavior(&s, "org.kde.dolphin", true, "", false);
        assert!(!popup(&s, dolphin, true, Urgency::Normal));
        assert!(popup(&s, dolphin, true, Urgency::Critical), "critical in DND by default");
        assert!(popup(&s, dolphin, false, Urgency::Low) && !history(&s, dolphin, false, Urgency::Low));
        // A job without a desktop entry is never @other.
        assert!(history(&s, behavior(&s, "", false, "", true), false, Urgency::Normal));
        // A configurable sender without an entry is not @other either.
        assert!(history(&s, behavior(&s, "", true, "kdeconnect", false), false, Urgency::Normal));
    }

    #[test]
    fn the_blacklist_wins() {
        let mut s = sample();
        s.apps.insert("x".into(), NotifyBehavior { show_popups: false, show_popups_in_do_not_disturb: true, ..NotifyBehavior::default() });
        s.services.insert("y".into(), NotifyBehavior { show_popups_in_do_not_disturb: true, ..NotifyBehavior::default() });
        let b = behavior(&s, "x", true, "y", false);
        for dnd in [false, true] {
            for u in [Urgency::Low, Urgency::Normal, Urgency::Critical] {
                assert!(!popup(&s, b, dnd, u));
            }
        }
        s.critical_in_do_not_disturb = false;
        let plain = behavior(&s, "z", true, "", false);
        assert!(!popup(&s, plain, true, Urgency::Critical));
    }

    #[test]
    fn job_timeouts_follow_nj6() {
        let d = Duration::from_secs(5);
        assert_eq!(job_timeout(false, false, true, d), None);
        assert_eq!(job_timeout(true, true, true, d), None);
        assert_eq!(job_timeout(true, false, true, d), Some(d));
        assert_eq!(job_timeout(false, false, false, d), Some(d));
        assert_eq!(job_timeout(true, true, false, d), None);
        assert_eq!(note_timeout(false, -1, true, d), Some(Duration::from_secs(10)));
        assert_eq!(note_timeout(true, 3000, false, d), None);
    }

    #[test]
    fn mirrored_means_one_inside_another() {
        let out = |x, y, w, h| OutputInfo { enabled: true, logical: Rect { x, y, w, h }, ..OutputInfo::default() };
        assert!(!mirrored(&[out(0, 0, 2560, 1440), out(2560, 0, 1920, 1080)]));
        assert!(mirrored(&[out(0, 0, 2560, 1440), out(0, 0, 1920, 1080)]));
        let mut off = out(0, 0, 1920, 1080);
        off.enabled = false;
        assert!(!mirrored(&[out(0, 0, 2560, 1440), off]));
        assert!(!mirrored(&[out(0, 0, 2560, 1440)]));
    }
}
