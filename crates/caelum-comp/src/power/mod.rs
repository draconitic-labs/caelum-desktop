//! Idle inhibition over D-Bus: the
//! services (`dbus.rs`) on a thread of their own, the bookkeeping
//! (`registry.rs`), and here the main loop's side.

pub mod dbus;
mod indexer;
pub mod registry;

use std::time::{Duration, Instant};

use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};

use crate::state::State;
use dbus::{Event, Msg};

/// The main loop's link to the services.
#[derive(Debug, Default)]
pub struct Power {
    events: Option<async_channel::Sender<Event>>,
}

impl Power {
    fn send(&self, ev: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.try_send(ev);
        }
    }
}

/// Whether this compositor owns the session's names: in a Caelum session,
/// or when asked to (`CAELUM_OWN_NAMES=1`, for tests).
fn own_session_names() -> bool {
    let caelum = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|n| n.eq_ignore_ascii_case("caelum")));
    caelum || std::env::var("CAELUM_OWN_NAMES").is_ok_and(|v| v == "1")
}

/// `{who, why}` pairs from powerdevilrc's `[Inhibitions] BlockedInhibitions`
/// (a KConfig list: commas, `\,` inside an item; each item `who:why`).
fn parse_blocked(list: &str) -> Vec<(String, String)> {
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut chars = list.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(',') => cur.push(','),
                Some(o) => {
                    cur.push('\\');
                    cur.push(o);
                }
                None => cur.push('\\'),
            },
            ',' => items.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    items.push(cur);
    items
        .into_iter()
        .filter(|i| !i.is_empty())
        .map(|i| match i.split_once(':') {
            Some((who, why)) => (who.to_owned(), why.to_owned()),
            None => (i, String::new()),
        })
        .collect()
}

fn blocked_from_powerdevilrc() -> Vec<(String, String)> {
    let rc = caelum_config::paths::config_home().join("powerdevilrc");
    caelum_config::kconfig::KConfig::open(&rc)
        .get(&["Inhibitions"], "BlockedInhibitions")
        .map(parse_blocked)
        .unwrap_or_default()
}

impl State {
    /// Serves the session's idle-inhibition names (Caelum sessions only).
    pub fn power_start(&mut self) {
        if !own_session_names() {
            tracing::info!("not serving the idle-inhibition names outside a Caelum session");
            return;
        }
        let (tx, rx) = channel::channel::<Msg>();
        let inserted = self.loop_handle.insert_source(rx, |event, _, state| {
            if let ChannelEvent::Msg(m) = event {
                state.power_msg(m);
            }
        });
        if let Err(e) = inserted {
            tracing::warn!("idle inhibition source: {e}");
            return;
        }
        let minutes = self.config.session.index_contents_minutes;
        let opts = dbus::Options {
            address: None,
            system: true,
            system_address: None,
            blocked: blocked_from_powerdevilrc(),
            grace: registry::GRACE,
            index_every: Duration::from_secs(60 * u64::from(minutes)),
        };
        let events = dbus::start(
            opts,
            Box::new(move |m| {
                let _ = tx.send(m);
            }),
        );
        self.power.events = Some(events);
    }

    fn power_msg(&mut self, m: Msg) {
        match m {
            Msg::Policies(s) => self.idle_dbus_policies(s),
            Msg::Lock => self.lock_session(false),
            Msg::Activity => self.idle_activity(),
            Msg::Suspend => self.suspend(),
            Msg::Hibernate => {
                if let Err(e) = self.spawn(&["systemctl".into(), "hibernate".into()]) {
                    tracing::warn!("hibernate: {e}");
                }
            }
            Msg::IdleTime(reply) => {
                let _ = reply.try_send(self.idle_seconds());
            }
        }
    }

    /// Hook: a locker asked to lock (kscreenlocker's `AboutToLock`).
    pub fn power_locking(&mut self) {
        self.power.send(Event::AboutToLock);
        self.idle_blocks_changed(Instant::now());
    }

    /// Hook: the lock was confirmed (`true`) or ended.
    pub fn power_locked(&mut self, locked: bool) {
        self.power.send(Event::Locked(locked));
        if !locked {
            self.idle_blocks_changed(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_inhibitions_parse_as_kconfig_lists() {
        assert_eq!(
            parse_blocked(r"firefox:Playing video,org.kde.kdeconnect:Call\, ringing,bare"),
            vec![
                ("firefox".to_owned(), "Playing video".to_owned()),
                ("org.kde.kdeconnect".to_owned(), "Call, ringing".to_owned()),
                ("bare".to_owned(), String::new()),
            ]
        );
        assert_eq!(
            parse_blocked("a:b:c"),
            vec![("a".to_owned(), "b:c".to_owned())]
        );
        assert!(parse_blocked("").is_empty());
    }
}
