//! Weather notices reach `org.freedesktop.Notifications` (a stand-in
//! server on a private bus): replacing per kind, persistent alerts with
//! Dismiss and Postpone, and the buttons coming back.

mod support;

use caelum_shell::bus::{self, Bus};
use caelum_shell::weather::notify::{Kind, Notice};
use caelum_shell::weather::sender::Sender;
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

/// One `Notify` call as the server saw it.
#[derive(Debug, Clone)]
struct Call {
    app: String,
    replaces: u32,
    icon: String,
    summary: String,
    actions: Vec<String>,
    urgency: Option<u8>,
    timeout: i32,
}

struct Server {
    calls: Arc<Mutex<Vec<Call>>>,
    next: u32,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        app: String,
        replaces: u32,
        icon: String,
        summary: String,
        _body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        timeout: i32,
    ) -> u32 {
        let urgency = hints.get("urgency").and_then(|v| u8::try_from(v).ok());
        self.calls.lock().unwrap().push(Call {
            app,
            replaces,
            icon,
            summary,
            actions,
            urgency,
            timeout,
        });
        if replaces != 0 {
            return replaces;
        }
        self.next += 1;
        self.next
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;
}

fn notice(kind: Kind, title: &str, persistent: bool) -> Notice {
    Notice {
        kind,
        title: title.into(),
        body: "body".into(),
        icon: "weather-clear".into(),
        urgency: if persistent { 2 } else { 1 },
        persistent,
        fingerprint: persistent.then(|| "storm|foss|a|b".to_owned()),
    }
}

#[test]
fn notices_replace_per_kind_and_alert_buttons_come_back() {
    let daemon = support::PrivateBus::start("weather");
    bus::set_address(Bus::Session, daemon.address.clone());
    let wait = Duration::from_secs(5);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let server = Server {
        calls: calls.clone(),
        next: 0,
    };
    bus::run(
        async move {
            bus::serve(Bus::Session, "/org/freedesktop/Notifications", server).await?;
            bus::request_name(Bus::Session, "org.freedesktop.Notifications").await
        },
        move |r| tx.send(r.is_ok()).unwrap(),
    )
    .detach();
    assert!(rx.recv_timeout(wait).unwrap());

    let mut sender = Sender::default();
    let (tx, pressed) = mpsc::channel();
    let tx = Mutex::new(tx);
    sender.send(&notice(Kind::Today, "Detroit - Today", false), |_, _| {});
    sender.send(&notice(Kind::Uv, "UV index", false), |_, _| {});
    sender.send(&notice(Kind::Today, "Detroit - Today", false), |_, _| {});
    sender.send(
        &notice(Kind::Alert, "Detroit, Wayne", true),
        move |id, key| tx.lock().unwrap().send((id, key)).unwrap(),
    );
    let c = calls.lock().unwrap().clone();
    assert_eq!(c.len(), 4);
    assert_eq!(c[0].app, "Weather");
    assert_eq!((c[0].replaces, c[1].replaces, c[2].replaces), (0, 0, 1));
    assert_eq!((c[0].urgency, c[0].timeout), (Some(1), -1));
    assert!(c[0].actions.is_empty());
    assert_eq!(c[0].icon, "weather-clear");
    assert_eq!(c[3].summary, "Detroit, Wayne");
    assert_eq!(c[3].actions, ["dismiss", "Dismiss", "postpone", "Postpone"]);
    assert_eq!((c[3].urgency, c[3].timeout), (Some(2), 0));
    let alert_id = 3;
    assert_eq!(sender.alert_for(alert_id), Some("storm|foss|a|b"));
    assert_eq!(sender.alert_for(1), None);

    // The server reports a button press; the sender's subscription hears it.
    // (The subscription is added on the bus thread; give it a moment.)
    std::thread::sleep(Duration::from_millis(200));
    bus::run(
        async move {
            let c = bus::connection(Bus::Session).await?;
            c.emit_signal(
                None::<&str>,
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "ActionInvoked",
                &(alert_id, "postpone"),
            )
            .await
        },
        |_| {},
    )
    .detach();
    assert_eq!(
        pressed.recv_timeout(wait).unwrap(),
        (alert_id, "postpone".to_owned())
    );
}
