//! The compositor as a client of Plasma's activity manager,
//! kactivitymanagerd (`org.kde.ActivityManager`), as KWin is: both always show the same current
//! activity, whichever side changes it, and while kactivitymanagerd runs
//! its activities are the compositor's.
//!
//! A thread of its own talks to it over one session-bus connection and
//! reads everything it sends from one ordered stream, so its signals and
//! the answers to our calls reach the main loop in the order it sent them. On the main loop,
//! [`Agreement`] decides: a switch made here applies at once and is sent; a
//! switch made there is followed only while none of ours is on its way,
//! and when the last of ours is answered, its value wins if it differs.
//! Only in a Caelum session (as KWin's names, `super::caelum_session`):
//! a compositor in a Plasma session never touches Plasma's activities.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::num::NonZeroU32;
use std::pin::{Pin, pin};
use std::task::Poll;
use std::time::{Duration, Instant};

use caelum_config::ActivityConfig;
use smithay::reexports::calloop::channel::{self, Event as ChannelEvent, Sender};
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, Message, MessageStream};

use crate::state::State;

const NAME: &str = "org.kde.ActivityManager";
const PATH: &str = "/ActivityManager/Activities";
const IFACE: &str = "org.kde.ActivityManager.Activities";
const BUS: &str = "org.freedesktop.DBus";
/// After a change signal, how long the list waits for more of the burst
/// (`AddActivity` alone signals twice; a settings page makes several
/// calls), and the longest it waits while they keep coming.
const QUIET: Duration = Duration::from_millis(100);
const MOST: Duration = Duration::from_secs(1);

/// What the main loop asks of kactivitymanagerd.
#[derive(Debug)]
pub enum ToKamd {
    Set(String),
    Add(String),
    Remove(String),
}

/// What the main loop hears, in the order kactivitymanagerd sent it.
#[derive(Debug, PartialEq)]
pub enum FromKamd {
    /// Its activities: it is there.
    List(Vec<ActivityConfig>),
    /// Its current activity: `CurrentActivityChanged`, or the answer to
    /// `CurrentActivity`.
    Current(String),
    /// One of our `SetCurrentActivity` calls is over (answered, failed, or
    /// kactivitymanagerd went away first): exactly one per [`ToKamd::Set`].
    SetDone,
    /// It went away (or the link to the bus ended).
    Gone,
    /// It is not on the bus and the bus could not start it.
    Absent,
}

/// The agreement rule of `proofs/ActivityManager.lean`: `heard` is the
/// model's `kh`, `in_flight` its `n`.
#[derive(Debug, Default)]
pub struct Agreement {
    /// kactivitymanagerd answered and has not gone away since.
    pub present: bool,
    /// Started and waiting for its first answer (`List` or `Absent`).
    pub waiting: bool,
    /// Its current activity as last heard since it last appeared.
    heard: Option<String>,
    /// Our `SetCurrentActivity` calls not over yet.
    in_flight: u32,
    /// A switch made here that it may not have heard: sent again when it
    /// is back.
    switched_away: bool,
}

impl Agreement {
    /// A switch made here: whether to send `SetCurrentActivity`.
    pub fn local(&mut self) -> bool {
        if self.present {
            self.in_flight += 1;
        } else {
            self.switched_away = true;
        }
        self.present
    }

    /// Takes in an event; returns whether to send the current activity
    /// now (it is back after a switch it did not hear).
    pub fn event(&mut self, ev: &FromKamd) -> bool {
        match ev {
            FromKamd::List(_) => {
                self.waiting = false;
                let back = !self.present;
                self.present = true;
                back && std::mem::take(&mut self.switched_away)
            }
            FromKamd::Current(id) => {
                self.heard = Some(id.clone());
                false
            }
            FromKamd::SetDone => {
                self.in_flight = self.in_flight.saturating_sub(1);
                false
            }
            FromKamd::Gone => {
                self.waiting = false;
                self.present = false;
                self.heard = None;
                if self.in_flight > 0 {
                    self.switched_away = true;
                }
                false
            }
            FromKamd::Absent => {
                self.waiting = false;
                false
            }
        }
    }

    /// The activity to follow now: kactivitymanagerd's, if it differs from
    /// `current`, is one we know, and none of our calls is on its way.
    pub fn follow(&self, current: &str, known: impl Fn(&str) -> bool) -> Option<String> {
        if !self.present || self.in_flight > 0 {
            return None;
        }
        let heard = self.heard.as_deref()?;
        (heard != current && known(heard)).then(|| heard.to_owned())
    }
}

/// The link, held by the main loop.
#[derive(Debug)]
pub struct Kamd {
    to: async_channel::Sender<ToKamd>,
    pub agreement: Agreement,
}

impl Kamd {
    /// A switch made here to `id`.
    pub fn switched(&mut self, id: &str) {
        if self.agreement.local() && self.to.try_send(ToKamd::Set(id.to_owned())).is_err() {
            self.agreement.event(&FromKamd::SetDone);
        }
    }

    pub fn send(&self, r: ToKamd) -> Result<(), String> {
        self.to
            .try_send(r)
            .map_err(|_| "the link to the activity manager has ended".to_owned())
    }
}

impl State {
    /// Links to kactivitymanagerd in a Caelum session (as KWin's names).
    pub fn kamd_start(&mut self) {
        if !super::caelum_session() {
            return;
        }
        let (tx, rx) = channel::channel::<FromKamd>();
        let inserted = self.loop_handle.insert_source(rx, |event, _, state| {
            if let ChannelEvent::Msg(ev) = event {
                state.wm_activities_kamd(ev);
            }
        });
        if let Err(e) = inserted {
            tracing::warn!("activity manager source: {e}");
            return;
        }
        let (to, requests) = async_channel::unbounded();
        let run = move || {
            if let Err(e) = async_io::block_on(serve(&tx, requests)) {
                tracing::info!("no link to the activity manager: {e}");
            }
            let _ = tx.send(FromKamd::Gone);
        };
        if let Err(e) = std::thread::Builder::new().name("kamd".into()).spawn(run) {
            tracing::warn!("kamd thread: {e}");
            return;
        }
        let agreement = Agreement {
            waiting: true,
            ..Agreement::default()
        };
        self.wm_activities_link(Kamd { to, agreement });
    }
}

/// What a call of ours was.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pending {
    List,
    Current,
    Set,
    /// `AddActivity`, `RemoveActivity`: only a failure is told (logged).
    Change,
    Bus,
}

struct Link<'a> {
    conn: &'a Connection,
    events: &'a Sender<FromKamd>,
    calls: BTreeMap<NonZeroU32, Pending>,
    /// It has answered `ListActivitiesWithInformation` once.
    seen: bool,
    /// A change signal came while a list call was on its way: should
    /// that call fail, the list is asked for again.
    skipped: bool,
    /// The burst of change signals not asked about yet: when its first
    /// came, and when to ask.
    burst: Option<(Instant, Instant)>,
}

enum Got {
    Request(Option<ToKamd>),
    Message(Option<zbus::Result<Message>>),
    Due,
}

async fn serve(
    events: &Sender<FromKamd>,
    requests: async_channel::Receiver<ToKamd>,
) -> zbus::Result<()> {
    let conn = Connection::session().await?;
    let mut stream = MessageStream::from(&conn);
    let mut link = Link {
        conn: &conn,
        events,
        calls: BTreeMap::new(),
        seen: false,
        skipped: false,
        burst: None,
    };
    let signals = format!("type='signal',sender='{NAME}',path='{PATH}',interface='{IFACE}'");
    let owner = format!(
        "type='signal',sender='{BUS}',interface='{BUS}',member='NameOwnerChanged',arg0='{NAME}'"
    );
    for rule in [signals, owner] {
        link.call(
            BUS,
            "/org/freedesktop/DBus",
            BUS,
            "AddMatch",
            &(rule,),
            Pending::Bus,
        )
        .await;
    }
    // The first call starts kactivitymanagerd if it is not running and the
    // bus can (as a Plasma session starts it).
    link.fetch().await;
    let mut requests = pin!(requests);
    let mut timer = async_io::Timer::never();
    loop {
        match link.burst {
            Some((_, at)) => timer.set_at(at),
            None => timer = async_io::Timer::never(),
        }
        let got = poll_fn(|cx| {
            if let Poll::Ready(r) = requests.as_mut().poll_next(cx) {
                return Poll::Ready(Got::Request(r));
            }
            if Pin::new(&mut timer).poll(cx).is_ready() {
                return Poll::Ready(Got::Due);
            }
            Pin::new(&mut stream).poll_next(cx).map(Got::Message)
        })
        .await;
        match got {
            Got::Request(None) => return Ok(()),
            Got::Request(Some(r)) => link.request(r).await,
            Got::Message(None) => return Ok(()),
            Got::Message(Some(Ok(m))) => link.message(&m).await,
            Got::Message(Some(Err(e))) => tracing::debug!("activity manager link: {e}"),
            Got::Due => link.due().await,
        }
    }
}

impl Link<'_> {
    fn tell(&self, ev: FromKamd) {
        let _ = self.events.send(ev);
    }

    async fn call<B>(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
        kind: Pending,
    ) where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        let built = Message::method_call(path, member)
            .and_then(|b| b.destination(dest))
            .and_then(|b| b.interface(iface))
            .and_then(|b| b.build(body));
        let sent = match built {
            Ok(m) => {
                let serial = m.primary_header().serial_num();
                self.calls.insert(serial, kind);
                let sent = self.conn.send(&m).await;
                if sent.is_err() {
                    self.calls.remove(&serial);
                }
                sent
            }
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            tracing::warn!("{iface}.{member}: {e}");
            if kind == Pending::Set {
                self.tell(FromKamd::SetDone);
            }
        }
    }

    async fn kamd(
        &mut self,
        member: &str,
        body: &(impl zbus::export::serde::Serialize + zbus::zvariant::DynamicType),
        kind: Pending,
    ) {
        self.call(NAME, PATH, IFACE, member, body, kind).await;
    }

    /// Its list, then its current activity: the second answer is the value
    /// after the first, as a signal would be.
    async fn fetch(&mut self) {
        self.kamd("ListActivitiesWithInformation", &(), Pending::List)
            .await;
        self.kamd("CurrentActivity", &(), Pending::Current).await;
    }

    /// Whether a list call is on its way. Its answer has every change
    /// whose signal comes before it: kactivitymanagerd handles one call at
    /// a time, signals a change after making it, and sends in order.
    fn listing(&self) -> bool {
        self.calls.values().any(|k| *k == Pending::List)
    }

    /// A change signal: the list is asked for once the burst is quiet
    /// for [`QUIET`] (at most [`MOST`] after its first signal), so a
    /// burst of edits costs one call. One on its way already covers it.
    fn changed(&mut self) {
        if self.listing() {
            self.skipped = true;
            return;
        }
        let now = Instant::now();
        let first = self.burst.map_or(now, |(first, _)| first);
        self.burst = Some((first, (now + QUIET).min(first + MOST)));
    }

    /// The burst is quiet: ask (unless a call on its way covers it).
    async fn due(&mut self) {
        self.burst = None;
        if !self.listing() {
            self.kamd("ListActivitiesWithInformation", &(), Pending::List)
                .await;
        }
    }

    async fn request(&mut self, r: ToKamd) {
        match r {
            ToKamd::Set(id) => self.kamd("SetCurrentActivity", &(id,), Pending::Set).await,
            ToKamd::Add(name) => self.kamd("AddActivity", &(name,), Pending::Change).await,
            ToKamd::Remove(id) => self.kamd("RemoveActivity", &(id,), Pending::Change).await,
        }
    }

    /// It went away: our calls to it are over (`SetDone` for each `Set`,
    /// after `Gone`, so the main loop does not take them as answers).
    fn gone(&mut self) {
        self.tell(FromKamd::Gone);
        self.skipped = false;
        self.burst = None;
        let sets = self.calls.values().filter(|k| **k == Pending::Set).count();
        self.calls.retain(|_, k| *k == Pending::Bus);
        for _ in 0..sets {
            self.tell(FromKamd::SetDone);
        }
    }

    async fn message(&mut self, m: &Message) {
        let h = m.header();
        match m.message_type() {
            Type::MethodReturn | Type::Error => {
                let Some(kind) = h.reply_serial().and_then(|s| self.calls.remove(&s)) else {
                    return;
                };
                let ok = m.message_type() == Type::MethodReturn;
                match kind {
                    Pending::List => match ok.then(|| list(m)).flatten() {
                        Some(l) => {
                            self.seen = true;
                            self.skipped = false;
                            self.tell(FromKamd::List(l));
                        }
                        None if !self.seen => self.tell(FromKamd::Absent),
                        // The changes it skipped are not in a failed answer.
                        None => {
                            if std::mem::take(&mut self.skipped) {
                                self.changed();
                            }
                        }
                    },
                    Pending::Current => {
                        if let Some(id) =
                            ok.then(|| m.body().deserialize::<String>().ok()).flatten()
                        {
                            self.tell(FromKamd::Current(id));
                        }
                    }
                    Pending::Set => self.tell(FromKamd::SetDone),
                    Pending::Change if !ok => {
                        let name = h.error_name().map(|n| n.to_string()).unwrap_or_default();
                        tracing::warn!("activity manager refused a change: {name}");
                    }
                    Pending::Change | Pending::Bus => {}
                }
            }
            Type::Signal => {
                let iface = h.interface().map(|i| i.as_str());
                let member = h.member().map(|m| m.as_str());
                match (iface, member) {
                    (Some(IFACE), Some("CurrentActivityChanged")) => {
                        if let Ok(id) = m.body().deserialize::<String>() {
                            self.tell(FromKamd::Current(id));
                        }
                    }
                    (
                        Some(IFACE),
                        Some("ActivityAdded" | "ActivityRemoved" | "ActivityChanged"),
                    ) => self.changed(),
                    (Some(BUS), Some("NameOwnerChanged")) => {
                        let Ok((name, _, owner)) =
                            m.body().deserialize::<(String, String, String)>()
                        else {
                            return;
                        };
                        if name != NAME {
                        } else if owner.is_empty() {
                            self.gone();
                        } else {
                            self.fetch().await;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// `ListActivitiesWithInformation`: `a(ssssi)` on the wire (id, name,
/// description, icon, state), although its XML says `a(ssssii)`; both are
/// read.
fn list(m: &Message) -> Option<Vec<ActivityConfig>> {
    let body = m.body();
    let rows: Vec<(String, String, String)> =
        match body.deserialize::<Vec<(String, String, String, String, i32)>>() {
            Ok(v) => v
                .into_iter()
                .map(|(id, name, _, icon, _)| (id, name, icon))
                .collect(),
            Err(_) => body
                .deserialize::<Vec<(String, String, String, String, i32, i32)>>()
                .ok()?
                .into_iter()
                .map(|(id, name, _, icon, _, _)| (id, name, icon))
                .collect(),
        };
    Some(activities(rows))
}

/// Activities as the importer reads them from `kactivitymanagerdrc`:
/// by name, then id; no icon shows `activities`.
fn activities(rows: Vec<(String, String, String)>) -> Vec<ActivityConfig> {
    let mut list: Vec<ActivityConfig> = rows
        .into_iter()
        .map(|(id, name, icon)| ActivityConfig {
            id,
            name,
            icon: if icon.is_empty() {
                "activities".into()
            } else {
                icon
            },
        })
        .collect();
    list.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn reads_the_list_as_sent_and_as_documented() {
        let rows = vec![
            (
                "b".to_owned(),
                "Work".to_owned(),
                String::new(),
                "folder-work".to_owned(),
                2,
            ),
            (
                "a".to_owned(),
                "Default".to_owned(),
                String::new(),
                String::new(),
                2,
            ),
        ];
        let sent = Message::signal(PATH, IFACE, "X")
            .unwrap()
            .build(&(rows.clone(),))
            .unwrap();
        let six: Vec<_> = rows
            .into_iter()
            .map(|(a, b, c, d, e)| (a, b, c, d, e, 0))
            .collect();
        let documented = Message::signal(PATH, IFACE, "X")
            .unwrap()
            .build(&(six,))
            .unwrap();
        let want = vec![
            ActivityConfig {
                id: "a".into(),
                name: "Default".into(),
                icon: "activities".into(),
            },
            ActivityConfig {
                id: "b".into(),
                name: "Work".into(),
                icon: "folder-work".into(),
            },
        ];
        assert_eq!(list(&sent), Some(want.clone()));
        assert_eq!(list(&documented), Some(want));
    }

    /// kactivitymanagerd as observed on a private bus: calls in order, the
    /// signal before the reply, no signal for the same value or an unknown
    /// id; removing the current activity moves to another one first.
    struct Sim {
        valid: Vec<u8>,
        k: u8,
        to_k: VecDeque<u8>,
        from_k: VecDeque<FromKamd>,
        agreement: Agreement,
        c: u8,
        rng: u64,
    }

    fn id(x: u8) -> String {
        x.to_string()
    }

    impl Sim {
        fn new(seed: u64) -> Sim {
            let mut s = Sim {
                valid: vec![0, 1, 2, 3],
                k: 2,
                to_k: VecDeque::new(),
                from_k: VecDeque::new(),
                agreement: Agreement::default(),
                c: 0,
                rng: seed | 1,
            };
            s.from_k.push_back(FromKamd::List(Vec::new()));
            s.from_k.push_back(FromKamd::Current(id(2)));
            s
        }

        fn roll(&mut self, n: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.rng % n
        }

        /// A switch made here, to any id (it may have been removed there).
        fn user(&mut self, x: u8) {
            if x != self.c {
                self.c = x;
                if self.agreement.local() {
                    self.to_k.push_back(x);
                }
            }
        }

        fn handle(&mut self) {
            let Some(x) = self.to_k.pop_front() else {
                return;
            };
            if self.valid.contains(&x) && x != self.k {
                self.k = x;
                self.from_k.push_back(FromKamd::Current(id(x)));
            }
            self.from_k.push_back(FromKamd::SetDone);
        }

        fn external(&mut self, y: u8) {
            if self.valid.contains(&y) && y != self.k {
                self.k = y;
                self.from_k.push_back(FromKamd::Current(id(y)));
            }
        }

        fn remove(&mut self, r: u8) {
            if self.valid.len() > 1 && self.valid.contains(&r) {
                self.valid.retain(|v| *v != r);
                if self.k == r {
                    self.k = self.valid[0];
                    self.from_k.push_back(FromKamd::Current(id(self.k)));
                }
            }
        }

        /// Returns whether the compositor's activity changed.
        fn deliver(&mut self) -> bool {
            let Some(ev) = self.from_k.pop_front() else {
                return false;
            };
            let before = self.c;
            if self.agreement.event(&ev) && self.agreement.local() {
                self.to_k.push_back(self.c);
            }
            if let Some(f) = self.agreement.follow(&id(self.c), |_| true) {
                self.c = f.parse().unwrap();
            }
            self.c != before
        }

        fn drain(&mut self) {
            while !self.to_k.is_empty() || !self.from_k.is_empty() {
                self.handle();
                self.deliver();
            }
        }
    }

    #[test]
    fn agrees_once_quiet_whatever_happened() {
        for seed in 1..400u64 {
            let mut s = Sim::new(seed * 7919);
            for _ in 0..60 {
                let x = s.roll(5) as u8;
                match s.roll(6) {
                    0 => s.user(x),
                    1 => s.handle(),
                    2 => s.external(x),
                    3 => s.remove(x),
                    _ => {
                        s.deliver();
                    }
                }
            }
            s.drain();
            assert_eq!(s.c, s.k, "seed {seed}");
        }
    }

    #[test]
    fn own_switches_never_flicker_back() {
        for seed in 1..400u64 {
            let mut s = Sim::new(seed * 104_729);
            s.drain();
            assert_eq!(s.c, 2);
            for _ in 0..60 {
                let x = s.roll(4) as u8;
                match s.roll(3) {
                    0 => s.user(x),
                    1 => s.handle(),
                    _ => assert!(!s.deliver(), "seed {seed}: an echo moved the compositor"),
                }
            }
            let last = s.c;
            while !s.to_k.is_empty() || !s.from_k.is_empty() {
                s.handle();
                assert!(!s.deliver(), "seed {seed}");
            }
            assert_eq!((s.c, s.k), (last, last));
        }
    }

    /// The case that passes the early checks and fails late: our switch to
    /// an activity removed meanwhile is refused, and kactivitymanagerd's
    /// value wins when the refusal arrives.
    #[test]
    fn a_refused_switch_gives_way() {
        let mut s = Sim::new(1);
        s.drain();
        s.remove(3);
        s.user(3);
        assert_eq!(s.c, 3);
        s.handle();
        assert_eq!(s.from_k, [FromKamd::SetDone]);
        assert!(s.deliver());
        assert_eq!((s.c, s.k), (2, 2));
    }

    /// Following every signal (the naive rule) would show 1 again after the
    /// user's 1 then 2; the counter holds 2.
    #[test]
    fn quick_switches_hold() {
        let mut s = Sim::new(1);
        s.drain();
        s.user(1);
        s.user(3);
        s.handle();
        assert!(!s.deliver());
        assert_eq!(s.c, 3);
        s.drain();
        assert_eq!((s.c, s.k), (3, 3));
    }

    #[test]
    fn away_and_back() {
        let mut s = Agreement::default();
        s.event(&FromKamd::List(Vec::new()));
        s.event(&FromKamd::Current("a".into()));
        assert!(s.local());
        s.event(&FromKamd::Gone);
        s.event(&FromKamd::SetDone);
        assert_eq!(s.follow("b", |_| true), None);
        assert!(!s.local());
        // Back: the switch it missed is sent again; its stale value is not
        // followed meanwhile.
        assert!(s.event(&FromKamd::List(Vec::new())));
        assert!(s.local());
        s.event(&FromKamd::Current("a".into()));
        assert_eq!(s.follow("b", |_| true), None);
        s.event(&FromKamd::Current("b".into()));
        s.event(&FromKamd::SetDone);
        assert_eq!(s.follow("b", |_| true), None);
    }
}
