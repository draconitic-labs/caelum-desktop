//! `bus`: the shared connection, method calls, served interfaces, signals
//! and name watching, against a private bus daemon.

mod support;

use caelum_shell::bus::{self, Bus};
use std::sync::mpsc;
use std::time::Duration;
use zbus::object_server::SignalEmitter;

struct Echo;

#[zbus::interface(name = "org.caelum.Test.Echo")]
impl Echo {
    fn echo(&self, s: String) -> String {
        format!("echo {s}")
    }
    #[zbus(signal)]
    async fn ping(emitter: &SignalEmitter<'_>, n: u32) -> zbus::Result<()>;
}

/// Run by `a_killed_test_leaves_no_bus` only.
#[test]
fn bus_victim() {
    if let Some(how) = caelum_sysui::testbus::victim() {
        let daemon = support::PrivateBus::start("victim");
        caelum_sysui::testbus::victim_ready(&how, &[daemon.dir()]);
    }
}

/// The integration tests' bus ends with its test however the test ends: a
/// panic, or the test binary killed outright.
#[test]
fn a_killed_test_leaves_no_bus() {
    for how in ["panic", "kill"] {
        let left =
            caelum_sysui::testbus::left_after_killing(concat!(module_path!(), "::bus_victim"), how);
        assert!(left.is_empty(), "{how}: left {left:?}");
    }
}

#[test]
fn calls_signals_and_names_on_one_bus_thread() {
    let daemon = support::PrivateBus::start("bus");
    bus::set_address(Bus::Session, daemon.address.clone());
    let wait = Duration::from_secs(5);

    // The connection answers calls from the moment it is handed out, before
    // anything is served on it: zbus's object server subscribes to calls
    // from a task of its own, and a call arriving before that is dropped
    // unanswered.
    // This is the first use of the connection in this process.
    let (tx, rx) = mpsc::channel();
    bus::run(
        async {
            let c = bus::connection(Bus::Session).await.ok()?;
            c.unique_name().map(|n| n.to_string())
        },
        move |n| tx.send(n).unwrap(),
    )
    .detach();
    let me = rx.recv_timeout(wait).unwrap().expect("a unique name");
    let client = support::bounded(async {
        zbus::connection::Builder::address(daemon.address.as_str())?
            .build()
            .await
    })
    .unwrap();
    let pinged = support::bounded(futures_lite::future::or(
        async {
            client
                .call_method(
                    Some(me.as_str()),
                    "/",
                    Some("org.freedesktop.DBus.Peer"),
                    "Ping",
                    &(),
                )
                .await
                .is_ok()
        },
        async {
            async_io::Timer::after(Duration::from_secs(2)).await;
            false
        },
    ));
    assert!(pinged, "the shell's connection answers its first call");

    // Serve and own a name.
    let (tx, rx) = mpsc::channel();
    bus::run(
        async {
            bus::serve(Bus::Session, "/echo", Echo).await?;
            bus::request_name(Bus::Session, "org.caelum.Test").await
        },
        move |r| tx.send(r.map(|r| format!("{r:?}"))).unwrap(),
    )
    .detach();
    assert_eq!(rx.recv_timeout(wait).unwrap().unwrap(), "PrimaryOwner");

    // Watch the name: its current owner arrives first.
    let (tx, owners) = mpsc::channel();
    let watch = bus::watch_name(Bus::Session, "org.caelum.Test", move |o| {
        tx.send(o).unwrap()
    });
    assert!(
        owners
            .recv_timeout(wait)
            .unwrap()
            .is_some_and(|o| o.starts_with(':'))
    );

    // Call it.
    let (tx, rx) = mpsc::channel();
    bus::run(
        async {
            let c = bus::connection(Bus::Session).await?;
            let m = c
                .call_method(
                    Some("org.caelum.Test"),
                    "/echo",
                    Some("org.caelum.Test.Echo"),
                    "Echo",
                    &("hi",),
                )
                .await?;
            m.body().deserialize::<String>()
        },
        move |r| tx.send(r).unwrap(),
    )
    .detach();
    assert_eq!(rx.recv_timeout(wait).unwrap().unwrap(), "echo hi");

    // A signal arrives through a subscription.
    let (tx, pings) = mpsc::channel();
    let sub = bus::subscribe(
        Bus::Session,
        bus::signal_rule("org.caelum.Test.Echo", "Ping"),
        |m| m.body().deserialize::<u32>().ok(),
        move |n| tx.send(n).unwrap(),
    );
    // The match is added asynchronously; emit until the first one lands.
    let mut got = None;
    for _ in 0..50 {
        bus::emit(Bus::Session, "/echo", "org.caelum.Test.Echo", "Ping", 7u32);
        if let Ok(n) = pings.recv_timeout(Duration::from_millis(100)) {
            got = Some(n);
            break;
        }
    }
    assert_eq!(got, Some(7));
    drop(sub);

    // Releasing the name reaches the watcher as `None`.
    let (tx, rx) = mpsc::channel();
    bus::run(
        async {
            let c = bus::connection(Bus::Session).await?;
            zbus::fdo::DBusProxy::new(&c)
                .await?
                .release_name("org.caelum.Test".try_into()?)
                .await
                .map_err(zbus::Error::from)
        },
        move |r| tx.send(r.is_ok()).unwrap(),
    )
    .detach();
    assert!(rx.recv_timeout(wait).unwrap());
    assert_eq!(owners.recv_timeout(wait).unwrap(), None);
    drop(watch);
}
