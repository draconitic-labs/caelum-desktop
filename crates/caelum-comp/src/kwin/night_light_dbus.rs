//! Night Light on D-Bus, as KWin's (`plugins/nightlight`,
//! `nightlightdbusinterface.cpp`): `org.kde.KWin.NightLight` at
//! `/org/kde/KWin/NightLight`, which System Settings' Night Light page
//! (its preview) and Plasma's Night Light applet (inhibit, the
//! properties) use; and knighttime's schedule from `org.kde.NightTime`
//! (`kdarklightschedulesubscription.cpp`), subscribed as KWin's
//! `KDarkLightScheduleProvider` does.
//!
//! The name has a connection and a thread of its own; the engine runs in
//! the main loop (`night_light.rs`), which sends the properties here after
//! every change. Only the properties that changed go out in
//! `PropertiesChanged`, as KWin's.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use smithay::reexports::calloop::channel::Sender;
use zbus::export::futures_core::Stream;
use zbus::fdo::Properties;
use zbus::message::{Header, Type};
use zbus::names::InterfaceName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::night_light::{Cycle, Kind, Schedule, Transition};

pub const PATH: &str = "/org/kde/KWin/NightLight";
pub const NAME: &str = "org.kde.KWin.NightLight";
const INTERFACE: &str = "org.kde.KWin.NightLight";

/// What D-Bus asks of the engine.
#[derive(Debug)]
pub enum NightCall {
    Inhibit,
    Uninhibit,
    Preview(u32),
    StopPreview,
    /// knighttime's schedule, new or changed.
    Schedule(Schedule),
}

/// The interface's properties, as the main loop last sent them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub inhibited: bool,
    pub enabled: bool,
    pub running: bool,
    pub current: u32,
    pub target: u32,
    pub mode: u32,
    pub daylight: bool,
    /// Seconds since the epoch and milliseconds.
    pub previous: (u64, u32),
    pub scheduled: (u64, u32),
}

impl Props {
    /// KWin's property names and values where `self` differs from `old`.
    fn changes(&self, old: &Props) -> HashMap<&'static str, Value<'static>> {
        let mut c = HashMap::new();
        let mut put = |differs: bool, key, v: Value<'static>| {
            if differs {
                c.insert(key, v);
            }
        };
        put(self.inhibited != old.inhibited, "inhibited", self.inhibited.into());
        put(self.enabled != old.enabled, "enabled", self.enabled.into());
        put(self.running != old.running, "running", self.running.into());
        put(self.current != old.current, "currentTemperature", self.current.into());
        put(self.target != old.target, "targetTemperature", self.target.into());
        put(self.mode != old.mode, "mode", self.mode.into());
        put(self.daylight != old.daylight, "daylight", self.daylight.into());
        if self.previous != old.previous {
            c.insert("previousTransitionDateTime", self.previous.0.into());
            c.insert("previousTransitionDuration", self.previous.1.into());
        }
        if self.scheduled != old.scheduled {
            c.insert("scheduledTransitionDateTime", self.scheduled.0.into());
            c.insert("scheduledTransitionDuration", self.scheduled.1.into());
        }
        c
    }
}

/// Inhibition cookies by the unique name that took them.
#[derive(Default)]
struct Inhibitors {
    last: u32,
    held: Vec<(String, u32)>,
}

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(m: &Shared<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct NightLight {
    props: Shared<Props>,
    inhibitors: Shared<Inhibitors>,
    calls: Sender<NightCall>,
}

fn sender(hdr: &Header<'_>) -> String {
    hdr.sender().map(|s| s.to_string()).unwrap_or_default()
}

#[zbus::interface(name = "org.kde.KWin.NightLight")]
impl NightLight {
    /// A cookie for `uninhibit`; the inhibition ends with its holder.
    #[zbus(name = "inhibit")]
    fn inhibit(&self, #[zbus(header)] hdr: Header<'_>) -> u32 {
        let cookie = {
            let mut i = lock(&self.inhibitors);
            i.last = i.last.wrapping_add(1);
            let c = i.last;
            i.held.push((sender(&hdr), c));
            c
        };
        let _ = self.calls.send(NightCall::Inhibit);
        cookie
    }

    #[zbus(name = "uninhibit")]
    fn uninhibit(&self, #[zbus(header)] hdr: Header<'_>, cookie: u32) {
        let who = sender(&hdr);
        let mut i = lock(&self.inhibitors);
        let before = i.held.len();
        i.held.retain(|(s, c)| !(*s == who && *c == cookie));
        if i.held.len() != before {
            let _ = self.calls.send(NightCall::Uninhibit);
        }
    }

    #[zbus(name = "preview")]
    fn preview(&self, temperature: u32) {
        let _ = self.calls.send(NightCall::Preview(temperature));
    }

    #[zbus(name = "stopPreview")]
    fn stop_preview(&self) {
        let _ = self.calls.send(NightCall::StopPreview);
    }

    #[zbus(property(emits_changed_signal = "false"), name = "inhibited")]
    fn inhibited(&self) -> bool {
        lock(&self.props).inhibited
    }

    #[zbus(property(emits_changed_signal = "false"), name = "enabled")]
    fn enabled(&self) -> bool {
        lock(&self.props).enabled
    }

    #[zbus(property(emits_changed_signal = "false"), name = "running")]
    fn running(&self) -> bool {
        lock(&self.props).running
    }

    /// Always, as KWin's.
    #[zbus(property(emits_changed_signal = "false"), name = "available")]
    fn available(&self) -> bool {
        true
    }

    #[zbus(property(emits_changed_signal = "false"), name = "currentTemperature")]
    fn current_temperature(&self) -> u32 {
        lock(&self.props).current
    }

    #[zbus(property(emits_changed_signal = "false"), name = "targetTemperature")]
    fn target_temperature(&self) -> u32 {
        lock(&self.props).target
    }

    #[zbus(property(emits_changed_signal = "false"), name = "mode")]
    fn mode(&self) -> u32 {
        lock(&self.props).mode
    }

    #[zbus(property(emits_changed_signal = "false"), name = "daylight")]
    fn daylight(&self) -> bool {
        lock(&self.props).daylight
    }

    #[zbus(property(emits_changed_signal = "false"), name = "previousTransitionDateTime")]
    fn previous_transition_date_time(&self) -> u64 {
        lock(&self.props).previous.0
    }

    #[zbus(property(emits_changed_signal = "false"), name = "previousTransitionDuration")]
    fn previous_transition_duration(&self) -> u32 {
        lock(&self.props).previous.1
    }

    #[zbus(property(emits_changed_signal = "false"), name = "scheduledTransitionDateTime")]
    fn scheduled_transition_date_time(&self) -> u64 {
        lock(&self.props).scheduled.0
    }

    #[zbus(property(emits_changed_signal = "false"), name = "scheduledTransitionDuration")]
    fn scheduled_transition_duration(&self) -> u32 {
        lock(&self.props).scheduled.1
    }
}

/// Serves `org.kde.KWin.NightLight` on the session bus from a thread of
/// its own until the compositor exits, and subscribes to knighttime.
/// `props` brings the main loop's properties after each change.
pub fn start(calls: Sender<NightCall>, props: async_channel::Receiver<Props>) {
    let run = move || {
        async_io::block_on(async move {
            let shared = Shared::<Props>::default();
            let inhibitors = Shared::<Inhibitors>::default();
            let built = zbus::connection::Builder::session()
                .and_then(|b| {
                    b.serve_at(
                        PATH,
                        NightLight {
                            props: shared.clone(),
                            inhibitors: inhibitors.clone(),
                            calls: calls.clone(),
                        },
                    )
                })
                .and_then(|b| b.name(NAME));
            let conn = match built {
                Ok(b) => b.build().await,
                Err(e) => Err(e),
            };
            let conn = match conn {
                Ok(c) => c,
                Err(e) => {
                    tracing::info!("not serving {NAME}: {e}");
                    return;
                }
            };
            tracing::info!("serving {NAME}");
            let ex = conn.executor();
            ex.spawn(holders_gone(conn.clone(), inhibitors, calls.clone()), "night-holders")
                .detach();
            ex.spawn(night_time(conn.clone(), calls), "night-time").detach();
            let old = &mut Props::default();
            while let Ok(p) = props.recv().await {
                let changes = p.changes(old);
                *lock(&shared) = p.clone();
                *old = p;
                if changes.is_empty() {
                    continue;
                }
                let r = match SignalEmitter::new(&conn, PATH) {
                    Ok(e) => {
                        Properties::properties_changed(
                            &e,
                            InterfaceName::from_static_str_unchecked(INTERFACE),
                            changes,
                            Cow::Borrowed(&[]),
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = r {
                    tracing::debug!("night light signal: {e}");
                }
            }
        });
    };
    if let Err(e) = std::thread::Builder::new()
        .name("night-light-dbus".into())
        .spawn(run)
    {
        tracing::warn!("night-light-dbus thread: {e}");
    }
}

/// The next message of `s` (`None` when it ends).
async fn next(s: &mut MessageStream) -> Option<Message> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *s).poll_next(cx))
        .await
        .and_then(Result::ok)
}

fn owner_changed(name: Option<&str>) -> MatchRule<'static> {
    let b = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.interface("org.freedesktop.DBus"))
        .and_then(|b| b.member("NameOwnerChanged"));
    let b = match (b, name) {
        (Ok(b), Some(n)) => b.arg(0, n.to_owned()),
        (b, _) => b,
    };
    b.map(|b| b.build()).unwrap_or_else(|_| MatchRule::builder().build())
}

/// Ends the inhibitions of a holder that leaves the bus (KWin's
/// `removeInhibitorService`).
async fn holders_gone(conn: Connection, inhibitors: Shared<Inhibitors>, calls: Sender<NightCall>) {
    let Ok(mut s) = MessageStream::for_match_rule(owner_changed(None), &conn, Some(64)).await else {
        return;
    };
    while let Some(m) = next(&mut s).await {
        let Ok((name, _, new)) = m.body().deserialize::<(String, String, String)>() else {
            continue;
        };
        if !new.is_empty() {
            continue;
        }
        let gone = {
            let mut i = lock(&inhibitors);
            let before = i.held.len();
            i.held.retain(|(s, _)| *s != name);
            before - i.held.len()
        };
        for _ in 0..gone {
            let _ = calls.send(NightCall::Uninhibit);
        }
    }
}

const NIGHT_TIME: &str = "org.kde.NightTime";
const NIGHT_TIME_PATH: &str = "/org/kde/NightTime/Manager";
const NIGHT_TIME_IFACE: &str = "org.kde.NightTime.Manager";

/// knighttime's subscription: `Subscribe` now and whenever the daemon
/// comes back, and each `Refreshed` while subscribed.
async fn night_time(conn: Connection, calls: Sender<NightCall>) {
    let cookie: Shared<Option<u32>> = Shared::default();
    let refreshed = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(NIGHT_TIME_IFACE)
        .and_then(|b| b.member("Refreshed"))
        .map(|b| b.build());
    if let Ok(rule) = refreshed
        && let Ok(mut s) = MessageStream::for_match_rule(rule, &conn, Some(16)).await
    {
        let (cookie, calls) = (cookie.clone(), calls.clone());
        conn.executor()
            .spawn(
                async move {
                    while let Some(m) = next(&mut s).await {
                        if lock(&cookie).is_none() {
                            continue;
                        }
                        let Ok(data) = m.body().deserialize::<HashMap<String, OwnedValue>>() else {
                            continue;
                        };
                        if let Some(s) = data.get("Schedule").and_then(|v| parse_schedule(v)) {
                            let _ = calls.send(NightCall::Schedule(s));
                        }
                    }
                },
                "night-time-refreshed",
            )
            .detach();
    }
    let owner = MessageStream::for_match_rule(owner_changed(Some(NIGHT_TIME)), &conn, Some(8)).await;
    subscribe(&conn, &cookie, &calls).await;
    let Ok(mut owner) = owner else {
        return;
    };
    while let Some(m) = next(&mut owner).await {
        let Ok((_, _, new)) = m.body().deserialize::<(String, String, String)>() else {
            continue;
        };
        if new.is_empty() {
            *lock(&cookie) = None;
        } else if lock(&cookie).is_none() {
            subscribe(&conn, &cookie, &calls).await;
        }
    }
}

async fn subscribe(conn: &Connection, cookie: &Shared<Option<u32>>, calls: &Sender<NightCall>) {
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(NIGHT_TIME),
            NIGHT_TIME_PATH,
            Some(NIGHT_TIME_IFACE),
            "Subscribe",
            &(options,),
        )
        .await;
    let data = match reply.and_then(|m| {
        m.body()
            .deserialize::<HashMap<String, OwnedValue>>()
    }) {
        Ok(d) => d,
        Err(e) => {
            tracing::info!("night light: no schedule from {NIGHT_TIME}: {e}");
            return;
        }
    };
    let Some(c) = data.get("Cookie").and_then(|v| u32::try_from(v).ok()) else {
        tracing::warn!("night light: Subscribe() reply has no Cookie");
        return;
    };
    *lock(cookie) = Some(c);
    match data.get("Schedule").and_then(|v| parse_schedule(v)) {
        Some(s) => {
            tracing::info!(cycles = s.cycles.len(), "night light: schedule from {NIGHT_TIME}");
            let _ = calls.send(NightCall::Schedule(s));
        }
        None => tracing::warn!("night light: Subscribe() reply has no usable Schedule"),
    }
}

fn unwrap_variant<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => unwrap_variant(inner),
        v => v,
    }
}

/// knighttime's `(sv)` schedule: `"dynamic"` with `a(xxxxx)`, each noon,
/// morning start and end, evening start and end in milliseconds.
pub fn parse_schedule(v: &Value<'_>) -> Option<Schedule> {
    let Value::Structure(s) = unwrap_variant(v) else {
        return None;
    };
    let [name, data] = s.fields() else {
        return None;
    };
    let Value::Str(name) = unwrap_variant(name) else {
        return None;
    };
    if name.as_str() != "dynamic" {
        return None;
    }
    let Value::Array(a) = unwrap_variant(data) else {
        return None;
    };
    let mut cycles = Vec::new();
    for c in a.iter() {
        let Value::Structure(c) = unwrap_variant(c) else {
            return None;
        };
        let x: Vec<i64> = c
            .fields()
            .iter()
            .filter_map(|f| match f {
                Value::I64(x) => Some(*x),
                _ => None,
            })
            .collect();
        let [noon, ms, me, es, ee] = x[..] else {
            return None;
        };
        cycles.push(Cycle {
            noon,
            morning: Transition {
                kind: Kind::Morning,
                start: ms,
                end: me,
            },
            evening: Transition {
                kind: Kind::Evening,
                start: es,
                end: ee,
            },
        });
    }
    Some(Schedule { cycles })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_from_the_wire() {
        let cycle = |n: i64| (n, n - 6, n - 5, n + 6, n + 7);
        let v = Value::from(("dynamic", Value::from(vec![cycle(100), cycle(200)])));
        let s = parse_schedule(&v).unwrap();
        assert_eq!(s.cycles.len(), 2);
        assert_eq!(s.cycles[1].noon, 200);
        assert_eq!(s.cycles[1].evening.end, 207);
        assert_eq!(s.cycles[0].morning.start, 94);
        // Through a variant, as in the a{sv} of Subscribe's reply.
        let wrapped = Value::Value(Box::new(v));
        assert!(parse_schedule(&wrapped).is_some());
        let other = Value::from(("static", Value::from(0u32)));
        assert!(parse_schedule(&other).is_none());
    }

    #[test]
    fn only_changed_properties_go_out() {
        let a = Props::default();
        let b = Props {
            current: 4500,
            scheduled: (10, 20),
            ..a.clone()
        };
        let c = b.changes(&a);
        let mut keys: Vec<_> = c.keys().copied().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "currentTemperature",
                "scheduledTransitionDateTime",
                "scheduledTransitionDuration"
            ]
        );
        assert!(b.changes(&b).is_empty());
    }
}
