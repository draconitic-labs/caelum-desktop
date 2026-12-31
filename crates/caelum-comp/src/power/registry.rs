//! The inhibitions that applications hold over D-Bus.
//!
//! One table for powerdevil's PolicyAgent, `org.freedesktop.PowerManagement.Inhibit`
//! and kscreenlocker's `org.freedesktop.ScreenSaver.Inhibit`, as Plasma
//! routes all three into the PolicyAgent. An inhibition is enforced only
//! after [`GRACE`] (powerdevil waits 5 s so a brief one, a chat sound, never
//! restarts the idle counts: II4); one released within it leaves no trace.
//! A screen inhibition also blocks sleep (II1). A `ScreenSaver.Inhibit`
//! keeps the session unlocked from the start, as kscreenlocker's counter
//! does. `SetInhibitionAllowed(who, why, false)` suppresses matching
//! inhibitions: they stay requested but not active.
//!
//! Pure bookkeeping, driven by the D-Bus thread (`dbus.rs`); times never
//! enter it, the thread schedules the promotions.

use std::collections::HashSet;
use std::time::Duration;

/// How long an inhibition waits before it is enforced (powerdevil's).
pub const GRACE: Duration = Duration::from_secs(5);

/// powerdevil's `InterruptSession`.
pub const SLEEP: u32 = 1;
/// powerdevil's `ChangeScreenSettings`.
pub const SCREEN: u32 = 4;

#[derive(Clone, Debug)]
struct Entry {
    cookie: u32,
    /// The policies asked for (`SLEEP`, `SCREEN`), as given.
    types: u32,
    who: String,
    why: String,
    /// The caller's unique bus name, watched for leaving.
    owner: Option<String>,
    /// The cookie `org.freedesktop.ScreenSaver.Inhibit` returned, if it
    /// came that way.
    screensaver: Option<u32>,
    /// Past its grace: requested (and active unless blocked).
    promoted: bool,
}

impl Entry {
    fn closed(&self) -> u32 {
        if self.types & SCREEN != 0 {
            self.types | SLEEP
        } else {
            self.types
        }
    }
}

/// What the idle stages need to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// An active screen inhibition: no lock, no screens off (while unlocked).
    pub screen: bool,
    /// An active sleep inhibition (implied by a screen one): no suspend.
    pub sleep: bool,
    /// No lock: a screen inhibition, or a `ScreenSaver.Inhibit` still in
    /// its grace.
    pub lock_hold: bool,
}

/// One inhibition as `RequestedInhibitions` lists it: what, who, why,
/// mode, flags (1 active, 2 allowed).
pub type Listed = (String, String, String, String, u32);

/// What a change did to the lists.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Became active: `{who, why}` for `InhibitionsChanged`.
    pub added: Vec<Vec<String>>,
    /// Stopped being active: `who`.
    pub removed: Vec<String>,
    /// `RequestedInhibitions` changed.
    pub requested: bool,
}

impl Change {
    pub fn active_changed(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty()
    }

    fn merge(&mut self, other: Change) {
        self.added.extend(other.added);
        self.removed.extend(other.removed);
        self.requested |= other.requested;
    }
}

#[derive(Debug)]
pub struct Registry {
    entries: Vec<Entry>,
    last_cookie: u32,
    next_screensaver: u32,
    /// `{who, why}` the user blocked.
    blocked: HashSet<(String, String)>,
}

impl Registry {
    /// `screensaver_start`: the first `ScreenSaver` cookie (kscreenlocker
    /// starts at a random number below 19999 so clients assume nothing).
    pub fn new(
        blocked: impl IntoIterator<Item = (String, String)>,
        screensaver_start: u32,
    ) -> Registry {
        Registry {
            entries: Vec::new(),
            last_cookie: 0,
            next_screensaver: screensaver_start,
            blocked: blocked.into_iter().collect(),
        }
    }

    /// A new inhibition, pending until [`Registry::promote`]. Returns the
    /// PolicyAgent cookie and, for `ScreenSaver`, the cookie the caller gets.
    pub fn add(
        &mut self,
        types: u32,
        who: &str,
        why: &str,
        owner: Option<&str>,
        screensaver: bool,
    ) -> (u32, Option<u32>) {
        self.last_cookie = self.last_cookie.wrapping_add(1);
        let cookie = self.last_cookie;
        let ss = screensaver.then(|| {
            let c = self.next_screensaver;
            self.next_screensaver = c.wrapping_add(1);
            c
        });
        self.entries.push(Entry {
            cookie,
            types,
            who: who.to_owned(),
            why: why.to_owned(),
            owner: owner.map(str::to_owned),
            screensaver: ss,
            promoted: false,
        });
        (cookie, ss)
    }

    fn allowed(&self, e: &Entry) -> bool {
        !self.blocked.contains(&(e.who.clone(), e.why.clone()))
    }

    fn active(&self, e: &Entry) -> bool {
        e.promoted && self.allowed(e)
    }

    /// The grace is over: the inhibition is requested, and active unless
    /// the user blocked it. Nothing if it was released meanwhile.
    pub fn promote(&mut self, cookie: u32) -> Change {
        let Some(i) = self
            .entries
            .iter()
            .position(|e| e.cookie == cookie && !e.promoted)
        else {
            return Change::default();
        };
        self.entries[i].promoted = true;
        let e = &self.entries[i];
        let mut c = Change {
            requested: true,
            ..Change::default()
        };
        if self.allowed(e) {
            c.added.push(vec![e.who.clone(), e.why.clone()]);
        }
        c
    }

    fn remove_at(&mut self, i: usize) -> Change {
        let was_active = self.active(&self.entries[i]);
        let e = self.entries.remove(i);
        let mut c = Change {
            requested: e.promoted,
            ..Change::default()
        };
        if was_active {
            c.removed.push(e.who);
        }
        c
    }

    /// `ReleaseInhibition` / `PowerManagement.UnInhibit`.
    pub fn release(&mut self, cookie: u32) -> Change {
        match self.entries.iter().position(|e| e.cookie == cookie) {
            Some(i) => self.remove_at(i),
            None => Change::default(),
        }
    }

    /// `ScreenSaver.UnInhibit` with the caller's cookie.
    pub fn release_screensaver(&mut self, cookie: u32) -> Change {
        match self
            .entries
            .iter()
            .position(|e| e.screensaver == Some(cookie))
        {
            Some(i) => self.remove_at(i),
            None => Change::default(),
        }
    }

    /// The owner left the bus: all of its inhibitions end (II5).
    pub fn leave(&mut self, owner: &str) -> Change {
        let mut c = Change::default();
        while let Some(i) = self
            .entries
            .iter()
            .position(|e| e.owner.as_deref() == Some(owner))
        {
            c.merge(self.remove_at(i));
        }
        c
    }

    /// Whether `owner` still holds anything (its watch can end otherwise).
    pub fn holds(&self, owner: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.owner.as_deref() == Some(owner))
    }

    /// `SetInhibitionAllowed`: blocking deactivates matching requested
    /// inhibitions, allowing reactivates them.
    pub fn set_allowed(&mut self, who: &str, why: &str, allowed: bool) -> Change {
        let key = (who.to_owned(), why.to_owned());
        let flipped = if allowed {
            self.blocked.remove(&key)
        } else {
            self.blocked.insert(key)
        };
        let mut c = Change::default();
        if !flipped {
            return c;
        }
        for e in self
            .entries
            .iter()
            .filter(|e| e.promoted && e.who == who && e.why == why)
        {
            c.requested = true;
            if allowed {
                c.added.push(vec![e.who.clone(), e.why.clone()]);
            } else {
                c.removed.push(e.who.clone());
            }
        }
        c
    }

    pub fn summary(&self) -> Summary {
        let mut s = Summary::default();
        for e in &self.entries {
            if self.active(e) {
                let t = e.closed();
                s.screen |= t & SCREEN != 0;
                s.sleep |= t & SLEEP != 0;
            }
            if e.screensaver.is_some() && !e.promoted {
                s.lock_hold = true;
            }
        }
        s.lock_hold |= s.screen;
        s
    }

    /// `HasInhibition(types)`: an active inhibition blocks one of them.
    pub fn has(&self, types: u32) -> bool {
        let s = self.summary();
        (types & SCREEN != 0 && s.screen) || (types & SLEEP != 0 && s.sleep)
    }

    /// `RequestedInhibitions`, in the order they were enforced.
    pub fn requested(&self) -> Vec<Listed> {
        self.entries
            .iter()
            .filter(|e| e.promoted)
            .map(|e| {
                let flags = if self.allowed(e) { 1 | 2 } else { 0 };
                (
                    what(e.types),
                    e.who.clone(),
                    e.why.clone(),
                    "block".to_owned(),
                    flags,
                )
            })
            .collect()
    }

    /// `ActiveInhibitions`.
    pub fn active_list(&self) -> Vec<Listed> {
        self.requested()
            .into_iter()
            .filter(|l| l.4 & 1 != 0)
            .collect()
    }

    /// The deprecated `ListInhibitions`: `{who, why}` of the active ones.
    pub fn list(&self) -> Vec<Vec<String>> {
        self.active_list()
            .into_iter()
            .map(|(_, who, why, _, _)| vec![who, why])
            .collect()
    }
}

/// logind's "what" for powerdevil's policies: `sleep`, `idle`, colon-joined.
fn what(types: u32) -> String {
    let mut w = Vec::new();
    if types & SLEEP != 0 {
        w.push("sleep");
    }
    if types & SCREEN != 0 {
        w.push("idle");
    }
    w.join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> Registry {
        Registry::new([], 100)
    }

    #[test]
    fn released_within_the_grace_leaves_no_trace() {
        let mut r = reg();
        let (c, _) = r.add(SCREEN, "Chrome", "Playing video", Some(":1.5"), false);
        assert_eq!(r.summary(), Summary::default());
        assert_eq!(r.release(c), Change::default(), "no signal, no change");
        assert_eq!(
            r.promote(c),
            Change::default(),
            "the late promotion finds nothing"
        );
        assert!(r.requested().is_empty());
    }

    #[test]
    fn a_screen_inhibition_blocks_sleep_too() {
        let mut r = reg();
        let (c, _) = r.add(SCREEN, "Chrome", "Playing video", Some(":1.5"), false);
        let ch = r.promote(c);
        assert_eq!(
            ch.added,
            vec![vec!["Chrome".to_owned(), "Playing video".to_owned()]]
        );
        assert!(ch.requested);
        let s = r.summary();
        assert!(s.screen && s.sleep && s.lock_hold);
        assert!(r.has(SLEEP) && r.has(SCREEN));
        assert_eq!(r.requested()[0].0, "idle", "listed as asked, not closed");
        let ch = r.release(c);
        assert_eq!(ch.removed, vec!["Chrome".to_owned()]);
        assert_eq!(r.summary(), Summary::default());
    }

    #[test]
    fn sleep_only_leaves_the_screen_alone() {
        let mut r = reg();
        let (c, _) = r.add(SLEEP, "Chrome", "Playing audio", Some(":1.5"), false);
        r.promote(c);
        let s = r.summary();
        assert!(s.sleep && !s.screen && !s.lock_hold);
        assert!(!r.has(SCREEN));
        assert_eq!(r.requested()[0].0, "sleep");
    }

    #[test]
    fn screensaver_holds_the_lock_from_the_start() {
        let mut r = reg();
        let (c, ss) = r.add(SCREEN, "vlc", "Video", Some(":1.7"), true);
        assert_eq!(ss, Some(100));
        assert_eq!(
            r.summary(),
            Summary {
                screen: false,
                sleep: false,
                lock_hold: true
            }
        );
        r.promote(c);
        assert!(r.summary().screen);
        assert_eq!(r.release_screensaver(999), Change::default());
        let ch = r.release_screensaver(100);
        assert_eq!(ch.removed, vec!["vlc".to_owned()]);
        assert!(!r.summary().lock_hold);
        let (_, ss2) = r.add(SCREEN, "vlc", "Video", Some(":1.7"), true);
        assert_eq!(ss2, Some(101), "ScreenSaver cookies count on");
    }

    #[test]
    fn leaving_ends_exactly_the_owners_inhibitions() {
        let mut r = reg();
        let (a, _) = r.add(SCREEN, "a", "x", Some(":1.1"), false);
        let (b, _) = r.add(SLEEP, "b", "y", Some(":1.2"), false);
        let (p, _) = r.add(SLEEP, "a", "z", Some(":1.1"), false);
        r.promote(a);
        r.promote(b);
        let ch = r.leave(":1.1");
        assert_eq!(
            ch.removed,
            vec!["a".to_owned()],
            "the pending one leaves silently"
        );
        assert!(!r.holds(":1.1") && r.holds(":1.2"));
        assert_eq!(r.promote(p), Change::default());
        assert_eq!(
            r.summary(),
            Summary {
                screen: false,
                sleep: true,
                lock_hold: false
            }
        );
    }

    #[test]
    fn blocked_inhibitions_stay_requested_but_inactive() {
        let mut r = Registry::new([("Chrome".to_owned(), "Playing video".to_owned())], 1);
        let (c, ss) = r.add(SCREEN, "Chrome", "Playing video", Some(":1.5"), true);
        assert!(r.summary().lock_hold, "within the grace, as kscreenlocker");
        let ch = r.promote(c);
        assert!(ch.added.is_empty() && ch.requested);
        assert_eq!(
            r.summary(),
            Summary::default(),
            "blocked: no lock hold after the grace"
        );
        assert_eq!(r.requested()[0].4, 0);
        assert!(r.active_list().is_empty());
        let ch = r.set_allowed("Chrome", "Playing video", true);
        assert_eq!(ch.added.len(), 1);
        assert!(r.summary().screen);
        assert_eq!(r.requested()[0].4, 3);
        assert_eq!(
            r.list(),
            vec![vec!["Chrome".to_owned(), "Playing video".to_owned()]]
        );
        let ch = r.set_allowed("Chrome", "Playing video", false);
        assert_eq!(ch.removed, vec!["Chrome".to_owned()]);
        assert_eq!(
            r.set_allowed("Chrome", "Playing video", false),
            Change::default()
        );
        let ch = r.release_screensaver(ss.unwrap());
        assert!(ch.requested && ch.removed.is_empty(), "already inactive");
    }
}
