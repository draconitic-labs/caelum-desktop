use super::*;
use crate::widgets::system_tray::volume::services::host::{Host, act, shot};
use crate::widgets::system_tray::volume::services::private_bus::{connect, wait_for};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

fn op(s: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(s).unwrap()
}

type Calls = Arc<Mutex<Vec<String>>>;

/// A small NetworkManager: a wired device with its connection up, a Wi-Fi
/// device that sees two networks, and two saved connections.
mod fake {
    use super::*;

    pub struct Root {
        pub calls: Calls,
        pub wireless: bool,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl Root {
        fn activate_connection(
            &self,
            connection: OwnedObjectPath,
            device: OwnedObjectPath,
            specific_object: OwnedObjectPath,
        ) -> OwnedObjectPath {
            self.calls.lock().unwrap().push(format!(
                "Activate {} {} {}",
                connection.as_str(),
                device.as_str(),
                specific_object.as_str()
            ));
            op("/org/freedesktop/NetworkManager/ActiveConnection/9")
        }
        fn add_and_activate_connection(
            &self,
            connection: HashMap<String, HashMap<String, OwnedValue>>,
            device: OwnedObjectPath,
            specific_object: OwnedObjectPath,
        ) -> (OwnedObjectPath, OwnedObjectPath) {
            let ssid: Vec<u8> = connection["802-11-wireless"]["ssid"]
                .try_clone()
                .unwrap()
                .try_into()
                .unwrap();
            let secured = connection.contains_key("802-11-wireless-security");
            self.calls.lock().unwrap().push(format!(
                "AddAndActivate {} {} {} secured={secured}",
                String::from_utf8_lossy(&ssid),
                device.as_str(),
                specific_object.as_str()
            ));
            (
                op("/org/freedesktop/NetworkManager/Settings/9"),
                op("/org/freedesktop/NetworkManager/ActiveConnection/9"),
            )
        }
        fn deactivate_connection(&self, active_connection: OwnedObjectPath) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("Deactivate {}", active_connection.as_str()));
        }
        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            vec![
                op("/org/freedesktop/NetworkManager/Devices/1"),
                op("/org/freedesktop/NetworkManager/Devices/2"),
            ]
        }
        #[zbus(property)]
        fn active_connections(&self) -> Vec<OwnedObjectPath> {
            vec![op("/org/freedesktop/NetworkManager/ActiveConnection/1")]
        }
        #[zbus(property)]
        fn primary_connection(&self) -> OwnedObjectPath {
            op("/org/freedesktop/NetworkManager/ActiveConnection/1")
        }
        #[zbus(property)]
        fn networking_enabled(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            self.wireless
        }
        #[zbus(property)]
        fn set_wireless_enabled(&mut self, on: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("WirelessEnabled={on}"));
            self.wireless = on;
        }
        #[zbus(property)]
        fn wireless_hardware_enabled(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn wwan_enabled(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn wwan_hardware_enabled(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn connectivity(&self) -> u32 {
            4
        }
    }

    pub struct Device {
        pub iface: &'static str,
        pub kind: u32,
        pub state: u32,
        pub active: &'static str,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl Device {
        #[zbus(property)]
        fn interface(&self) -> String {
            self.iface.into()
        }
        #[zbus(property)]
        fn device_type(&self) -> u32 {
            self.kind
        }
        #[zbus(property)]
        fn state(&self) -> u32 {
            self.state
        }
        #[zbus(property)]
        fn active_connection(&self) -> OwnedObjectPath {
            op(self.active)
        }
        #[zbus(property)]
        fn managed(&self) -> bool {
            true
        }
    }

    pub struct Wired;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wired")]
    impl Wired {
        #[zbus(property)]
        fn speed(&self) -> u32 {
            1000
        }
    }

    pub struct Statistics {
        pub rx: u64,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Statistics")]
    impl Statistics {
        #[zbus(property)]
        fn rx_bytes(&self) -> u64 {
            self.rx
        }
    }

    pub struct Wireless {
        pub calls: Calls,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
    impl Wireless {
        fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
            vec![
                op("/org/freedesktop/NetworkManager/AccessPoint/1"),
                op("/org/freedesktop/NetworkManager/AccessPoint/2"),
                op("/org/freedesktop/NetworkManager/AccessPoint/3"),
            ]
        }
        fn request_scan(&self, _options: HashMap<String, OwnedValue>) {
            self.calls.lock().unwrap().push("RequestScan".into());
        }
        #[zbus(property)]
        fn bitrate(&self) -> u32 {
            0
        }
        #[zbus(property)]
        fn active_access_point(&self) -> OwnedObjectPath {
            op("/")
        }
        #[zbus(signal)]
        pub async fn access_point_removed(
            emitter: &SignalEmitter<'_>,
            access_point: OwnedObjectPath,
        ) -> zbus::Result<()>;
    }

    pub struct AccessPoint {
        pub ssid: &'static str,
        pub strength: u8,
        pub secure: bool,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
    impl AccessPoint {
        #[zbus(property)]
        fn ssid(&self) -> Vec<u8> {
            self.ssid.as_bytes().to_vec()
        }
        #[zbus(property)]
        fn strength(&self) -> u8 {
            self.strength
        }
        #[zbus(property)]
        fn flags(&self) -> u32 {
            u32::from(self.secure)
        }
        #[zbus(property)]
        fn wpa_flags(&self) -> u32 {
            0
        }
        #[zbus(property)]
        fn rsn_flags(&self) -> u32 {
            if self.secure { 0x188 } else { 0 }
        }
        #[zbus(property)]
        fn frequency(&self) -> u32 {
            5180
        }
    }

    pub struct ActiveConnection;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
    impl ActiveConnection {
        #[zbus(property)]
        fn id(&self) -> String {
            "Wired connection 1".into()
        }
        #[zbus(property)]
        fn uuid(&self) -> String {
            "u-wired".into()
        }
        #[zbus(property, name = "Type")]
        fn kind(&self) -> String {
            "802-3-ethernet".into()
        }
        #[zbus(property)]
        fn state(&self) -> u32 {
            2
        }
        #[zbus(property)]
        fn vpn(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            vec![op("/org/freedesktop/NetworkManager/Devices/1")]
        }
        #[zbus(property)]
        fn connection(&self) -> OwnedObjectPath {
            op("/org/freedesktop/NetworkManager/Settings/1")
        }
        #[zbus(property)]
        fn specific_object(&self) -> OwnedObjectPath {
            op("/")
        }
    }

    pub struct Settings;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
    impl Settings {
        fn list_connections(&self) -> Vec<OwnedObjectPath> {
            vec![
                op("/org/freedesktop/NetworkManager/Settings/1"),
                op("/org/freedesktop/NetworkManager/Settings/2"),
                op("/org/freedesktop/NetworkManager/Settings/3"),
            ]
        }
    }

    pub struct Connection {
        pub id: &'static str,
        pub uuid: &'static str,
        pub kind: &'static str,
        pub ssid: Option<&'static str>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
    impl Connection {
        fn get_settings(&self) -> HashMap<String, HashMap<String, OwnedValue>> {
            let v = |v: Value| OwnedValue::try_from(v).unwrap();
            let mut s = HashMap::from([(
                "connection".to_owned(),
                HashMap::from([
                    ("id".to_owned(), v(Value::from(self.id))),
                    ("uuid".to_owned(), v(Value::from(self.uuid))),
                    ("type".to_owned(), v(Value::from(self.kind))),
                ]),
            )]);
            if let Some(ssid) = self.ssid {
                s.insert(
                    "802-11-wireless".to_owned(),
                    HashMap::from([("ssid".to_owned(), v(Value::from(ssid.as_bytes().to_vec())))]),
                );
            }
            s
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
fn follows_networkmanager_on_a_private_bus() {
    let calls: Calls = Arc::default();
    let conn = connect();
    let base = "/org/freedesktop/NetworkManager";
    crate::test_support::bounded(async {
        let s = conn.object_server();
        s.at(
            base,
            fake::Root {
                calls: calls.clone(),
                wireless: true,
            },
        )
        .await
        .unwrap();
        let dev1 = format!("{base}/Devices/1");
        s.at(
            dev1.as_str(),
            fake::Device {
                iface: "eth-test0",
                kind: 1,
                state: 100,
                active: "/org/freedesktop/NetworkManager/ActiveConnection/1",
            },
        )
        .await
        .unwrap();
        s.at(dev1.as_str(), fake::Wired).await.unwrap();
        s.at(dev1.as_str(), fake::Statistics { rx: 0 })
            .await
            .unwrap();
        let dev2 = format!("{base}/Devices/2");
        s.at(
            dev2.as_str(),
            fake::Device {
                iface: "wlan-test0",
                kind: 2,
                state: 30,
                active: "/",
            },
        )
        .await
        .unwrap();
        s.at(
            dev2.as_str(),
            fake::Wireless {
                calls: calls.clone(),
            },
        )
        .await
        .unwrap();
        for (i, ssid, strength, secure) in [
            (1, "Home", 70, true),
            (2, "Cafe", 45, false),
            (3, "Home", 20, true),
        ] {
            s.at(
                format!("{base}/AccessPoint/{i}"),
                fake::AccessPoint {
                    ssid,
                    strength,
                    secure,
                },
            )
            .await
            .unwrap();
        }
        s.at(format!("{base}/ActiveConnection/1"), fake::ActiveConnection)
            .await
            .unwrap();
        s.at(format!("{base}/Settings"), fake::Settings)
            .await
            .unwrap();
        for (i, id, uuid, kind, ssid) in [
            (1, "Wired connection 1", "u-wired", "802-3-ethernet", None),
            (2, "Home", "u-home", "802-11-wireless", Some("Home")),
            (3, "Office VPN", "u-vpn", "vpn", None),
        ] {
            s.at(
                format!("{base}/Settings/{i}"),
                fake::Connection {
                    id,
                    uuid,
                    kind,
                    ssid,
                },
            )
            .await
            .unwrap();
        }
        conn.request_name("org.freedesktop.NetworkManager")
            .await
            .unwrap();
    });

    let (mut h, w) = Host::new(Network::default()).headless();
    act(&mut h, |i, cx| i.init(cx));
    wait_for(&mut h, |a| {
        a.item.state.running && a.item.state.devices.len() == 2 && a.item.state.active.len() == 1
    });
    assert_eq!(h.app().item.icon_name(), "network-wired-activated");
    let wired = &h.app().item.state.devices[0];
    assert_eq!(
        (wired.iface.as_str(), wired.speed_mbps),
        ("eth-test0", 1000)
    );

    // Device.Statistics never reaches the shell; a manager change does.
    let before = nm::HANDLED.load(Ordering::Relaxed);
    act(&mut h, |i, cx| i.update(&NetMsg::Wireless(false), cx));
    crate::test_support::bounded(async {
        let stats = conn
            .object_server()
            .interface::<_, fake::Statistics>(format!("{base}/Devices/1"))
            .await
            .unwrap();
        stats.get_mut().await.rx = 12345;
        stats
            .get()
            .await
            .rx_bytes_changed(stats.signal_emitter())
            .await
            .unwrap();
    });
    wait_call(&calls, "WirelessEnabled=false");
    wait_for(&mut h, |a| !a.item.state.wireless);
    assert_eq!(
        nm::HANDLED.load(Ordering::Relaxed) - before,
        1,
        "only the manager's PropertiesChanged arrived"
    );
    assert_eq!(h.app().item.icon_name(), "network-wired-activated");
    act(&mut h, |i, cx| i.update(&NetMsg::Wireless(true), cx));
    wait_for(&mut h, |a| a.item.state.wireless);

    // The popup: access points (one per name, strongest) and saved
    // connections, then commands.
    act(&mut h, |i, cx| i.activate(cx));
    wait_for(&mut h, |a| {
        a.item.scan.aps.len() == 3 && a.item.scan.saved.len() == 3
    });
    let names: Vec<String> = networks(&h.app().item.scan.aps, &[])
        .iter()
        .map(|a| a.name())
        .collect();
    assert_eq!(names, ["Home", "Cafe"]);
    shot(&mut h, w, "network-popup.png");

    let home = h.app().item.scan.aps[0].clone();
    act(&mut h, move |i, cx| i.update(&NetMsg::Join(home), cx));
    wait_call(
        &calls,
        "Activate /org/freedesktop/NetworkManager/Settings/2 \
         /org/freedesktop/NetworkManager/Devices/2 /org/freedesktop/NetworkManager/AccessPoint/1",
    );
    let cafe = h.app().item.scan.aps[1].clone();
    act(&mut h, move |i, cx| i.update(&NetMsg::Join(cafe), cx));
    wait_call(
        &calls,
        "AddAndActivate Cafe /org/freedesktop/NetworkManager/Devices/2 \
         /org/freedesktop/NetworkManager/AccessPoint/2 secured=false",
    );
    act(&mut h, |i, cx| {
        i.update(
            &NetMsg::Disconnect("/org/freedesktop/NetworkManager/ActiveConnection/1".into()),
            cx,
        )
    });
    wait_call(
        &calls,
        "Deactivate /org/freedesktop/NetworkManager/ActiveConnection/1",
    );

    // An access point goes away while the popup shows.
    crate::test_support::bounded(async {
        let wl = conn
            .object_server()
            .interface::<_, fake::Wireless>(format!("{base}/Devices/2"))
            .await
            .unwrap();
        fake::Wireless::access_point_removed(
            wl.signal_emitter(),
            op("/org/freedesktop/NetworkManager/AccessPoint/2"),
        )
        .await
        .unwrap();
    });
    wait_for(&mut h, |a| a.item.scan.aps.len() == 2);

    // Closing drops the scan and its rules.
    act(&mut h, |i, _| i.popup_closed());
    assert!(h.app().item.scan.aps.is_empty());
    assert!(!calls.lock().unwrap().iter().any(|c| c == "RequestScan"));
    crate::test_support::bounded(conn.release_name("org.freedesktop.NetworkManager")).unwrap();
    wait_for(&mut h, |a| !a.item.state.running);
    assert_eq!(h.app().item.icon_name(), "network-offline");
}

#[test]
fn icons_follow_plasmas_names() {
    let mut n = Network::default();
    n.state.running = true;
    n.state.wireless = true;
    n.state.wwan = true;
    assert_eq!(n.icon_name(), "network-wireless-disconnected");
    n.state.active.push(Active {
        path: "/a/1".into(),
        kind: "802-11-wireless".into(),
        state: nm::ACTIVATED,
        ..Active::default()
    });
    n.state.ap = Some(Ap {
        strength: 67,
        ..Ap::default()
    });
    assert_eq!(n.icon_name(), "network-wireless-60");
    n.state.connectivity = nm::LIMITED;
    assert_eq!(n.icon_name(), "network-wireless-60-limited");
    n.state.active.push(Active {
        path: "/a/2".into(),
        kind: "wireguard".into(),
        state: nm::ACTIVATED,
        ..Active::default()
    });
    assert_eq!(n.icon_name(), "network-wireless-60-locked");
    n.state.wireless = false;
    n.state.wwan = false;
    assert_eq!(n.icon_name(), "network-flightmode-on");
    assert_eq!(
        [0, 9, 10, 29, 30, 50, 69, 70, 89, 90, 100].map(signal_bucket),
        [0, 0, 20, 20, 40, 60, 60, 80, 80, 100, 100]
    );
}

/// Read-only against the real NetworkManager: the state arrives, and over
/// ten seconds no signal reaches the shell while nothing changes (the real
/// `Device.Statistics` broadcasts are dropped by the bus daemon). Run alone:
/// `cargo test -p caelum-shell --lib network::tests::live -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_read_only() {
    crate::widgets::system_tray::volume::services::private_bus::real_buses();
    let (tx, rx) = std::sync::mpsc::channel();
    let _task = nm::watch(move |s| tx.send(s).unwrap());
    let st = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    let n = Network {
        state: st.clone(),
        ..Network::default()
    };
    println!(
        "running={} wireless={} icon={} devices={:?} active={:?}",
        st.running,
        st.wireless,
        n.icon_name(),
        st.devices
            .iter()
            .map(|d| (&d.iface, d.kind, d.state))
            .collect::<Vec<_>>(),
        st.active
            .iter()
            .map(|a| (&a.id, &a.kind, a.state))
            .collect::<Vec<_>>()
    );
    assert!(st.running);
    let before = nm::HANDLED.load(Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_secs(10));
    let handled = nm::HANDLED.load(Ordering::Relaxed) - before;
    let delivered = rx.try_iter().count();
    println!("in 10 s: {handled} signals handled, {delivered} states delivered");
    assert!(handled <= 2, "{handled} signals in 10 s");
}
