//! The shell's D-Bus: one session and one system connection for the whole
//! shell, both driven by one thread together with every widget's bus tasks.
//!
//! Widgets never block the UI thread on the bus. They hand a future to
//! [`spawn`] or [`run`] and get its result back as one of their own
//! messages; signals arrive the same way through [`subscribe`] and
//! [`watch_name`]; interfaces are served with [`serve`] and
//! [`request_name`] from inside a bus task.
//!
//! ```no_run
//! use caelum_shell::bus::{self, Bus};
//! # struct Reply(Option<String>);
//! # fn f(proxy: caelum_shell::WidgetProxy) {
//! // A method call whose answer arrives in the widget's `update` as `Reply`.
//! let p = proxy.clone();
//! bus::run(
//!     async move {
//!         let c = bus::connection(Bus::Session).await.ok()?;
//!         let m = c
//!             .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus",
//!                          Some("org.freedesktop.DBus"), "GetId", &())
//!             .await
//!             .ok()?;
//!         m.body().deserialize::<String>().ok()
//!     },
//!     move |id| p.send(Reply(id)),
//! )
//! .detach();
//! // Every owner change of a name, starting with the current owner.
//! let watch = bus::watch_name(Bus::Session, "org.fcitx.Fcitx5", move |owner| proxy.send(owner));
//! // Keep `watch` in the widget: dropping it stops the subscription.
//! # drop(watch);
//! # }
//! ```
//!
//! Cost model: one thread, blocked in
//! `epoll` while nothing arrives, so an idle shell has no bus wakeups. zbus
//! is built without its own executor thread: this thread ticks both
//! connections' executors and runs the widgets' tasks, so a message costs
//! one wakeup here and one on the UI thread when a widget wants it.

use async_executor::Executor;
use futures_lite::StreamExt;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Type as MessageType;
use zbus::names::BusName;
use zbus::object_server::Interface;
use zbus::{Connection, MatchRule, Message, MessageStream};

pub use async_executor::Task;
pub use zbus;

/// Which message bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bus {
    Session,
    System,
}

impl Bus {
    fn index(self) -> usize {
        match self {
            Bus::Session => 0,
            Bus::System => 1,
        }
    }
}

struct Runtime {
    exec: Arc<Executor<'static>>,
    /// One connection per bus, made by the first task that asks.
    conns: [async_lock::Mutex<Option<Connection>>; 2],
}

/// Addresses set by [`set_address`] before the first connection.
static ADDRESSES: Mutex<[Option<String>; 2]> = Mutex::new([None, None]);

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        let exec = Arc::new(Executor::new());
        let driver = exec.clone();
        // `async_io::block_on` makes this thread the reactor too, so the
        // sockets are polled here and nowhere else while it runs.
        crate::thread::Builder::new()
            .name("caelum-bus".into())
            .spawn(move || async_io::block_on(driver.run(std::future::pending::<()>())))
            .expect("caelum-shell: cannot start the D-Bus thread");
        Runtime {
            exec,
            conns: [async_lock::Mutex::new(None), async_lock::Mutex::new(None)],
        }
    })
}

/// Use `address` for `bus` instead of the environment's
/// (`DBUS_SESSION_BUS_ADDRESS`, the system bus socket). Takes effect for the
/// first connection only; tests call it before anything touches the bus.
pub fn set_address(bus: Bus, address: impl Into<String>) {
    let mut a = ADDRESSES.lock().unwrap_or_else(|e| e.into_inner());
    a[bus.index()] = Some(address.into());
}

/// Runs `fut` on the bus thread. Dropping the task cancels it; call
/// [`Task::detach`] to let it finish on its own.
pub fn spawn<T: Send + 'static>(fut: impl Future<Output = T> + Send + 'static) -> Task<T> {
    runtime().exec.spawn(fut)
}

/// Runs `fut` on the bus thread and hands its output to `deliver`, usually
/// `move |m| proxy.send(m)` with a widget's [`crate::WidgetProxy`].
pub fn run<T: Send + 'static>(
    fut: impl Future<Output = T> + Send + 'static,
    deliver: impl FnOnce(T) + Send + 'static,
) -> Task<()> {
    spawn(async move { deliver(fut.await) })
}

/// The shell's connection to `bus`, made on first use. Call it from a bus
/// task ([`spawn`], [`run`]).
pub async fn connection(bus: Bus) -> zbus::Result<Connection> {
    let rt = runtime();
    let mut slot = rt.conns[bus.index()].lock().await;
    if let Some(c) = slot.as_ref() {
        return Ok(c.clone());
    }
    let address = ADDRESSES.lock().unwrap_or_else(|e| e.into_inner())[bus.index()].clone();
    let builder = match (address, bus) {
        (Some(a), _) => zbus::connection::Builder::address(a.as_str())?,
        // Unit tests never reach the desktop's own buses, whichever test
        // runs first: one that needs a bus sets a private one's address
        // (the tray items' tests share `volume::services::private_bus`).
        (None, _) if cfg!(test) => {
            return Err(zbus::Error::Failure(
                "unit tests use a private bus: call bus::set_address first".into(),
            ));
        }
        (None, Bus::Session) => zbus::connection::Builder::session()?,
        (None, Bus::System) => zbus::connection::Builder::system()?,
    };
    let conn = builder.internal_executor(false).build().await?;
    // zbus's own tasks (the socket reader, the object server) run here.
    let driver = conn.clone();
    rt.exec
        .spawn(async move {
            loop {
                driver.executor().tick().await;
            }
        })
        .detach();
    answer_calls(&conn).await;
    *slot = Some(conn.clone());
    Ok(conn)
}

/// Starts `conn`'s object server and waits until it answers a call: a
/// `Peer.Ping` to its own unique name.
///
/// zbus subscribes the object server to incoming calls from a task of its
/// own, spawned on first use and run here only when this thread ticks it;
/// a call that arrives before that subscription is dropped without an
/// answer. Without this wait, a name requested after the first [`serve`]
/// could be owned before the subscription, and its first caller would wait
/// for nothing: under load the first `requestView` from Dolphin went
/// unanswered. Every name is requested
/// through a connection handed out after this returns, so no call to a
/// name of the shell is lost this way.
async fn answer_calls(conn: &Connection) {
    let _ = conn.object_server();
    let Some(me) = conn.unique_name().map(|n| n.to_owned()) else {
        return;
    };
    // A ping lost to the race is sent again; any answer (an error too) is
    // from the object server or the bus, and either way final.
    let mut wait = std::time::Duration::from_millis(100);
    for _ in 0..7 {
        let ping = conn.call_method(
            Some(me.clone()),
            "/",
            Some("org.freedesktop.DBus.Peer"),
            "Ping",
            &(),
        );
        let answered = futures_lite::future::or(
            async {
                let _ = ping.await;
                true
            },
            async {
                async_io::Timer::after(wait).await;
                false
            },
        )
        .await;
        if answered {
            return;
        }
        wait *= 2;
    }
    eprintln!("caelum-shell: the bus does not route calls back to the shell yet");
}

/// Every message matching `rule` (usually a signal), mapped by `map` and
/// handed to `deliver`, for as long as the returned task lives. The match
/// is added to the bus and removed again when the task is dropped.
pub fn subscribe<T: Send + 'static>(
    bus: Bus,
    rule: MatchRule<'static>,
    mut map: impl FnMut(&Message) -> Option<T> + Send + 'static,
    deliver: impl Fn(T) + Send + 'static,
) -> Task<()> {
    spawn(async move {
        let Ok(conn) = connection(bus).await else {
            return;
        };
        let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(256)).await else {
            return;
        };
        while let Some(msg) = stream.next().await {
            if let Ok(msg) = msg
                && let Some(t) = map(&msg)
            {
                deliver(t);
            }
        }
    })
}

/// A match rule for signal `member` of `interface`, from any sender on any
/// path (narrow it further with the builder before `build`).
pub fn signal_rule(interface: &'static str, member: &'static str) -> MatchRule<'static> {
    MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(interface)
        .and_then(|b| b.member(member))
        .map(|b| b.build())
        .expect("valid interface and member names")
}

/// The owner (a unique name) of `name` now, then after every change:
/// `deliver(Some(":1.42"))`, or `deliver(None)` when nobody owns it.
pub fn watch_name(
    bus: Bus,
    name: &str,
    deliver: impl Fn(Option<String>) + Send + 'static,
) -> Task<()> {
    let name = name.to_owned();
    spawn(async move {
        let Ok(conn) = connection(bus).await else {
            deliver(None);
            return;
        };
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, name.clone()))
            .map(|b| b.build().to_owned());
        let Ok(rule) = rule else { return };
        // Subscribe before asking, so no change falls between the two.
        let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(64)).await else {
            return;
        };
        let owner = name_owner(&conn, &name).await;
        deliver(owner);
        while let Some(msg) = stream.next().await {
            if let Ok(msg) = msg
                && let Ok((_, _, new)) = msg.body().deserialize::<(String, String, String)>()
            {
                deliver((!new.is_empty()).then_some(new));
            }
        }
    })
}

/// The unique name owning `name`, if any.
pub async fn name_owner(conn: &Connection, name: &str) -> Option<String> {
    let dbus = DBusProxy::new(conn).await.ok()?;
    let name = BusName::try_from(name).ok()?;
    dbus.get_name_owner(name).await.ok().map(|o| o.to_string())
}

/// Serves `iface` at `path` on `bus`, replacing an interface of the same
/// type already there (a widget rebuilt in the same process).
pub async fn serve<I: Interface>(bus: Bus, path: &str, iface: I) -> zbus::Result<()> {
    let conn = connection(bus).await?;
    let server = conn.object_server();
    let _ = server.remove::<I, _>(path).await;
    server.at(path, iface).await.map(drop)
}

/// Asks for a well-known name. Shell services queue for their name (no
/// `DoNotQueue`) and take it over from an owner that allows replacement,
/// so they get it as soon as it is free; the reply says whether they own
/// it now (`PrimaryOwner`) or wait (`InQueue`).
pub async fn request_name(bus: Bus, name: &str) -> zbus::Result<RequestNameReply> {
    if !may_own_names(bus) {
        return Err(zbus::Error::Failure(format!(
            "not a Caelum session: leaving {name} to its owner (set CAELUM_OWN_NAMES=1 to override)"
        )));
    }
    let conn = connection(bus).await?;
    let dbus = DBusProxy::new(&conn).await?;
    let name = zbus::names::WellKnownName::try_from(name)?;
    let flags = RequestNameFlags::ReplaceExisting.into();
    Ok(dbus.request_name(name, flags).await?)
}

/// Whether the shell may take well-known names (`org.freedesktop.Notifications`,
/// `org.kde.StatusNotifierWatcher`) on `bus`: in a Caelum session
/// (`XDG_CURRENT_DESKTOP` names Caelum), on a bus set with [`set_address`]
/// (tests), or with `CAELUM_OWN_NAMES=1`. Anywhere else, such as a test
/// run or a nested shell inside the user's Plasma session, those names
/// belong to Plasma and the shell must not queue for or take them.
pub fn may_own_names(bus: Bus) -> bool {
    let explicit = ADDRESSES.lock().unwrap_or_else(|e| e.into_inner())[bus.index()].is_some();
    let caelum = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|n| n.eq_ignore_ascii_case("caelum")));
    let forced = std::env::var("CAELUM_OWN_NAMES").is_ok_and(|v| v == "1");
    explicit || caelum || forced
}

/// Emits a signal from the UI thread (fire and forget).
pub fn emit<B>(bus: Bus, path: &'static str, interface: &'static str, member: &'static str, body: B)
where
    B: serde::Serialize + zbus::zvariant::DynamicType + Send + Sync + 'static,
{
    spawn(async move {
        if let Ok(conn) = connection(bus).await {
            let _ = conn
                .emit_signal(None::<BusName>, path, interface, member, &body)
                .await;
        }
    })
    .detach();
}

/// Calls `method` and ignores the reply (fire and forget), for actions
/// such as "activate this item" where only the effect matters.
pub fn call_noreply<B>(
    bus: Bus,
    dest: String,
    path: String,
    interface: &'static str,
    method: &'static str,
    body: B,
) where
    B: serde::Serialize + zbus::zvariant::DynamicType + Send + Sync + 'static,
{
    spawn(async move {
        if let Ok(conn) = connection(bus).await {
            let _ = conn
                .call_method(
                    Some(dest.as_str()),
                    path.as_str(),
                    Some(interface),
                    method,
                    &body,
                )
                .await;
        }
    })
    .detach();
}
