use super::*;
use crate::widgets::system_tray::volume::services::host::{Host, act, shot};
use crate::widgets::system_tray::volume::services::private_bus::{connect, wait_for};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

type Calls = Arc<Mutex<Vec<String>>>;

/// A small kdeconnectd (Qt names: camelCase members and properties) and
/// the desktop portal's file chooser.
mod fake {
    use super::*;

    pub struct Daemon {
        pub ids: Vec<String>,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.daemon")]
    impl Daemon {
        #[zbus(name = "devices")]
        fn devices(&self, _only_reachable: bool, _only_paired: bool) -> Vec<String> {
            self.ids.clone()
        }
        #[zbus(signal, name = "deviceAdded")]
        pub async fn device_added(e: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;
    }

    pub struct Device {
        pub name: &'static str,
        pub reachable: bool,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.device")]
    impl Device {
        #[zbus(property, name = "name")]
        fn name(&self) -> String {
            self.name.into()
        }
        #[zbus(property, name = "type")]
        fn kind(&self) -> String {
            "smartphone".into()
        }
        #[zbus(property, name = "iconName")]
        fn icon_name(&self) -> String {
            "smartphone-symbolic".into()
        }
        #[zbus(property, name = "isReachable")]
        fn is_reachable(&self) -> bool {
            self.reachable
        }
        #[zbus(property, name = "isPaired")]
        fn is_paired(&self) -> bool {
            true
        }
        #[zbus(name = "loadedPlugins")]
        fn loaded_plugins(&self) -> Vec<String> {
            [
                "kdeconnect_battery",
                "kdeconnect_clipboard",
                "kdeconnect_ping",
                "kdeconnect_findmyphone",
                "kdeconnect_share",
            ]
            .map(String::from)
            .to_vec()
        }
        #[zbus(signal, name = "reachableChanged")]
        pub async fn reachable_changed(e: &SignalEmitter<'_>, reachable: bool) -> zbus::Result<()>;
    }

    pub struct Battery;

    #[zbus::interface(name = "org.kde.kdeconnect.device.battery")]
    impl Battery {
        #[zbus(property, name = "charge")]
        fn charge(&self) -> i32 {
            55
        }
        #[zbus(property, name = "isCharging")]
        fn is_charging(&self) -> bool {
            false
        }
        #[zbus(property, name = "hasBattery")]
        fn has_battery(&self) -> bool {
            true
        }
        #[zbus(signal, name = "refreshed")]
        pub async fn refreshed(
            e: &SignalEmitter<'_>,
            charging: bool,
            charge: i32,
        ) -> zbus::Result<()>;
    }

    pub struct Plugin {
        pub calls: Calls,
        pub id: &'static str,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.device.clipboard")]
    impl Plugin {
        #[zbus(name = "sendClipboard")]
        fn send_clipboard(&self) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("sendClipboard {}", self.id));
        }
        #[zbus(property, name = "isAutoShareDisabled")]
        fn is_auto_share_disabled(&self) -> bool {
            false
        }
        #[zbus(signal, name = "autoShareDisabledChanged")]
        pub async fn auto_share_disabled_changed(
            e: &SignalEmitter<'_>,
            b: bool,
        ) -> zbus::Result<()>;
    }

    pub struct Ping {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.device.ping")]
    impl Ping {
        #[zbus(name = "sendPing")]
        fn send_ping(&self) {
            self.calls.lock().unwrap().push("sendPing".into());
        }
    }

    pub struct Ring {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.device.findmyphone")]
    impl Ring {
        #[zbus(name = "ring")]
        fn ring(&self) {
            self.calls.lock().unwrap().push("ring".into());
        }
    }

    pub struct Share {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.kde.kdeconnect.device.share")]
    impl Share {
        #[zbus(name = "shareUrls")]
        fn share_urls(&self, urls: Vec<String>) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("shareUrls {}", urls.join(" ")));
        }
    }

    /// Answers at once, on the request path the spec derives from the
    /// caller's name and token, with two files.
    pub struct FileChooser {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl FileChooser {
        async fn open_file(
            &self,
            #[zbus(header)] hdr: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            _parent: String,
            title: String,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let token = match options.get("handle_token").map(|v| &**v) {
                Some(Value::Str(s)) => s.to_string(),
                _ => String::new(),
            };
            let sender = hdr.sender().unwrap().to_string();
            let path = format!(
                "/org/freedesktop/portal/desktop/request/{}/{token}",
                sender.trim_start_matches(':').replace('.', "_")
            );
            self.calls.lock().unwrap().push(format!("OpenFile {title}"));
            let results: HashMap<&str, Value> = HashMap::from([(
                "uris",
                Value::from(vec![
                    "file:///home/test/a.jpg".to_owned(),
                    "file:///home/test/b%20c.pdf".to_owned(),
                ]),
            )]);
            conn.emit_signal(
                Some(sender.as_str()),
                path.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(0u32, results),
            )
            .await
            .unwrap();
            OwnedObjectPath::try_from(path).unwrap()
        }
    }
}

fn wait_call(calls: &Calls, want: &str) {
    let end = Instant::now() + Duration::from_secs(5);
    while !calls.lock().unwrap().iter().any(|c| c == want) {
        assert!(
            Instant::now() < end,
            "{want:?} never arrived: {:?}",
            calls.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

const PHONE: &str = "/modules/kdeconnect/devices/phone_1";

#[test]
fn follows_kdeconnectd_on_a_private_bus() {
    let calls: Calls = Arc::default();
    let conn = connect();
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.at(
            kdc::DAEMON_PATH,
            fake::Daemon {
                ids: vec!["phone_1".into()],
            },
        )
        .await
        .unwrap();
        s.at(
            PHONE,
            fake::Device {
                name: "Phone",
                reachable: false,
            },
        )
        .await
        .unwrap();
        s.at(format!("{PHONE}/battery"), fake::Battery)
            .await
            .unwrap();
        s.at(
            format!("{PHONE}/clipboard"),
            fake::Plugin {
                calls: calls.clone(),
                id: "phone_1",
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{PHONE}/ping"),
            fake::Ping {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{PHONE}/findmyphone"),
            fake::Ring {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{PHONE}/share"),
            fake::Share {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        s.at(
            "/org/freedesktop/portal/desktop",
            fake::FileChooser {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        conn.request_name("org.freedesktop.portal.Desktop")
            .await
            .unwrap();
        conn.request_name(kdc::KDC).await.unwrap();
    });

    let (mut h, w) = Host::new(KdeConnect::default()).headless();
    act(&mut h, |i, cx| i.init(cx));
    wait_for(&mut h, |a| {
        a.item.model.running && a.item.model.devices.len() == 1
    });
    {
        let item = &h.app().item;
        let d = &item.model.devices[0];
        assert_eq!((d.name.as_str(), d.reachable), ("Phone", false));
        assert_eq!(d.battery, Some((55, false)));
        assert_eq!(d.clipboard_auto, Some(true));
        assert_eq!(item.status(), Status::Passive);
    }

    // The phone comes into reach, charges, and stops sharing the clipboard
    // automatically.
    crate::test_support::bounded(async {
        let s = conn.object_server();
        let dev = s.interface::<_, fake::Device>(PHONE).await.unwrap();
        dev.get_mut().await.reachable = true;
        fake::Device::reachable_changed(dev.signal_emitter(), true)
            .await
            .unwrap();
        let bat = s
            .interface::<_, fake::Battery>(format!("{PHONE}/battery"))
            .await
            .unwrap();
        fake::Battery::refreshed(bat.signal_emitter(), true, 80)
            .await
            .unwrap();
        let clip = s
            .interface::<_, fake::Plugin>(format!("{PHONE}/clipboard"))
            .await
            .unwrap();
        fake::Plugin::auto_share_disabled_changed(clip.signal_emitter(), true)
            .await
            .unwrap();
    });
    wait_for(&mut h, |a| {
        let d = &a.item.model.devices[0];
        d.reachable && d.battery == Some((80, true)) && d.clipboard_auto == Some(false)
    });
    assert_eq!(h.app().item.status(), Status::Active);

    for msg in [
        KdcMsg::Ping("phone_1".into()),
        KdcMsg::Ring("phone_1".into()),
        KdcMsg::SendClipboard("phone_1".into()),
        KdcMsg::SendFiles("phone_1".into()),
    ] {
        act(&mut h, move |i, cx| i.update(&msg, cx));
    }
    wait_call(&calls, "sendPing");
    wait_call(&calls, "ring");
    wait_call(&calls, "sendClipboard phone_1");
    wait_call(&calls, "OpenFile Send to Phone");
    wait_call(
        &calls,
        "shareUrls file:///home/test/a.jpg file:///home/test/b%20c.pdf",
    );
    wait_for(&mut h, |a| {
        a.item.note.as_deref() == Some("Sending 2 files")
    });
    shot(&mut h, w, "kdeconnect-popup.png");

    // The daemon goes away.
    crate::test_support::bounded(async {
        conn.release_name(kdc::KDC).await.unwrap();
    });
    wait_for(&mut h, |a| !a.item.model.running);
    assert_eq!(h.app().item.status(), Status::Passive);
}

#[test]
fn battery_icons_follow_breeze_names() {
    assert_eq!(battery_icon(55, false), "battery-050");
    assert_eq!(battery_icon(100, true), "battery-100-charging");
    assert_eq!(battery_icon(-1, false), "battery-000");
    assert_eq!(battery_icon(7, true), "battery-000-charging");
}

/// The real kdeconnectd on the session bus, read-only: what the item would show, and how many
/// signals reach the shell in ten idle seconds. Run alone:
/// `cargo test -p caelum-shell --lib kdeconnect::tests::live -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_read_only() {
    crate::widgets::system_tray::volume::services::private_bus::real_buses();
    use std::sync::atomic::Ordering;
    let (tx, rx) = std::sync::mpsc::channel();
    let _task = kdc::watch(move |s| tx.send(s).unwrap());
    let model = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    println!("{model:#?}");
    assert!(model.running);
    let before = kdc::HANDLED.load(Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_secs(10));
    let handled = kdc::HANDLED.load(Ordering::Relaxed) - before;
    let delivered = rx.try_iter().count();
    println!("in 10 s: {handled} signals handled, {delivered} models delivered");
}
