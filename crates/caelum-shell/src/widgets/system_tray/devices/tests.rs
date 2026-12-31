use super::*;
use crate::widgets::system_tray::volume::services::host::{Host, act, shot};
use crate::widgets::system_tray::volume::services::private_bus::{connect, wait_for};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

type Calls = Arc<Mutex<Vec<String>>>;

fn op(s: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(s).unwrap()
}

/// A small UDisks2 (under zbus's own ObjectManager, which sends
/// `InterfacesAdded` for objects added later) and a notification server.
mod fake {
    use super::*;

    pub struct Drive {
        pub model: &'static str,
        pub calls: Calls,
        pub removable: bool,
    }

    #[zbus::interface(name = "org.freedesktop.UDisks2.Drive")]
    impl Drive {
        fn eject(&self, _options: HashMap<String, OwnedValue>) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("Eject {}", self.model));
        }
        fn power_off(&self, _options: HashMap<String, OwnedValue>) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("PowerOff {}", self.model));
        }
        #[zbus(property)]
        fn vendor(&self) -> String {
            "Caelum".into()
        }
        #[zbus(property)]
        fn model(&self) -> String {
            self.model.into()
        }
        #[zbus(property)]
        fn removable(&self) -> bool {
            self.removable
        }
        #[zbus(property)]
        fn media_removable(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn ejectable(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn optical(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn media_available(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_power_off(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn connection_bus(&self) -> String {
            if self.removable { "usb" } else { "" }.into()
        }
        #[zbus(property)]
        fn size(&self) -> u64 {
            16_000_000_000
        }
    }

    pub struct Block {
        pub device: &'static str,
        pub drive: &'static str,
        pub label: &'static str,
    }

    #[zbus::interface(name = "org.freedesktop.UDisks2.Block")]
    impl Block {
        #[zbus(property)]
        fn preferred_device(&self) -> Vec<u8> {
            let mut b = self.device.as_bytes().to_vec();
            b.push(0);
            b
        }
        #[zbus(property)]
        fn drive(&self) -> OwnedObjectPath {
            op(self.drive)
        }
        #[zbus(property)]
        fn size(&self) -> u64 {
            15_500_000_000
        }
        #[zbus(property)]
        fn id_type(&self) -> String {
            "vfat".into()
        }
        #[zbus(property)]
        fn id_label(&self) -> String {
            self.label.into()
        }
        #[zbus(property)]
        fn hint_ignore(&self) -> bool {
            false
        }
    }

    pub struct Filesystem {
        pub at: &'static str,
        pub mounted: Option<String>,
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.freedesktop.UDisks2.Filesystem")]
    impl Filesystem {
        async fn mount(
            &mut self,
            _options: HashMap<String, OwnedValue>,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> String {
            let dir = format!("/run/media/test/{}", self.at);
            self.calls
                .lock()
                .unwrap()
                .push(format!("Mount {}", self.at));
            self.mounted = Some(dir.clone());
            let _ = self.mount_points_changed(&emitter).await;
            dir
        }
        async fn unmount(
            &mut self,
            _options: HashMap<String, OwnedValue>,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("Unmount {}", self.at));
            self.mounted = None;
            let _ = self.mount_points_changed(&emitter).await;
        }
        #[zbus(property)]
        fn mount_points(&self) -> Vec<Vec<u8>> {
            self.mounted
                .iter()
                .map(|m| {
                    let mut b = m.as_bytes().to_vec();
                    b.push(0);
                    b
                })
                .collect()
        }
    }

    pub struct Notifications {
        pub calls: Calls,
    }

    /// kded6's `devicenotifications` module.
    pub struct Kded {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.kde.plasma.devicenotifications")]
    impl Kded {
        #[zbus(name = "dismissUsbDeviceAdded")]
        fn dismiss_usb_device_added(&self) {
            self.calls
                .lock()
                .unwrap()
                .push("Dismiss kded's notice".into());
        }
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Notifications {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            _app: String,
            _replaces: u32,
            _icon: String,
            summary: String,
            body: String,
            _actions: Vec<String>,
            _hints: HashMap<String, OwnedValue>,
            _timeout: i32,
        ) -> u32 {
            self.calls
                .lock()
                .unwrap()
                .push(format!("Notify {summary}: {body}"));
            1
        }
    }
}

fn wait_call(calls: &Calls, want: &str) {
    let end = Instant::now() + std::time::Duration::from_secs(5);
    while !calls.lock().unwrap().iter().any(|c| c == want) {
        assert!(
            Instant::now() < end,
            "{want:?} never arrived: {:?}",
            calls.lock().unwrap()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn follows_udisks_on_a_private_bus() {
    use crate::widgets::system_tray::volume::pa::fake as pa;
    let calls: Calls = Arc::default();
    let conn = connect();
    // The safe removal's sound, to a fake sound server.
    let home = crate::sound::testing::Home::new("devices");
    home.write(
        "usr/knotifications6/devicenotifications.notifyrc",
        b"[Event/safelyRemovable]\nAction=Sound\nSound=dialog-information\n",
    );
    let (pc, ps) = pa::pair();
    let pc = std::rc::Rc::new(std::cell::RefCell::new(pc));
    let ps = std::cell::RefCell::new(ps);
    crate::sound::attach(&pc);
    let plays = || {
        pa::pump(&mut pc.borrow_mut(), &mut ps.borrow_mut());
        ps.borrow().count(0, |c| {
            matches!(c, pulseaudio::protocol::Command::PlaySample(_))
        })
    };
    let root = udisks::ROOT;
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.at(root, zbus::fdo::ObjectManager).await.unwrap();
        // An internal disk, never shown.
        s.at(
            format!("{root}/drives/internal"),
            fake::Drive {
                model: "Internal",
                calls: calls.clone(),
                removable: false,
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sda1"),
            fake::Block {
                device: "/dev/sda1",
                drive: "/org/freedesktop/UDisks2/drives/internal",
                label: "System",
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sda1"),
            fake::Filesystem {
                at: "System",
                mounted: Some("/".into()),
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        // A USB stick.
        s.at(
            format!("{root}/drives/stick"),
            fake::Drive {
                model: "Stick",
                calls: calls.clone(),
                removable: true,
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdx1"),
            fake::Block {
                device: "/dev/sdx1",
                drive: "/org/freedesktop/UDisks2/drives/stick",
                label: "STICK",
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdx1"),
            fake::Filesystem {
                at: "STICK",
                mounted: None,
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        s.at(
            "/org/freedesktop/Notifications",
            fake::Notifications {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        conn.request_name("org.freedesktop.Notifications")
            .await
            .unwrap();
        s.at(
            "/modules/devicenotifications",
            fake::Kded {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        conn.request_name("org.kde.kded6").await.unwrap();
        conn.request_name("org.freedesktop.UDisks2").await.unwrap();
    });

    let (mut h, w) = Host::new(Devices {
        no_file_manager: true,
        ..Devices::default()
    })
    .headless();
    act(&mut h, |i, cx| i.init(cx));
    wait_for(&mut h, |a| a.item.model.running && a.item.count() == 1);
    {
        let item = &h.app().item;
        let (b, d) = item.model.volumes().next().unwrap();
        assert_eq!((b.device.as_str(), d.bus.as_str()), ("/dev/sdx1", "usb"));
        assert_eq!(volume_name(b, d), "STICK");
        assert_eq!(item.status(), Status::Active);
    }

    // Mount and see the mount point arrive.
    act(&mut h, |i, cx| i.activate(cx));
    act(&mut h, |i, cx| {
        i.update(
            &DevMsg::Mount {
                block: "/org/freedesktop/UDisks2/block_devices/sdx1".into(),
                open: true,
            },
            cx,
        )
    });
    wait_call(&calls, "Mount STICK");
    wait_for(&mut h, |a| {
        a.item
            .model
            .volumes()
            .any(|(b, _)| b.mounts == ["/run/media/test/STICK"])
    });

    // A second stick is plugged in: shown, and a notification goes out.
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.at(
            format!("{root}/drives/second"),
            fake::Drive {
                model: "Second",
                calls: calls.clone(),
                removable: true,
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdy1"),
            fake::Block {
                device: "/dev/sdy1",
                drive: "/org/freedesktop/UDisks2/drives/second",
                label: "",
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdy1"),
            fake::Filesystem {
                at: "SECOND",
                mounted: None,
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
    });
    wait_for(&mut h, |a| a.item.count() == 2);
    wait_call(
        &calls,
        "Notify Device connected: 14.4 GiB Removable Media is available",
    );
    // kded's "USB Device Detected" for it goes: one notice, as Plasma. The
    // sticks there at the start were no insertions.
    wait_call(&calls, "Dismiss kded's notice");
    let dismissed = |calls: &Calls| {
        let c = calls.lock().unwrap();
        c.iter().filter(|c| *c == "Dismiss kded's notice").count()
    };
    assert_eq!(dismissed(&calls), 1);
    assert_eq!(plays(), 0, "mounting and plugging in are silent");
    shot(&mut h, w, "devices-popup.png");

    // Safe removal: unmount, then power off (a stick has nothing to eject).
    act(&mut h, |i, cx| {
        i.update(
            &DevMsg::Remove("/org/freedesktop/UDisks2/drives/stick".into()),
            cx,
        )
    });
    wait_call(&calls, "Unmount STICK");
    wait_call(&calls, "PowerOff Stick");
    // The device notifier's "can now be safely removed" sound, once.
    wait_for(&mut h, |_| plays() == 1);
    let dialog = home.path("usr/sounds/ocean/stereo/dialog-information.wav");
    assert!(
        ps.borrow()
            .samples
            .contains_key(&crate::sound::testing::key_of("event", &dialog))
    );

    // The stick goes away.
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.remove::<fake::Filesystem, _>(format!("{root}/block_devices/sdx1"))
            .await
            .unwrap();
        s.remove::<fake::Block, _>(format!("{root}/block_devices/sdx1"))
            .await
            .unwrap();
        s.remove::<fake::Drive, _>(format!("{root}/drives/stick"))
            .await
            .unwrap();
    });
    wait_for(&mut h, |a| a.item.count() == 1);

    // With Plasma's "Show popup when new device is plugged in" off, a new
    // stick is shown but announced by nobody but kded, as in Plasma.
    act(&mut h, |i, _| i.options.popup_on_new_device = false);
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.at(
            format!("{root}/drives/third"),
            fake::Drive {
                model: "Third",
                calls: calls.clone(),
                removable: true,
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdz1"),
            fake::Block {
                device: "/dev/sdz1",
                drive: "/org/freedesktop/UDisks2/drives/third",
                label: "THIRD",
            },
        )
        .await
        .unwrap();
        s.at(
            format!("{root}/block_devices/sdz1"),
            fake::Filesystem {
                at: "THIRD",
                mounted: None,
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
    });
    wait_for(&mut h, |a| a.item.count() == 2);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let notices = |calls: &Calls| {
        let c = calls.lock().unwrap();
        c.iter().filter(|c| c.starts_with("Notify ")).count()
    };
    assert_eq!(notices(&calls), 1, "{:?}", calls.lock().unwrap());
    assert_eq!(dismissed(&calls), 1);
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("Internal") || c.contains("System")),
        "the internal disk was never touched"
    );
}

/// The tray's `devices` table, as the importer writes it; Plasma's default
/// without one.
#[test]
fn popup_option_follows_plasma() {
    let off: Options = toml::from_str("popup_on_new_device = false").unwrap();
    assert!(!off.popup_on_new_device);
    let none: Options = toml::from_str("").unwrap();
    assert!(none.popup_on_new_device);
    assert!(Options::default().popup_on_new_device);
}

/// The real UDisks2 on the system bus, read-only: what the item would show, and how many
/// signals reach the shell in ten idle seconds. Run alone:
/// `cargo test -p caelum-shell --lib devices::tests::live -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_read_only() {
    crate::widgets::system_tray::volume::services::private_bus::real_buses();
    use std::sync::atomic::Ordering;
    let (tx, rx) = std::sync::mpsc::channel();
    let _task = udisks::watch(move |s| tx.send(s).unwrap());
    let model = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    println!("{model:#?}");
    assert!(model.running);
    let before = udisks::HANDLED.load(Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_secs(10));
    let handled = udisks::HANDLED.load(Ordering::Relaxed) - before;
    let delivered = rx.try_iter().count();
    println!("in 10 s: {handled} signals handled, {delivered} models delivered");
}
