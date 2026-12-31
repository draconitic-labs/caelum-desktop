//! The D-Bus side of idle inhibition:
//! kscreenlocker's `org.freedesktop.ScreenSaver` and `org.kde.screensaver`,
//! powerdevil's `org.freedesktop.PowerManagement` (and `.Inhibit`) and its
//! PolicyAgent, owned as `org.kde.Solid.PowerManagement.PolicyAgent` (where
//! kscreenlocker calls it) and `org.kde.Solid.PowerManagement` (where the
//! KDE portal's Inhibit backend calls it).
//!
//! A thread owns the connection and the [`Registry`] and answers every call
//! itself; the main loop hears only what moves the idle stages ([`Msg`]) and
//! tells the thread the lock state ([`Event`]). Each caller is watched with a
//! match rule on its own name, so its inhibitions end when it leaves the bus
//! and nobody else's comings and goings wake the thread.
//!
//! The names are requested without `DoNotQueue`: one already owned (a
//! powerdevil left running) is logged and queued for, and the bus hands it
//! over when its owner leaves. Nothing is activatable: the compositor owns
//! the names at runtime, in a Caelum session only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use enumflags2::BitFlags;
use futures_lite::StreamExt;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use super::indexer;
use super::registry::{Change, Listed, Registry, SCREEN, SLEEP, Summary};

/// kscreenlocker serves one object at both paths.
const SCREENSAVER_PATHS: [&str; 2] = ["/ScreenSaver", "/org/freedesktop/ScreenSaver"];
pub(super) const PM_PATH: &str = "/org/freedesktop/PowerManagement";
const PM_INHIBIT_PATH: &str = "/org/freedesktop/PowerManagement/Inhibit";
const AGENT_PATH: &str = "/org/kde/Solid/PowerManagement/PolicyAgent";
const SOLID_PATH: &str = "/org/kde/Solid/PowerManagement";
const PROFILE_PATH: &str = "/org/kde/Solid/PowerManagement/Actions/PowerProfile";

pub const NAMES: [&str; 6] = [
    "org.freedesktop.ScreenSaver",
    "org.kde.screensaver",
    "org.freedesktop.PowerManagement",
    "org.freedesktop.PowerManagement.Inhibit",
    "org.kde.Solid.PowerManagement.PolicyAgent",
    "org.kde.Solid.PowerManagement",
];

/// What the main loop must act on.
#[derive(Debug)]
pub enum Msg {
    /// What the inhibitions block now (sent when it changed).
    Policies(Summary),
    /// `ScreenSaver.Lock`, `SetActive(true)`.
    Lock,
    /// `ScreenSaver.SimulateUserActivity`.
    Activity,
    /// `PowerManagement.Suspend`.
    Suspend,
    /// `PowerManagement.Hibernate`.
    Hibernate,
    /// `ScreenSaver.GetSessionIdleTime`: seconds since the last input.
    IdleTime(async_channel::Sender<u32>),
}

/// What the main loop tells the services.
#[derive(Debug)]
pub enum Event {
    /// The session is locked (the locker confirmed) or unlocked.
    Locked(bool),
    /// A lock starts (`org.kde.screensaver.AboutToLock`).
    AboutToLock,
}

pub struct Options {
    /// The bus to serve on; `None` is the session bus.
    pub address: Option<String>,
    /// Ask logind and UPower on the system bus (`CanSuspend` and the rest,
    /// `GetPowerSaveStatus`, logind's inhibitors).
    pub system: bool,
    /// The system bus to use instead of the default one (tests).
    pub system_address: Option<String>,
    /// `{who, why}` the user blocked (powerdevilrc).
    pub blocked: Vec<(String, String)>,
    /// How long an inhibition waits before it is enforced.
    pub grace: Duration,
    /// `[session] index_contents_minutes`; zero leaves the file indexer to
    /// itself.
    pub index_every: Duration,
}

type Out = Box<dyn Fn(Msg) + Send + Sync>;

struct Shared {
    reg: Mutex<Registry>,
    out: Out,
    grace: Duration,
    /// The callers watched for leaving the bus, with their watch.
    watches: Mutex<HashMap<String, zbus::Task<()>>>,
    /// Since when the session is locked.
    locked: Mutex<Option<Instant>>,
    /// The summary the main loop last heard.
    sent: Mutex<Summary>,
    conn: OnceLock<Connection>,
    system: OnceLock<Connection>,
    system_address: Option<String>,
    upower: OnceLock<zbus::Proxy<'static>>,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sender(hdr: &Header<'_>) -> Option<String> {
    hdr.sender().map(|s| s.to_string())
}

impl Shared {
    /// A new inhibition: pending for the grace, its caller watched.
    async fn add(
        self: &Arc<Self>,
        types: u32,
        who: &str,
        why: &str,
        owner: Option<String>,
        screensaver: bool,
    ) -> (u32, Option<u32>) {
        let (cookie, ss) = guard(&self.reg).add(types, who, why, owner.as_deref(), screensaver);
        tracing::debug!(cookie, types, who, why, ?owner, "inhibition asked for");
        if let Some(conn) = self.conn.get() {
            let me = Arc::clone(self);
            conn.executor()
                .spawn(
                    async move {
                        async_io::Timer::after(me.grace).await;
                        let ch = guard(&me.reg).promote(cookie);
                        me.changed(ch).await;
                    },
                    "inhibition-grace",
                )
                .detach();
        }
        if let Some(o) = owner {
            self.watch(o).await;
        }
        // A `ScreenSaver.Inhibit` keeps the session unlocked at once.
        self.publish().await;
        (cookie, ss)
    }

    /// Ends `owner`'s inhibitions when it leaves the bus.
    async fn watch(self: &Arc<Self>, owner: String) {
        if guard(&self.watches).contains_key(&owner) {
            return;
        }
        let Some(conn) = self.conn.get() else { return };
        let Ok(dbus) = DBusProxy::new(conn).await else {
            return;
        };
        let Ok(mut changes) = dbus
            .receive_name_owner_changed_with_args(&[(0, owner.as_str())])
            .await
        else {
            return;
        };
        // It may have left before the match rule was in place.
        let present = match BusName::try_from(owner.as_str()) {
            Ok(n) => dbus.name_has_owner(n).await.unwrap_or(false),
            Err(_) => false,
        };
        if !present {
            self.leave(&owner).await;
            return;
        }
        let weak = Arc::downgrade(self);
        let name = owner.clone();
        let exec = conn.clone();
        let task = conn.executor().spawn(
            async move {
                while let Some(sig) = changes.next().await {
                    if !sig.args().is_ok_and(|a| a.new_owner().is_none()) {
                        continue;
                    }
                    // Not in this task: leaving drops its watch, this task.
                    if let Some(me) = weak.upgrade() {
                        exec.executor()
                            .spawn(async move { me.leave(&name).await }, "inhibition-leave")
                            .detach();
                    }
                    break;
                }
            },
            "inhibition-watch",
        );
        guard(&self.watches).insert(owner, task);
    }

    async fn leave(self: &Arc<Self>, owner: &str) {
        let ch = guard(&self.reg).leave(owner);
        if ch != Change::default() {
            tracing::info!(owner, "left the bus: its inhibitions end");
        }
        guard(&self.watches).remove(owner);
        self.changed(ch).await;
    }

    /// Signals what changed, unwatches callers holding nothing, and tells
    /// the main loop when what is blocked changed.
    async fn changed(self: &Arc<Self>, ch: Change) {
        {
            let reg = guard(&self.reg);
            guard(&self.watches).retain(|o, _| reg.holds(o));
        }
        // Who blocks idle, once it holds past the grace: callers that
        // inhibit and release within it (browsers do, many times a minute)
        // stay at debug.
        for a in &ch.added {
            let (who, why) = (
                a.first().map_or("", String::as_str),
                a.get(1).map_or("", String::as_str),
            );
            tracing::info!("inhibition in effect: {who}: {why}");
        }
        for who in &ch.removed {
            tracing::info!("inhibition ended: {who}");
        }
        if let Some(conn) = self.conn.get()
            && let Ok(e) = SignalEmitter::new(conn, AGENT_PATH)
        {
            let agent = PolicyAgent {
                shared: Arc::clone(self),
            };
            if ch.active_changed() {
                let _ = PolicyAgent::inhibitions_changed(&e, ch.added.clone(), ch.removed.clone())
                    .await;
                let _ = agent.active_inhibitions_changed(&e).await;
            }
            if ch.requested {
                let _ = agent.requested_inhibitions_changed(&e).await;
            }
        }
        self.publish().await;
    }

    async fn publish(&self) {
        let now = guard(&self.reg).summary();
        let before = std::mem::replace(&mut *guard(&self.sent), now);
        if now == before {
            return;
        }
        tracing::debug!(?now, "inhibitions");
        (self.out)(Msg::Policies(now));
        if now.sleep != before.sleep
            && let Some(conn) = self.conn.get()
            && let Ok(e) = SignalEmitter::new(conn, PM_INHIBIT_PATH)
        {
            let _ = PmInhibit::has_inhibit_changed(&e, now.sleep).await;
        }
    }

    async fn event(&self, ev: Event) {
        let Some(conn) = self.conn.get() else { return };
        match ev {
            Event::Locked(on) => {
                {
                    let mut l = guard(&self.locked);
                    if l.is_some() == on {
                        return;
                    }
                    *l = on.then(Instant::now);
                }
                for p in SCREENSAVER_PATHS {
                    if let Ok(e) = SignalEmitter::new(conn, p) {
                        let _ = ScreenSaver::active_changed(&e, on).await;
                    }
                }
            }
            Event::AboutToLock => {
                for p in SCREENSAVER_PATHS {
                    if let Ok(e) = SignalEmitter::new(conn, p) {
                        let _ = KScreenSaver::about_to_lock(&e).await;
                    }
                }
            }
        }
    }

    async fn system(&self) -> Option<&Connection> {
        if self.system.get().is_none() {
            let made = match &self.system_address {
                Some(a) => match zbus::connection::Builder::address(a.as_str()) {
                    Ok(b) => b.build().await,
                    Err(e) => Err(e),
                },
                None => Connection::system().await,
            };
            match made {
                Ok(c) => {
                    let _ = self.system.set(c);
                }
                Err(e) => {
                    tracing::debug!("system bus: {e}");
                    return None;
                }
            }
        }
        self.system.get()
    }

    /// logind's `Can*` answer as a yes (`challenge`: allowed after asking
    /// polkit, which the session's agent does).
    async fn can(&self, method: &str) -> bool {
        let Some(sys) = self.system().await else {
            return false;
        };
        sys.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            method,
            &(),
        )
        .await
        .and_then(|m| m.body().deserialize::<String>())
        .is_ok_and(|s| s == "yes" || s == "challenge")
    }

    /// powerdevil's power-save status: on battery (UPower's `OnBattery`).
    async fn on_battery(&self) -> bool {
        match self.upower.get() {
            Some(p) => p.get_property::<bool>("OnBattery").await.unwrap_or(false),
            None => false,
        }
    }

    /// Follows UPower's `OnBattery` for `PowerSaveStatusChanged`.
    async fn follow_upower(self: Arc<Self>) {
        let Some(sys) = self.system().await else {
            return;
        };
        let Ok(p) = zbus::Proxy::new(
            sys,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )
        .await
        else {
            return;
        };
        let mut changes = p.receive_property_changed::<bool>("OnBattery").await;
        let mut last = p.get_property::<bool>("OnBattery").await.ok();
        let _ = self.upower.set(p);
        while let Some(c) = changes.next().await {
            let Ok(now) = c.get().await else { continue };
            if last == Some(now) {
                continue;
            }
            last = Some(now);
            if let Some(conn) = self.conn.get()
                && let Ok(e) = SignalEmitter::new(conn, PM_PATH)
            {
                let _ = PowerManagement::power_save_status_changed(&e, now).await;
            }
        }
    }

    /// powerdevil's `checkLogindInhibitions`: logind's blocking inhibitors
    /// for idle or sleep (`systemd-inhibit --what=idle …`), except the
    /// compositor's own, are held here as inhibitions of their own, with the
    /// same grace and user blocks, and released when logind no longer lists
    /// them. logind announces a change of its blocking set by
    /// `PropertiesChanged` of `BlockInhibited`.
    async fn follow_logind(self: Arc<Self>) {
        let Some(sys) = self.system().await else {
            return;
        };
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .path(LOGIN1_PATH)
            .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
            .and_then(|b| b.member("PropertiesChanged"))
            .and_then(|b| b.arg(0, LOGIN1_MANAGER));
        let Ok(rule) = rule else { return };
        // Subscribed before the first listing, so no change falls between.
        let Ok(mut changes) =
            zbus::MessageStream::for_match_rule(rule.build(), sys, Some(16)).await
        else {
            return;
        };
        let mut held = HashMap::new();
        self.sync_logind(sys, &mut held).await;
        while let Some(m) = changes.next().await {
            let Ok(m) = m else { continue };
            let Ok((_, changed, invalidated)) = m.body().deserialize::<(
                String,
                HashMap<String, zbus::zvariant::OwnedValue>,
                Vec<String>,
            )>() else {
                continue;
            };
            if changed.contains_key("BlockInhibited")
                || invalidated.iter().any(|p| p == "BlockInhibited")
            {
                self.sync_logind(sys, &mut held).await;
            }
        }
    }

    async fn sync_logind(self: &Arc<Self>, sys: &Connection, held: &mut HashMap<Inhibitor, u32>) {
        let listed = sys
            .call_method(
                Some(LOGIN1),
                LOGIN1_PATH,
                Some(LOGIN1_MANAGER),
                "ListInhibitors",
                &(),
            )
            .await
            .and_then(|m| m.body().deserialize::<Vec<Inhibitor>>());
        let listed = match listed {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!("logind inhibitors: {e}");
                return;
            }
        };
        let (new, gone) = logind_diff(held, &listed, std::process::id());
        for i in gone {
            if let Some(cookie) = held.remove(&i) {
                tracing::debug!(who = i.1, why = i.2, "logind inhibitor gone");
                let ch = guard(&self.reg).release(cookie);
                self.changed(ch).await;
            }
        }
        for i in new {
            let (cookie, _) = self.add(logind_types(&i.0), &i.1, &i.2, None, false).await;
            held.insert(i, cookie);
        }
    }
}

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";

/// One of logind's `ListInhibitors`: what (`idle:sleep:…`), who, why, mode,
/// uid, pid.
type Inhibitor = (String, String, String, String, u32, u32);

/// PolicyAgent types for logind's `what` (powerdevil
/// `policiesInLogindWhat`): sleep is InterruptSession, idle is
/// ChangeScreenSettings.
fn logind_types(what: &str) -> u32 {
    what.split(':').fold(0, |t, w| match w {
        "sleep" => t | SLEEP,
        "idle" => t | SCREEN,
        _ => t,
    })
}

/// Which listed inhibitors to start holding and which held ones logind no
/// longer lists. Only blocking ones count (`block`, and systemd's
/// `block-weak`, which blocks everyone but a privileged override), for idle
/// or sleep, and not the process `me` (powerdevil skips its own pid).
fn logind_diff(
    held: &HashMap<Inhibitor, u32>,
    listed: &[Inhibitor],
    me: u32,
) -> (Vec<Inhibitor>, Vec<Inhibitor>) {
    let wanted: Vec<&Inhibitor> = listed
        .iter()
        .filter(|i| matches!(i.3.as_str(), "block" | "block-weak"))
        .filter(|i| i.5 != me && logind_types(&i.0) != 0)
        .collect();
    let new = wanted
        .iter()
        .filter(|i| !held.contains_key(**i))
        .map(|i| (*i).clone())
        .collect();
    let gone = held
        .keys()
        .filter(|h| !wanted.contains(h))
        .cloned()
        .collect();
    (new, gone)
}

/// `org.freedesktop.ScreenSaver`, as kscreenlocker serves it.
struct ScreenSaver {
    shared: Arc<Shared>,
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    fn lock(&self) {
        (self.shared.out)(Msg::Lock);
    }

    fn simulate_user_activity(&self) {
        (self.shared.out)(Msg::Activity);
    }

    fn get_active(&self) -> bool {
        guard(&self.shared.locked).is_some()
    }

    /// Seconds locked, as the specification says (kscreenlocker answers
    /// milliseconds).
    fn get_active_time(&self) -> u32 {
        guard(&self.shared.locked).map_or(0, |t| {
            u32::try_from(t.elapsed().as_secs()).unwrap_or(u32::MAX)
        })
    }

    /// Seconds since the last input (kscreenlocker answers NotSupported on
    /// Wayland).
    async fn get_session_idle_time(&self) -> zbus::fdo::Result<u32> {
        let (tx, rx) = async_channel::bounded(1);
        (self.shared.out)(Msg::IdleTime(tx));
        rx.recv()
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is gone".into()))
    }

    fn set_active(&self, e: bool) -> bool {
        if e {
            (self.shared.out)(Msg::Lock);
        }
        e
    }

    async fn inhibit(
        &self,
        application_name: String,
        reason_for_inhibit: String,
        #[zbus(header)] hdr: Header<'_>,
    ) -> u32 {
        let (_, ss) = self
            .shared
            .add(
                SCREEN,
                &application_name,
                &reason_for_inhibit,
                sender(&hdr),
                true,
            )
            .await;
        ss.unwrap_or(0)
    }

    async fn un_inhibit(&self, cookie: u32) {
        let ch = guard(&self.shared.reg).release_screensaver(cookie);
        self.shared.changed(ch).await;
    }

    /// No screen savers to throttle (kscreenlocker: none either).
    fn throttle(&self, _application_name: String, _reason_for_inhibit: String) -> u32 {
        0
    }

    fn un_throttle(&self, _cookie: u32) {}

    #[zbus(signal)]
    async fn active_changed(emitter: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
}

/// `org.kde.screensaver`, beside it.
struct KScreenSaver;

#[interface(name = "org.kde.screensaver")]
impl KScreenSaver {
    /// The lock's settings are Caelum's `[idle]`, reloaded with the config.
    fn configure(&self) {}

    #[zbus(signal)]
    async fn about_to_lock(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// `org.freedesktop.PowerManagement`, as powerdevil's FdoConnector.
struct PowerManagement {
    shared: Arc<Shared>,
}

#[interface(name = "org.freedesktop.PowerManagement")]
impl PowerManagement {
    /// An explicit request: inhibitions do not stop it (powerdevil
    /// bypasses its policy check for explicit triggers; logind still
    /// honours its own block inhibitors).
    fn suspend(&self) {
        (self.shared.out)(Msg::Suspend);
    }

    fn hibernate(&self) {
        (self.shared.out)(Msg::Hibernate);
    }

    async fn can_suspend(&self) -> bool {
        self.shared.can("CanSuspend").await
    }

    async fn can_hibernate(&self) -> bool {
        self.shared.can("CanHibernate").await
    }

    async fn can_hybrid_suspend(&self) -> bool {
        self.shared.can("CanHybridSleep").await
    }

    async fn can_suspend_then_hibernate(&self) -> bool {
        self.shared.can("CanSuspendThenHibernate").await
    }

    async fn get_power_save_status(&self) -> bool {
        self.shared.on_battery().await
    }

    #[zbus(signal)]
    async fn power_save_status_changed(
        emitter: &SignalEmitter<'_>,
        save_power: bool,
    ) -> zbus::Result<()>;
}

/// `org.freedesktop.PowerManagement.Inhibit`: sleep inhibitions.
struct PmInhibit {
    shared: Arc<Shared>,
}

#[interface(name = "org.freedesktop.PowerManagement.Inhibit")]
impl PmInhibit {
    async fn inhibit(
        &self,
        application: String,
        reason: String,
        #[zbus(header)] hdr: Header<'_>,
    ) -> u32 {
        self.shared
            .add(SLEEP, &application, &reason, sender(&hdr), false)
            .await
            .0
    }

    async fn un_inhibit(&self, cookie: u32) {
        let ch = guard(&self.shared.reg).release(cookie);
        self.shared.changed(ch).await;
    }

    fn has_inhibit(&self) -> bool {
        guard(&self.shared.reg).has(SLEEP)
    }

    #[zbus(signal)]
    async fn has_inhibit_changed(
        emitter: &SignalEmitter<'_>,
        has_inhibit: bool,
    ) -> zbus::Result<()>;
}

/// powerdevil's `org.kde.Solid.PowerManagement.PolicyAgent`.
struct PolicyAgent {
    shared: Arc<Shared>,
}

#[interface(name = "org.kde.Solid.PowerManagement.PolicyAgent")]
impl PolicyAgent {
    async fn add_inhibition(
        &self,
        types: u32,
        app_name: String,
        reason: String,
        #[zbus(header)] hdr: Header<'_>,
    ) -> u32 {
        self.shared
            .add(types, &app_name, &reason, sender(&hdr), false)
            .await
            .0
    }

    async fn release_inhibition(&self, cookie: u32) {
        let ch = guard(&self.shared.reg).release(cookie);
        self.shared.changed(ch).await;
    }

    fn has_inhibition(&self, types: u32) -> bool {
        guard(&self.shared.reg).has(types)
    }

    /// For this session: powerdevilrc is the Plasma session's to write.
    async fn set_inhibition_allowed(&self, who: String, why: String, allowed: bool) {
        let ch = guard(&self.shared.reg).set_allowed(&who, &why, allowed);
        self.shared.changed(ch).await;
    }

    /// Deprecated: `{who, why}` of the active inhibitions.
    fn list_inhibitions(&self) -> Vec<Vec<String>> {
        guard(&self.shared.reg).list()
    }

    #[zbus(property)]
    fn requested_inhibitions(&self) -> Vec<Listed> {
        guard(&self.shared.reg).requested()
    }

    #[zbus(property)]
    fn active_inhibitions(&self) -> Vec<Listed> {
        guard(&self.shared.reg).active_list()
    }

    /// Deprecated: `{who, why}` that became active, `who` that stopped.
    #[zbus(signal)]
    async fn inhibitions_changed(
        emitter: &SignalEmitter<'_>,
        added: Vec<Vec<String>>,
        removed: Vec<String>,
    ) -> zbus::Result<()>;
}

/// powerdevil's own object, for System Settings' Power Management page
/// (powerdevil 6.8 `PowerKCM`, its only caller on this machine): when the
/// name appears it asks for the current profile, asks for each action with
/// a runtime requirement whether the daemon can do it and shows only
/// those settings, and says `refreshStatus` after saving. Before, the name
/// was owned for the portal's inhibitions (`PolicyAgent`) with nothing at
/// this path: every call failed and the page showed every setting.
struct SolidPowerManagement {
    shared: Arc<Shared>,
}

#[interface(name = "org.kde.Solid.PowerManagement")]
impl SolidPowerManagement {
    /// The page opens on this profile's tab.
    #[zbus(name = "currentProfile")]
    async fn current_profile(&self) -> String {
        let battery = self.shared.on_battery().await;
        if battery { "Battery" } else { "AC" }.to_owned()
    }

    #[zbus(name = "isActionSupported")]
    fn is_action_supported(&self, action: String) -> bool {
        action_supported(&action)
    }

    /// The compositor re-reads powerdevilrc when it changes (`kwin/sync.rs`).
    #[zbus(name = "refreshStatus")]
    fn refresh_status(&self) {}
}

/// Which of powerdevil's actions Caelum carries out from powerdevilrc
/// (`caelum-config`'s Plasma import): turning the display off, the power
/// button, and suspend when idle. Dimming, screen and keyboard brightness
/// and power profiles per power state are not, so the page hides them
/// rather than offer settings that do nothing.
fn action_supported(action: &str) -> bool {
    matches!(
        action,
        "DPMSControl" | "HandleButtonEvents" | "SuspendSession"
    )
}

/// powerdevil's power-profile action: the page lists its choices even
/// while the action is unsupported (a warning when the call fails). No
/// profile is switched per power state, so there are none.
struct PowerProfileAction;

#[interface(name = "org.kde.Solid.PowerManagement.Actions.PowerProfile")]
impl PowerProfileAction {
    #[zbus(name = "profileChoices")]
    fn profile_choices(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Starts the services on a thread of their own; they stop when the
/// returned sender is dropped.
pub fn start(opts: Options, out: Out) -> async_channel::Sender<Event> {
    let (tx, rx) = async_channel::unbounded();
    let run = move || async_io::block_on(serve(opts, out, rx));
    if let Err(e) = std::thread::Builder::new()
        .name("power-dbus".into())
        .spawn(run)
    {
        tracing::warn!("power-dbus thread: {e}");
    }
    tx
}

async fn serve(opts: Options, out: Out, events: async_channel::Receiver<Event>) {
    // kscreenlocker starts its cookies at a random number so that clients
    // assume nothing about them.
    let start = std::process::id() % 19_999 + 1;
    let shared = Arc::new(Shared {
        reg: Mutex::new(Registry::new(opts.blocked, start)),
        out,
        grace: opts.grace,
        watches: Mutex::new(HashMap::new()),
        locked: Mutex::new(None),
        sent: Mutex::new(Summary::default()),
        conn: OnceLock::new(),
        system: OnceLock::new(),
        system_address: opts.system_address,
        upower: OnceLock::new(),
    });
    let built = async {
        let b = match &opts.address {
            Some(a) => zbus::connection::Builder::address(a.as_str())?,
            None => zbus::connection::Builder::session()?,
        };
        let s = &shared;
        b.serve_at(
            SCREENSAVER_PATHS[0],
            ScreenSaver {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(
            SCREENSAVER_PATHS[1],
            ScreenSaver {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(SCREENSAVER_PATHS[0], KScreenSaver)?
        .serve_at(SCREENSAVER_PATHS[1], KScreenSaver)?
        .serve_at(
            PM_PATH,
            PowerManagement {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(
            PM_INHIBIT_PATH,
            PmInhibit {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(
            AGENT_PATH,
            PolicyAgent {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(
            SOLID_PATH,
            SolidPowerManagement {
                shared: Arc::clone(s),
            },
        )?
        .serve_at(PROFILE_PATH, PowerProfileAction)?
        .build()
        .await
    };
    let conn = match built.await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("idle inhibition: no session bus: {e}");
            return;
        }
    };
    let _ = shared.conn.set(conn.clone());
    for name in NAMES {
        own(&conn, name).await;
    }
    conn.executor()
        .spawn(
            indexer::pace(
                conn.clone(),
                indexer::Pacing {
                    every: opts.index_every,
                    ask: indexer::ASK,
                    latest: indexer::LATEST,
                    short: indexer::memory_short,
                },
            ),
            "file-indexer",
        )
        .detach();
    if opts.system {
        conn.executor()
            .spawn(Arc::clone(&shared).follow_upower(), "upower")
            .detach();
        conn.executor()
            .spawn(Arc::clone(&shared).follow_logind(), "logind-inhibitors")
            .detach();
    }
    while let Ok(ev) = events.recv().await {
        shared.event(ev).await;
    }
    // The compositor is going: the names go with the connection, which the
    // interfaces' shared state also holds, so it is closed here.
    if let Err(e) = conn.close().await {
        tracing::debug!("closing the idle-inhibition connection: {e}");
    }
}

/// Asks for `name`, queueing behind an owner that holds it. No flags:
/// zbus's default (replace an owner that allows it, allow being replaced,
/// never queue) would take the name from some and give it up to others.
async fn own(conn: &Connection, name: &'static str) {
    let flags: BitFlags<RequestNameFlags> = BitFlags::empty();
    match conn.request_name_with_flags(name, flags).await {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
            tracing::info!(name, "serving");
        }
        Ok(reply) => {
            let owner = match DBusProxy::new(conn).await {
                Ok(d) => match BusName::try_from(name) {
                    Ok(n) => d
                        .get_name_owner(n)
                        .await
                        .map(|o| o.to_string())
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                },
                Err(_) => String::new(),
            };
            tracing::warn!(name, owner, ?reply, "already owned: queued for it");
            let conn2 = conn.clone();
            conn.executor()
                .spawn(
                    async move {
                        let Ok(d) = DBusProxy::new(&conn2).await else {
                            return;
                        };
                        let Ok(mut got) = d.receive_name_acquired_with_args(&[(0, name)]).await
                        else {
                            return;
                        };
                        if got.next().await.is_some() {
                            tracing::info!(name, "acquired: serving");
                        }
                    },
                    "name-queue",
                )
                .detach();
        }
        Err(e) => tracing::warn!(name, "not serving: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use caelum_sysui::testbus::PrivateBus;
    use zbus::MatchRule;
    use zbus::message::Type as MsgType;
    use zbus::zvariant::OwnedValue;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);
    const GRACE: Duration = Duration::from_millis(300);

    fn scratch() -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let dir = home.join(".cache/caelum-test/power");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The services on a private bus with no service directories, and a
    /// stand-in main loop that answers `IdleTime` with 42 and passes the
    /// rest on.
    struct Rig {
        events: Option<async_channel::Sender<Event>>,
        msgs: mpsc::Receiver<Msg>,
        bus: PrivateBus,
    }

    impl Rig {
        fn start(blocked: Vec<(String, String)>) -> Rig {
            let bus = PrivateBus::start(&scratch()).unwrap();
            Rig::serve(bus, blocked)
        }

        fn serve(bus: PrivateBus, blocked: Vec<(String, String)>) -> Rig {
            Rig::serve_with(bus, blocked, None)
        }

        /// With `system` as the system bus (a fake logind on it).
        fn serve_with(
            bus: PrivateBus,
            blocked: Vec<(String, String)>,
            system: Option<String>,
        ) -> Rig {
            let (to_main, from_service) = mpsc::channel::<Msg>();
            let (pass, msgs) = mpsc::channel();
            std::thread::spawn(move || {
                for m in from_service {
                    match m {
                        Msg::IdleTime(reply) => {
                            let _ = reply.try_send(42);
                        }
                        m => {
                            let _ = pass.send(m);
                        }
                    }
                }
            });
            let opts = Options {
                address: Some(bus.address.clone()),
                system: system.is_some(),
                system_address: system,
                blocked,
                grace: GRACE,
                index_every: Duration::ZERO,
            };
            let events = start(
                opts,
                Box::new(move |m| {
                    let _ = to_main.send(m);
                }),
            );
            Rig {
                events: Some(events),
                msgs,
                bus,
            }
        }

        fn client(&self) -> Connection {
            async_io::block_on(async {
                zbus::connection::Builder::address(self.bus.address.as_str())
                    .unwrap()
                    .build()
                    .await
                    .unwrap()
            })
        }

        /// The next summary the main loop hears.
        fn policies(&self) -> Summary {
            let end = Instant::now() + WAIT;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                match self.msgs.recv_timeout(left) {
                    Ok(Msg::Policies(s)) => return s,
                    Ok(_) => continue,
                    Err(e) => panic!("no policies: {e}"),
                }
            }
        }

        fn quiet(&self, d: Duration) {
            if let Ok(m) = self.msgs.recv_timeout(d) {
                panic!("unexpected {m:?}");
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            // The service thread ends and drops its connection.
            self.events.take();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    async fn call<B, R>(
        c: &Connection,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
    ) -> R
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        c.call_method(Some(dest), path, Some(iface), method, body)
            .await
            .unwrap_or_else(|e| panic!("{dest} {method}: {e}"))
            .body()
            .deserialize::<R>()
            .unwrap()
    }

    async fn owner(c: &Connection, name: &str) -> Option<String> {
        let d = DBusProxy::new(c).await.unwrap();
        d.get_name_owner(BusName::try_from(name).unwrap())
            .await
            .ok()
            .map(|o| o.to_string())
    }

    /// Waits until `name` is owned by someone other than `not`.
    async fn owned(c: &Connection, name: &str, not: Option<&str>) -> String {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(o) = owner(c, name).await
                && Some(o.as_str()) != not
            {
                return o;
            }
            assert!(Instant::now() < end, "{name} not owned");
            async_io::Timer::after(Duration::from_millis(20)).await;
        }
    }

    async fn agent_list(c: &Connection, prop: &str) -> Vec<Listed> {
        let v: OwnedValue = call(
            c,
            "org.kde.Solid.PowerManagement",
            AGENT_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            &("org.kde.Solid.PowerManagement.PolicyAgent", prop),
        )
        .await;
        Vec::<Listed>::try_from(v).unwrap()
    }

    /// What System Settings' Power Management page calls, answered: the
    /// profile tab, the supported actions (the page shows only those),
    /// `refreshStatus` after saving and the profile choices.
    #[test]
    fn the_power_settings_page_is_answered() {
        let rig = Rig::start(Vec::new());
        let c = rig.client();
        async_io::block_on(async {
            let pm = "org.kde.Solid.PowerManagement";
            owned(&c, pm, None).await;
            let profile: String = call(&c, pm, SOLID_PATH, pm, "currentProfile", &()).await;
            assert_eq!(profile, "AC", "no UPower here");
            for (action, yes) in [
                ("DPMSControl", true),
                ("HandleButtonEvents", true),
                ("DimDisplay", false),
                ("ScreenBrightnessControl", false),
                ("KeyboardBrightnessControl", false),
                ("BrightnessControl", false),
                ("PowerProfile", false),
            ] {
                let got: bool = call(&c, pm, SOLID_PATH, pm, "isActionSupported", &(action,)).await;
                assert_eq!(got, yes, "{action}");
            }
            let () = call(&c, pm, SOLID_PATH, pm, "refreshStatus", &()).await;
            let iface = "org.kde.Solid.PowerManagement.Actions.PowerProfile";
            let choices: Vec<String> =
                call(&c, pm, PROFILE_PATH, iface, "profileChoices", &()).await;
            assert!(choices.is_empty());
        });
    }

    #[test]
    fn screensaver_inhibits_at_once_and_the_screen_after_the_grace() {
        let rig = Rig::start(Vec::new());
        let c = rig.client();
        async_io::block_on(async {
            let mut service = String::new();
            for n in NAMES {
                service = owned(&c, n, None).await;
            }
            for n in NAMES {
                assert_eq!(
                    owner(&c, n).await.as_deref(),
                    Some(service.as_str()),
                    "one connection owns {n}"
                );
            }
            let ss = "org.freedesktop.ScreenSaver";
            let cookie: u32 = call(
                &c,
                ss,
                "/ScreenSaver",
                ss,
                "Inhibit",
                &("vlc", "Playing video"),
            )
            .await;
            assert_ne!(cookie, 0);
            let s = rig.policies();
            assert!(
                s.lock_hold && !s.screen && !s.sleep,
                "the lock is held at once: {s:?}"
            );
            let s = rig.policies();
            assert!(
                s.lock_hold && s.screen && s.sleep,
                "enforced after the grace: {s:?}"
            );

            let agent = "org.kde.Solid.PowerManagement.PolicyAgent";
            let has: bool = call(&c, agent, AGENT_PATH, agent, "HasInhibition", &(SCREEN,)).await;
            assert!(has);
            let pm = "org.freedesktop.PowerManagement.Inhibit";
            let has: bool = call(&c, pm, PM_INHIBIT_PATH, pm, "HasInhibit", &()).await;
            assert!(has, "a screen inhibition blocks sleep");
            let active = agent_list(&c, "ActiveInhibitions").await;
            assert_eq!(
                active,
                vec![(
                    "idle".into(),
                    "vlc".into(),
                    "Playing video".into(),
                    "block".into(),
                    3
                )]
            );
            let idle: u32 = call(
                &c,
                ss,
                "/org/freedesktop/ScreenSaver",
                ss,
                "GetSessionIdleTime",
                &(),
            )
            .await;
            assert_eq!(idle, 42);

            let () = call(&c, ss, "/ScreenSaver", ss, "UnInhibit", &(cookie,)).await;
            assert_eq!(rig.policies(), Summary::default());
            assert!(agent_list(&c, "ActiveInhibitions").await.is_empty());
        });
    }

    #[test]
    fn a_caller_leaving_ends_its_inhibitions() {
        let rig = Rig::start(Vec::new());
        let watcher = rig.client();
        async_io::block_on(async {
            for n in NAMES {
                owned(&watcher, n, None).await;
            }
            // Released within the grace: never enforced.
            let brief = rig.client();
            let pm = "org.freedesktop.PowerManagement.Inhibit";
            let _: u32 = call(
                &brief,
                pm,
                PM_INHIBIT_PATH,
                pm,
                "Inhibit",
                &("chat", "Sound"),
            )
            .await;
            brief.close().await.unwrap();
            rig.quiet(GRACE * 2);

            let app = rig.client();
            // As the KDE portal calls it.
            let agent = "org.kde.Solid.PowerManagement";
            let iface = "org.kde.Solid.PowerManagement.PolicyAgent";
            let _: u32 = call(
                &app,
                agent,
                AGENT_PATH,
                iface,
                "AddInhibition",
                &(SLEEP, "flatpak", "Downloading"),
            )
            .await;
            let _: u32 = call(
                &app,
                pm,
                PM_INHIBIT_PATH,
                pm,
                "Inhibit",
                &("chrome", "Playing audio"),
            )
            .await;
            let s = rig.policies();
            assert!(s.sleep && !s.screen && !s.lock_hold, "{s:?}");
            // The second one is enforced a moment later, with no new summary.
            let end = Instant::now() + WAIT;
            while agent_list(&watcher, "RequestedInhibitions").await.len() < 2 {
                assert!(Instant::now() < end, "not both enforced");
                async_io::Timer::after(Duration::from_millis(20)).await;
            }

            let mut changed = zbus::MessageStream::for_match_rule(
                MatchRule::builder()
                    .msg_type(MsgType::Signal)
                    .interface(pm)
                    .unwrap()
                    .member("HasInhibitChanged")
                    .unwrap()
                    .build(),
                &watcher,
                None,
            )
            .await
            .unwrap();
            app.close().await.unwrap();
            assert_eq!(
                rig.policies(),
                Summary::default(),
                "both end with their caller"
            );
            let sig = futures_lite::future::or(changed.next(), async {
                async_io::Timer::after(WAIT).await;
                None
            })
            .await
            .expect("HasInhibitChanged")
            .unwrap();
            assert!(!sig.body().deserialize::<bool>().unwrap());
            assert!(
                agent_list(&watcher, "RequestedInhibitions")
                    .await
                    .is_empty()
            );
        });
    }

    #[test]
    fn blocked_inhibitions_are_listed_but_not_enforced() {
        let rig = Rig::start(vec![("chrome".into(), "Playing audio".into())]);
        let c = rig.client();
        async_io::block_on(async {
            let agent = "org.kde.Solid.PowerManagement.PolicyAgent";
            owned(&c, agent, None).await;
            let _: u32 = call(
                &c,
                agent,
                AGENT_PATH,
                agent,
                "AddInhibition",
                &(SLEEP, "chrome", "Playing audio"),
            )
            .await;
            rig.quiet(GRACE * 2);
            let req = agent_list(&c, "RequestedInhibitions").await;
            assert_eq!(
                req,
                vec![(
                    "sleep".into(),
                    "chrome".into(),
                    "Playing audio".into(),
                    "block".into(),
                    0
                )]
            );
            let () = call(
                &c,
                agent,
                AGENT_PATH,
                agent,
                "SetInhibitionAllowed",
                &("chrome", "Playing audio", true),
            )
            .await;
            assert!(rig.policies().sleep);
            let list: Vec<Vec<String>> =
                call(&c, agent, AGENT_PATH, agent, "ListInhibitions", &()).await;
            assert_eq!(
                list,
                vec![vec!["chrome".to_owned(), "Playing audio".to_owned()]]
            );
        });
    }

    #[test]
    fn lock_state_and_commands() {
        let rig = Rig::start(Vec::new());
        let c = rig.client();
        async_io::block_on(async {
            let ss = "org.freedesktop.ScreenSaver";
            owned(&c, ss, None).await;
            let mut active = zbus::MessageStream::for_match_rule(
                MatchRule::builder()
                    .msg_type(MsgType::Signal)
                    .interface(ss)
                    .unwrap()
                    .member("ActiveChanged")
                    .unwrap()
                    .path("/ScreenSaver")
                    .unwrap()
                    .build(),
                &c,
                None,
            )
            .await
            .unwrap();
            let events = rig.events.as_ref().unwrap();
            events.send(Event::Locked(true)).await.unwrap();
            let sig = active.next().await.unwrap().unwrap();
            assert!(sig.body().deserialize::<bool>().unwrap());
            let on: bool = call(&c, ss, "/ScreenSaver", ss, "GetActive", &()).await;
            assert!(on);
            let t: u32 = call(&c, ss, "/ScreenSaver", ss, "GetActiveTime", &()).await;
            assert!(t < 5, "seconds, not milliseconds: {t}");
            events.send(Event::Locked(false)).await.unwrap();
            let sig = active.next().await.unwrap().unwrap();
            assert!(!sig.body().deserialize::<bool>().unwrap());

            let set: bool = call(&c, ss, "/ScreenSaver", ss, "SetActive", &(true,)).await;
            assert!(set);
            assert!(matches!(rig.msgs.recv_timeout(WAIT), Ok(Msg::Lock)));
            let () = call(&c, ss, "/ScreenSaver", ss, "SimulateUserActivity", &()).await;
            assert!(matches!(rig.msgs.recv_timeout(WAIT), Ok(Msg::Activity)));
        });
    }

    #[test]
    fn a_name_already_owned_is_queued_for_and_taken_over() {
        let bus = PrivateBus::start(&scratch()).unwrap();
        let leftover = async_io::block_on(async {
            let c = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            // As powerdevil or kscreenlocker (QDBus) ask: no queue, no replacement.
            c.request_name_with_flags(
                "org.freedesktop.ScreenSaver",
                RequestNameFlags::DoNotQueue.into(),
            )
            .await
            .unwrap();
            c
        });
        let left = leftover.unique_name().unwrap().to_string();
        let rig = Rig::serve(bus, Vec::new());
        let c = rig.client();
        async_io::block_on(async {
            let service = owned(&c, "org.freedesktop.PowerManagement", None).await;
            assert_eq!(
                owner(&c, "org.freedesktop.ScreenSaver").await.as_deref(),
                Some(left.as_str())
            );
            let d = DBusProxy::new(&c).await.unwrap();
            let queued = d
                .list_queued_owners("org.freedesktop.ScreenSaver".try_into().unwrap())
                .await
                .unwrap();
            assert!(queued.iter().any(|q| q.as_str() == service), "{queued:?}");
            leftover.close().await.unwrap();
            assert_eq!(
                owned(&c, "org.freedesktop.ScreenSaver", Some(&left)).await,
                service
            );
            let ss = "org.freedesktop.ScreenSaver";
            let cookie: u32 = call(&c, ss, "/ScreenSaver", ss, "Inhibit", &("vlc", "Video")).await;
            assert_ne!(cookie, 0);
            assert!(rig.policies().lock_hold);
            // Nor does the name go to a later client asking to replace it.
            let thief = rig.client();
            let r = thief.request_name_with_flags(ss, Default::default()).await;
            assert!(
                matches!(
                    r,
                    Err(zbus::Error::NameTaken) | Ok(RequestNameReply::Exists)
                ),
                "{r:?}"
            );
            assert_eq!(owner(&c, ss).await.as_deref(), Some(service.as_str()));
        });
    }

    #[test]
    fn the_names_go_with_the_compositor() {
        let mut rig = Rig::start(Vec::new());
        let c = rig.client();
        async_io::block_on(async {
            owned(&c, "org.freedesktop.ScreenSaver", None).await;
            rig.events.take();
            let end = Instant::now() + WAIT;
            while owner(&c, "org.freedesktop.ScreenSaver").await.is_some() {
                assert!(Instant::now() < end, "still owned");
                async_io::Timer::after(Duration::from_millis(20)).await;
            }
        });
    }

    fn inhibitor(what: &str, who: &str, mode: &str, pid: u32) -> Inhibitor {
        (
            what.into(),
            who.into(),
            "why".into(),
            mode.into(),
            1000,
            pid,
        )
    }

    #[test]
    fn logind_blocks_for_idle_or_sleep_are_mirrored() {
        assert_eq!(logind_types("idle"), SCREEN);
        assert_eq!(logind_types("sleep:idle"), SCREEN | SLEEP);
        assert_eq!(logind_types("handle-lid-switch:shutdown"), 0);
        let listed = vec![
            inhibitor("idle", "mpv", "block", 10),
            inhibitor("sleep", "backup", "block-weak", 11),
            inhibitor("sleep", "NetworkManager", "delay", 12),
            inhibitor("handle-power-key", "caelum-comp", "block", 13),
            inhibitor("idle", "us", "block", 99),
        ];
        let mut held = HashMap::new();
        let (new, gone) = logind_diff(&held, &listed, 99);
        assert_eq!(
            new.iter().map(|i| i.1.as_str()).collect::<Vec<_>>(),
            ["mpv", "backup"],
            "blocking ones for idle or sleep, not our own"
        );
        assert!(gone.is_empty());
        for (c, i) in new.into_iter().enumerate() {
            held.insert(i, c as u32);
        }
        let (new, gone) = logind_diff(&held, &listed, 99);
        assert!(
            new.is_empty() && gone.is_empty(),
            "a second look changes nothing"
        );
        let (new, gone) = logind_diff(&held, &listed[1..], 99);
        assert!(new.is_empty());
        assert_eq!(gone, vec![listed[0].clone()], "mpv's ended");
    }

    /// logind's Manager as far as the mirror uses it.
    struct FakeLogind {
        list: Vec<Inhibitor>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        fn list_inhibitors(&self) -> Vec<Inhibitor> {
            self.list.clone()
        }

        #[zbus(property)]
        fn block_inhibited(&self) -> String {
            let mut w: Vec<&str> = self
                .list
                .iter()
                .filter(|i| i.3.starts_with("block"))
                .map(|i| i.0.as_str())
                .collect();
            w.sort();
            w.join(":")
        }
    }

    #[test]
    fn logind_inhibitors_hold_the_stages_until_logind_drops_them() {
        let system = PrivateBus::start(&scratch()).unwrap();
        let fake = async_io::block_on(async {
            zbus::connection::Builder::address(system.address.as_str())
                .unwrap()
                .serve_at(
                    LOGIN1_PATH,
                    FakeLogind {
                        list: vec![inhibitor("idle", "mpv", "block", 1)],
                    },
                )
                .unwrap()
                .name(LOGIN1)
                .unwrap()
                .build()
                .await
                .unwrap()
        });
        let bus = PrivateBus::start(&scratch()).unwrap();
        let rig = Rig::serve_with(bus, Vec::new(), Some(system.address.clone()));
        let s = rig.policies();
        assert!(
            s.screen && s.sleep && s.lock_hold,
            "an idle block holds the screens, sleep and the lock after the grace: {s:?}"
        );
        let c = rig.client();
        async_io::block_on(async {
            let active = agent_list(&c, "ActiveInhibitions").await;
            assert_eq!(active.len(), 1);
            assert_eq!(
                (active[0].0.as_str(), active[0].1.as_str()),
                ("idle", "mpv")
            );

            // mpv quits: logind drops it and announces BlockInhibited.
            let iface = fake
                .object_server()
                .interface::<_, FakeLogind>(LOGIN1_PATH)
                .await
                .unwrap();
            iface.get_mut().await.list.clear();
            iface
                .get()
                .await
                .block_inhibited_changed(iface.signal_emitter())
                .await
                .unwrap();
        });
        let s = rig.policies();
        assert_eq!(s, Summary::default(), "released with logind's: {s:?}");
        drop(fake);
    }
}
