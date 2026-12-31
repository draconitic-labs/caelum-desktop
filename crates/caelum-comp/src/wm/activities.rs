//! Activities, as Plasma's: named sets of windows. A window is shown only
//! while one of its activities is current (an empty set means all, like
//! KWin's "all activities"); a new window joins the current one (KWin
//! `XdgToplevelWindow`). The list is `windows.activity` in the config; the
//! shell's activities panel edits it. In a Caelum session the list and the
//! current activity are kept with Plasma's activity manager instead
//! (`crate::kwin::activities`): its list replaces the config's while it
//! runs (and stays if it stops), every switch made here is sent to it, and
//! its own switches are followed; the panel then creates and deletes
//! activities through it.
//!
//! Walking (Meta+A, Meta+Shift+A) follows plasma-desktop's
//! `SwitcherBackend` and `SortedActivitiesModel`: activities in last-used
//! order, the current first; the first press switches and is remembered at
//! once, and while the shortcut's modifiers stay held the order is frozen
//! and further presses step through it; releasing
//! them remembers where the walk ended. The shell shows its activity
//! switcher while `walking` is set.
//!
//! Each activity remembers the virtual desktop last used in it, and
//! switching to it makes that desktop current (KWin's
//! `Activities::m_lastVirtualDesktop`, `slotCurrentChanged`). Caelum notes
//! the desktop when it leaves an activity, so it also returns to an
//! activity KWin had no record for yet; the records are kept across logins
//! (`wm/restore.rs`).

use std::cell::RefCell;
use std::collections::BTreeMap;

use caelum_config::ActivityConfig;
use caelum_ipc::{ActivityInfo, Event};
use smithay::desktop::Window;

use super::desktops::DesktopEdit;
use super::{Wm, WmData};
use crate::kwin::activities::{FromKamd, Kamd, ToKamd};
use crate::state::State;

#[derive(Debug, Default)]
pub struct Activities {
    /// Ids, most recently used first; the current one is first except
    /// during a walk.
    recent: Vec<String>,
    current: String,
    /// The walk going on: the order frozen at its start and the modifiers
    /// that keep it going (alt, logo, ctrl).
    walk: Option<(Vec<String>, [bool; 3])>,
    /// The activity manager's list, once it has answered; kept if it goes
    /// away. `None`: the config's list.
    live: Option<Vec<ActivityConfig>>,
    /// The link to the activity manager, in a Caelum session.
    kamd: Option<Kamd>,
    /// The desktop each activity was left on; the current one's is the
    /// current desktop.
    desktops: BTreeMap<String, u32>,
}

/// The activities a window is on (window user data); empty: all.
#[derive(Default)]
struct OnActivities(RefCell<Vec<String>>);

fn on(w: &Window) -> &RefCell<Vec<String>> {
    w.user_data().insert_if_missing(OnActivities::default);
    &w.user_data()
        .get::<OnActivities>()
        .expect("inserted just above")
        .0
}

/// The window's activities (empty: all).
pub fn window_activities(w: &Window) -> Vec<String> {
    on(w).borrow().clone()
}

/// Puts the window on these activities (empty: all), nothing else.
pub fn set_window_activities(w: &Window, activities: Vec<String>) {
    *on(w).borrow_mut() = activities;
}

impl Activities {
    /// The current activity's id.
    pub fn current(&self) -> &str {
        &self.current
    }
}

impl Wm {
    /// Whether `w` is on the current activity.
    pub fn on_current_activity(&self, w: &Window) -> bool {
        let a = on(w).borrow();
        a.is_empty() || self.activities.current.is_empty() || a.contains(&self.activities.current)
    }
}

/// `i` steps from `from` in `order`, wrapping (C++'s
/// `(n + (i + r) % n) % n`; G3 `walk_back`, `walk_moves`).
fn step(order: &[String], from: &str, reverse: bool) -> Option<String> {
    let n = order.len() as i64;
    if n == 0 {
        return None;
    }
    let i = order.iter().position(|a| a == from).unwrap_or(0) as i64;
    Some(order[(i + if reverse { -1 } else { 1 }).rem_euclid(n) as usize].clone())
}

impl State {
    /// The activities: the activity manager's, else the config's.
    fn wm_activity_list(&self) -> Vec<ActivityConfig> {
        match &self.wm.activities.live {
            Some(l) => l.clone(),
            None => self.config.windows.activity_list(),
        }
    }

    /// Whether a window keeps activity `id`: it exists, or the activity
    /// manager's list is still on its way (`wm/restore.rs`).
    pub fn wm_activity_kept(&self, id: &str) -> bool {
        self.wm_activities_waiting() || self.wm_activity_list().iter().any(|l| l.id == id)
    }

    fn wm_activities_waiting(&self) -> bool {
        let a = &self.wm.activities;
        a.live.is_none() && a.kamd.as_ref().is_some_and(|k| k.agreement.waiting)
    }

    /// Brings the activities in line with the list: unknown ones are
    /// dropped (from the order and from windows), new ones join the end of
    /// the order, and the current one is kept if it still exists.
    fn wm_activities_sync(&mut self) {
        let list = self.wm_activity_list();
        let waiting = self.wm_activities_waiting();
        let a = &mut self.wm.activities;
        // A removed activity's desktop goes (KWin's `slotRemoved`); records
        // of activities not seen yet stay until the activity manager's
        // list comes.
        for id in a
            .recent
            .iter()
            .filter(|id| !list.iter().any(|l| &l.id == *id))
        {
            a.desktops.remove(id);
        }
        a.recent.retain(|id| list.iter().any(|l| &l.id == id));
        for l in &list {
            if !a.recent.contains(&l.id) {
                a.recent.push(l.id.clone());
            }
        }
        if !a.recent.contains(&a.current) {
            a.current = a.recent.first().cloned().unwrap_or_default();
        }
        if let Some((order, _)) = &mut a.walk {
            order.retain(|id| list.iter().any(|l| &l.id == id));
        }
        if waiting {
            return;
        }
        for w in &self.wm.stack {
            on(w)
                .borrow_mut()
                .retain(|id| list.iter().any(|l| &l.id == id));
        }
    }

    /// Hook (`wm_map`): a new window joins the current activity.
    pub fn wm_activities_window_mapped(&mut self, w: &Window) {
        self.wm_activities_sync();
        let current = self.wm.activities.current.clone();
        *on(w).borrow_mut() = vec![current];
    }

    /// Hook (`reload_config`): the list may have changed.
    pub fn wm_activities_config_reloaded(&mut self) {
        let before = self.wm.activities.current.clone();
        self.wm_activities_sync();
        if self.wm.activities.current != before {
            self.wm_activities_entered(&before);
            self.wm_activities_shown_changed();
        }
        self.wm_activities_send();
    }

    /// `Event::ActivitiesChanged`, also sent after the snapshot.
    pub fn wm_activities_event(&mut self) -> Event {
        self.wm_activities_sync();
        let list = self.wm_activity_list();
        let a = &self.wm.activities;
        Event::ActivitiesChanged {
            activities: list
                .into_iter()
                .map(|l| ActivityInfo {
                    id: l.id,
                    name: l.name,
                    icon: l.icon,
                })
                .collect(),
            current: a.current.clone(),
            recent: a
                .walk
                .as_ref()
                .map_or_else(|| a.recent.clone(), |(o, _)| o.clone()),
            walking: a.walk.is_some(),
            managed: a.live.is_some(),
        }
    }

    fn wm_activities_send(&mut self) {
        self.wm_restore_dirty();
        let event = self.wm_activities_event();
        self.ipc_broadcast(&event);
    }

    /// Remembers the current activity as the most recently used.
    fn wm_activities_commit(&mut self) {
        let a = &mut self.wm.activities;
        let current = a.current.clone();
        a.recent.retain(|id| *id != current);
        a.recent.insert(0, current);
    }

    /// Windows came or went with the activity: restack and refocus as a
    /// desktop switch does.
    fn wm_activities_shown_changed(&mut self) {
        self.wm_switcher_close(false);
        self.wm_restack();
        let active_gone = self
            .active_window
            .as_ref()
            .is_some_and(|a| !self.wm_is_shown(a));
        if active_gone || self.active_window.is_none() {
            self.wm_focus_fallback();
        }
    }

    /// The current activity changed from `before` (here, in a walk, by the
    /// activity manager, or `before` removed): `before` keeps the current
    /// desktop, and the desktop last used in the new one becomes current
    /// (KWin's `slotCurrentChanged`).
    fn wm_activities_entered(&mut self, before: &str) {
        let desktop = self.wm.desktop;
        let a = &mut self.wm.activities;
        if a.recent.iter().any(|r| r == before) {
            a.desktops.insert(before.to_owned(), desktop);
        }
        let last = a.desktops.get(&a.current).copied();
        if let Some(d) = last {
            self.wm_switch_desktop(d);
        }
    }

    /// The desktop each activity was last used on, the current one's
    /// included: what is saved.
    pub fn wm_activities_desktops(&self) -> BTreeMap<String, u32> {
        let a = &self.wm.activities;
        let mut d = a.desktops.clone();
        if !a.current.is_empty() {
            d.insert(a.current.clone(), self.wm.desktop);
        }
        d
    }

    /// At start (`wm_restore_load`): the saved desktops of the activities.
    /// A fresh start begins on the current activity's (KWin's
    /// `initialDesktopForNewOutput`); after a restart the saved current
    /// desktop stands.
    pub fn wm_activities_desktops_loaded(&mut self, desktops: BTreeMap<String, u32>, fresh: bool) {
        self.wm_activities_sync();
        let a = &mut self.wm.activities;
        let last = desktops.get(&a.current).copied();
        a.desktops = desktops;
        if let (true, Some(d)) = (fresh, last)
            && d < self.wm_desktop_count()
        {
            self.wm.desktop = d;
        }
    }

    /// A desktop inserted or removed (`wm_desktops_edit`): the activities'
    /// desktops are renumbered, and a removed one is forgotten.
    pub fn wm_activities_desktop_edit(&mut self, edit: DesktopEdit) {
        let d = std::mem::take(&mut self.wm.activities.desktops);
        self.wm.activities.desktops = d
            .into_iter()
            .filter_map(|(id, d)| Some((id, super::tile_tree::desktop_after(edit, d)?)))
            .collect();
    }

    /// A switch made here: the activity manager hears of it.
    fn wm_activities_switched(&mut self) {
        let a = &mut self.wm.activities;
        if let Some(k) = &mut a.kamd {
            k.switched(&a.current);
        }
    }

    /// Makes `id` current (`Request::SwitchActivity`, the activities panel).
    pub fn wm_switch_activity(&mut self, id: &str) -> Result<(), String> {
        self.wm_activities_sync();
        if !self.wm.activities.recent.iter().any(|a| a == id) {
            return Err(format!("no activity {id:?}"));
        }
        if self.wm.activities.current != id {
            let before = std::mem::replace(&mut self.wm.activities.current, id.to_owned());
            if self.wm.activities.walk.is_none() {
                self.wm_activities_commit();
            }
            self.wm_activities_switched();
            self.wm_activities_entered(&before);
            self.wm_activities_shown_changed();
        }
        self.wm_activities_send();
        Ok(())
    }

    /// `Action::WalkActivities`, with the modifiers held when it ran
    /// (alt, logo, ctrl; none held for an IPC request).
    pub fn wm_walk_activities(&mut self, reverse: bool, held: [bool; 3]) {
        self.wm_activities_sync();
        let a = &self.wm.activities;
        let order = a.walk.as_ref().map_or(&a.recent, |(o, _)| o);
        let Some(next) = step(order, &a.current, reverse) else {
            return;
        };
        if next != a.current {
            let before = std::mem::replace(&mut self.wm.activities.current, next);
            if self.wm.activities.walk.is_none() {
                self.wm_activities_commit();
            }
            self.wm_activities_switched();
            self.wm_activities_entered(&before);
            self.wm_activities_shown_changed();
        }
        if self.wm.activities.walk.is_none() && held.iter().any(|h| *h) {
            let order = self.wm.activities.recent.clone();
            self.wm.activities.walk = Some((order, held));
        }
        self.wm_activities_send();
    }

    /// Hook (`wm_modifier_key`): a modifier was released. The walk ends
    /// when none of its modifiers is held any more.
    pub fn wm_activities_modifiers(&mut self, alt: bool, logo: bool, ctrl: bool) {
        let Some((_, held)) = &self.wm.activities.walk else {
            return;
        };
        let still = (held[0] && alt) || (held[1] && logo) || (held[2] && ctrl);
        if !still {
            self.wm.activities.walk = None;
            self.wm_activities_commit();
            self.wm_activities_send();
        }
    }

    /// `Request::SetWindowActivities`.
    pub fn wm_set_window_activities(
        &mut self,
        w: &Window,
        activities: Vec<String>,
    ) -> Result<(), String> {
        let list = self.wm_activity_list();
        if let Some(bad) = activities
            .iter()
            .find(|id| !list.iter().any(|l| &l.id == *id))
        {
            return Err(format!("no activity {bad:?}"));
        }
        // As KWin's `Window::setOnActivities`: listing every activity is
        // being on all of them.
        let mut activities = activities;
        if activities.len() > 1 && list.iter().all(|l| activities.contains(&l.id)) {
            activities.clear();
        }
        *on(w).borrow_mut() = activities;
        self.wm_activities_shown_changed();
        self.ipc_window_changed(w);
        Ok(())
    }

    /// Hook (`wm_activate`, before its desktop switch): activating a window
    /// on other activities switches to its first one on the window's
    /// desktop, as KWin's `Workspace::activateWindow` (`setCurrent(activity,
    /// desktop)`). KWin switches the desktop first, so the activity left
    /// remembers the window's desktop; here it keeps its own
    /// (`activation_caelum`).
    pub fn wm_activities_activating(&mut self, w: &Window) {
        if self.wm.on_current_activity(w) {
            return;
        }
        if let Some(first) = window_activities(w).first().cloned() {
            if let Some(d) = WmData::get(w).desktop.get() {
                self.wm.activities.desktops.insert(first.clone(), d);
            }
            let _ = self.wm_switch_activity(&first);
        }
    }

    /// `kamd_start`: the link is up; the activity manager's answer follows.
    pub fn wm_activities_link(&mut self, kamd: Kamd) {
        self.wm.activities.kamd = Some(kamd);
    }

    /// `Request::AddActivity`.
    pub fn wm_add_activity(&mut self, name: String) -> Result<(), String> {
        self.wm_activities_manager()?.send(ToKamd::Add(name))
    }

    /// `Request::RemoveActivity`.
    pub fn wm_remove_activity(&mut self, id: String) -> Result<(), String> {
        self.wm_activities_manager()?.send(ToKamd::Remove(id))
    }

    fn wm_activities_manager(&self) -> Result<&Kamd, String> {
        self.wm
            .activities
            .kamd
            .as_ref()
            .ok_or_else(|| "no activity manager: the activities are the config's".to_owned())
    }

    /// What the activity manager said (`kwin/activities.rs`), in its order:
    /// its list replaces ours, and its current activity is followed when
    /// [`Agreement`](crate::kwin::activities::Agreement) says so.
    pub fn wm_activities_kamd(&mut self, ev: FromKamd) {
        let Some(k) = &mut self.wm.activities.kamd else {
            return;
        };
        let resend = k.agreement.event(&ev);
        let listed = matches!(ev, FromKamd::List(_) | FromKamd::Absent);
        if let FromKamd::List(list) = ev
            && !list.is_empty()
        {
            self.wm.activities.live = Some(list);
        }
        let before = self.wm.activities.current.clone();
        self.wm_activities_sync();
        if resend {
            self.wm_activities_switched();
        }
        let a = &self.wm.activities;
        let follow = a.kamd.as_ref().and_then(|k| {
            k.agreement
                .follow(&a.current, |id| a.recent.iter().any(|r| r == id))
        });
        if let Some(id) = follow {
            self.wm.activities.current = id;
            if self.wm.activities.walk.is_none() {
                self.wm_activities_commit();
            }
        }
        let changed = self.wm.activities.current != before;
        if changed {
            self.wm_activities_entered(&before);
            self.wm_activities_shown_changed();
        }
        if changed || listed {
            self.wm_activities_send();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn steps_wrap_both_ways() {
        let o = ids(&["a", "b", "c"]);
        assert_eq!(step(&o, "a", false).as_deref(), Some("b"));
        assert_eq!(step(&o, "c", false).as_deref(), Some("a"));
        assert_eq!(step(&o, "a", true).as_deref(), Some("c"));
        assert_eq!(step(&ids(&["a"]), "a", false).as_deref(), Some("a"));
        assert_eq!(step(&[], "a", false), None);
    }
}
