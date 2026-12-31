//! NetworkManager over the shell's system bus.
//!
//! [`watch`] runs while the shell does. Its match rules name the exact
//! interfaces the icon and tooltip depend on (`arg0` of
//! `PropertiesChanged`): the manager, `Device`, `Device.Wired`,
//! `Device.Wireless`, `Connection.Active`, and the one access point a Wi-Fi
//! connection uses. `Device.Statistics`, which NetworkManager broadcasts
//! about once a second here because another client set
//! `RefreshRateMs`, never reaches the shell: the bus daemon drops it.
//!
//! [`scan`] runs only while the popup shows: every access point and its
//! signal, the saved connections, and one `RequestScan`.
//!
//! Both keep their model on the bus thread and hand the UI a copy once per
//! burst of signals, and only when it changed.

use super::super::volume::services::{get_all, rule, set_prop};
use crate::bus::{self, Bus, Task};
use futures_lite::{Stream, StreamExt};
use std::collections::HashMap;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Message, MessageStream};

pub const NM: &str = "org.freedesktop.NetworkManager";
pub const ROOT: &str = "/org/freedesktop/NetworkManager";
pub const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
pub const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
pub const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub const AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
pub const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
pub const CONNECTION: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

pub const TYPE_ETHERNET: u32 = 1;
pub const TYPE_WIFI: u32 = 2;
/// `NM_DEVICE_STATE_DISCONNECTED`, `..._ACTIVATED`.
pub const DEVICE_DISCONNECTED: u32 = 30;
pub const DEVICE_ACTIVATED: u32 = 100;
/// `NM_ACTIVE_CONNECTION_STATE_ACTIVATING`, `..._ACTIVATED`.
pub const ACTIVATING: u32 = 1;
pub const ACTIVATED: u32 = 2;
/// `NM_CONNECTIVITY_PORTAL`, `..._LIMITED`.
pub const PORTAL: u32 = 2;
pub const LIMITED: u32 = 3;

pub type Props = HashMap<String, OwnedValue>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub path: String,
    pub iface: String,
    pub kind: u32,
    pub state: u32,
    /// The active connection on it, if any.
    pub active: String,
    pub managed: bool,
    /// Wired link speed, Mb/s.
    pub speed_mbps: u32,
    /// Wi-Fi bit rate, kb/s.
    pub bitrate_kbps: u32,
    pub active_ap: String,
}

impl Device {
    pub fn apply(&mut self, iface: &str, m: &Props) {
        match iface {
            DEVICE => {
                set(&mut self.iface, string(m, "Interface"));
                set(&mut self.kind, uint(m, "DeviceType"));
                set(&mut self.state, uint(m, "State"));
                set(&mut self.active, path(m, "ActiveConnection"));
                set(&mut self.managed, boolean(m, "Managed"));
            }
            WIRED => set(&mut self.speed_mbps, uint(m, "Speed")),
            WIRELESS => {
                set(&mut self.bitrate_kbps, uint(m, "Bitrate"));
                set(&mut self.active_ap, path(m, "ActiveAccessPoint"));
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Active {
    pub path: String,
    pub id: String,
    pub uuid: String,
    /// `802-3-ethernet`, `802-11-wireless`, `vpn`, `wireguard`, `loopback`...
    pub kind: String,
    pub state: u32,
    pub vpn: bool,
    pub devices: Vec<String>,
    /// Its saved connection.
    pub connection: String,
    /// The access point, for Wi-Fi.
    pub specific: String,
}

impl Active {
    pub fn apply(&mut self, m: &Props) {
        set(&mut self.id, string(m, "Id"));
        set(&mut self.uuid, string(m, "Uuid"));
        set(&mut self.kind, string(m, "Type"));
        set(&mut self.state, uint(m, "State"));
        set(&mut self.vpn, boolean(m, "Vpn"));
        set(&mut self.devices, paths(m, "Devices"));
        set(&mut self.connection, path(m, "Connection"));
        set(&mut self.specific, path(m, "SpecificObject"));
    }

    pub fn is_vpn(&self) -> bool {
        self.vpn || self.kind == "wireguard" || self.kind == "vpn"
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ap {
    pub path: String,
    /// The Wi-Fi device that sees it.
    pub device: String,
    pub ssid: Vec<u8>,
    pub strength: u8,
    pub secure: bool,
    pub frequency: u32,
}

impl Ap {
    pub fn apply(&mut self, m: &Props) {
        set(&mut self.ssid, bytes(m, "Ssid"));
        set(
            &mut self.strength,
            uint(m, "Strength").map(|s| s.min(100) as u8),
        );
        set(&mut self.frequency, uint(m, "Frequency"));
        let flags = |k| uint(m, k);
        if let (Some(f), Some(w), Some(r)) = (flags("Flags"), flags("WpaFlags"), flags("RsnFlags"))
        {
            // NM_802_11_AP_FLAGS_PRIVACY, or any WPA/RSN key management.
            self.secure = f & 1 != 0 || w != 0 || r != 0;
        }
    }

    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.ssid).into_owned()
    }
}

/// What the icon, the tooltip and the popup's top need.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// Whether NetworkManager runs.
    pub running: bool,
    pub networking: bool,
    pub wireless: bool,
    pub wireless_hw: bool,
    pub wwan: bool,
    pub wwan_hw: bool,
    pub connectivity: u32,
    pub primary: String,
    pub devices: Vec<Device>,
    pub active: Vec<Active>,
    /// The access point a Wi-Fi connection uses (its signal is the icon).
    pub ap: Option<Ap>,
}

impl State {
    fn apply_root(&mut self, m: &Props) {
        set(&mut self.networking, boolean(m, "NetworkingEnabled"));
        set(&mut self.wireless, boolean(m, "WirelessEnabled"));
        set(&mut self.wireless_hw, boolean(m, "WirelessHardwareEnabled"));
        set(&mut self.wwan, boolean(m, "WwanEnabled"));
        set(&mut self.wwan_hw, boolean(m, "WwanHardwareEnabled"));
        set(&mut self.connectivity, uint(m, "Connectivity"));
        set(&mut self.primary, path(m, "PrimaryConnection"));
    }

    /// The access point the icon follows: that of the first activated
    /// Wi-Fi device.
    fn wanted_ap(&self) -> Option<String> {
        self.devices
            .iter()
            .find(|d| d.kind == TYPE_WIFI && d.state == DEVICE_ACTIVATED && !d.active_ap.is_empty())
            .map(|d| d.active_ap.clone())
    }
}

/// A saved connection (for the popup).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub path: String,
    pub id: String,
    pub uuid: String,
    pub kind: String,
    pub ssid: Vec<u8>,
    /// `connection.interface-name`, when bound to one.
    pub iface: String,
}

impl Saved {
    pub fn parse(path: String, s: &HashMap<String, Props>) -> Saved {
        let c = s.get("connection");
        let get = |k| c.and_then(|c| string(c, k)).unwrap_or_default();
        Saved {
            id: get("id"),
            uuid: get("uuid"),
            kind: get("type"),
            iface: get("interface-name"),
            ssid: s
                .get("802-11-wireless")
                .and_then(|w| bytes(w, "ssid"))
                .unwrap_or_default(),
            path,
        }
    }

    pub fn is_vpn(&self) -> bool {
        self.kind == "vpn" || self.kind == "wireguard"
    }
}

/// What only the open popup needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scan {
    pub aps: Vec<Ap>,
    pub saved: Vec<Saved>,
}

/// Messages the watch task's bus thread has handled (tests count them to
/// check that the daemon filters `Device.Statistics` out).
#[cfg(test)]
pub static HANDLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Follows NetworkManager for as long as the task lives.
pub fn watch(deliver: impl Fn(State) + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = follow(deliver).await {
            eprintln!("caelum-shell: NetworkManager: {e}");
        }
    })
}

fn changed_rule(path: &str, iface: &str) -> zbus::MatchRule<'static> {
    rule(&format!(
        "type='signal',interface='{PROPERTIES}',member='PropertiesChanged',{path},arg0='{iface}'"
    ))
}

async fn stream(conn: &Connection, r: zbus::MatchRule<'static>) -> zbus::Result<MessageStream> {
    MessageStream::for_match_rule(r, conn, Some(64)).await
}

async fn follow(deliver: impl Fn(State) + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::System).await?;
    let devices = "path_namespace='/org/freedesktop/NetworkManager/Devices'";
    let mut all = stream(&conn, changed_rule(&format!("path='{ROOT}'"), NM))
        .await?
        .or(stream(&conn, changed_rule(devices, DEVICE)).await?)
        .or(stream(&conn, changed_rule(devices, WIRED)).await?)
        .or(stream(&conn, changed_rule(devices, WIRELESS)).await?)
        .or(stream(
            &conn,
            changed_rule(
                "path_namespace='/org/freedesktop/NetworkManager/ActiveConnection'",
                ACTIVE,
            ),
        )
        .await?)
        .or(stream(
            &conn,
            rule(
                "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
                 member='NameOwnerChanged',arg0='org.freedesktop.NetworkManager'",
            ),
        )
        .await?);
    let mut st = State::default();
    read_all(&conn, &mut st).await;
    let mut ap: Option<(String, MessageStream)> = None;
    follow_ap(&conn, &mut st, &mut ap).await;
    deliver(st.clone());
    let mut sent = st.clone();
    loop {
        let Some(m) = next(&mut all, &mut ap).await else {
            return Ok(());
        };
        handle(&conn, &mut st, m).await;
        // The rest of a burst, without waiting.
        while let Some(Some(m)) = futures_lite::future::poll_once(next(&mut all, &mut ap)).await {
            handle(&conn, &mut st, m).await;
        }
        follow_ap(&conn, &mut st, &mut ap).await;
        if st != sent {
            deliver(st.clone());
            sent = st.clone();
        }
    }
}

/// The next message from the fixed rules or the access point's.
async fn next(
    all: &mut (impl Stream<Item = zbus::Result<Message>> + Unpin),
    ap: &mut Option<(String, MessageStream)>,
) -> Option<zbus::Result<Message>> {
    match ap {
        Some((_, s)) => futures_lite::future::or(all.next(), s.next()).await,
        None => all.next().await,
    }
}

/// Points the access point rule at the one the icon follows.
async fn follow_ap(conn: &Connection, st: &mut State, ap: &mut Option<(String, MessageStream)>) {
    let want = st.wanted_ap();
    if want.as_deref() == ap.as_ref().map(|(p, _)| p.as_str()) {
        return;
    }
    *ap = None;
    st.ap = None;
    let Some(p) = want else {
        return;
    };
    if let Ok(s) = stream(conn, changed_rule(&format!("path='{p}'"), AP)).await {
        *ap = Some((p.clone(), s));
    }
    st.ap = read_ap(conn, &p, "").await;
}

async fn handle(conn: &Connection, st: &mut State, m: zbus::Result<Message>) {
    let Ok(m) = m else {
        return;
    };
    #[cfg(test)]
    HANDLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let h = m.header();
    if h.member().is_some_and(|n| n.as_str() == "NameOwnerChanged") {
        // NetworkManager started or stopped: start over.
        *st = State::default();
        read_all(conn, st).await;
        return;
    }
    let Some(obj) = h.path().map(|p| p.to_string()) else {
        return;
    };
    let Ok((iface, changed, _)) = m.body().deserialize::<(String, Props, Vec<String>)>() else {
        return;
    };
    match iface.as_str() {
        NM => {
            st.apply_root(&changed);
            if let Some(list) = paths(&changed, "Devices") {
                st.devices.retain(|d| list.contains(&d.path));
                for p in list {
                    if !st.devices.iter().any(|d| d.path == p)
                        && let Some(d) = read_device(conn, &p).await
                    {
                        st.devices.push(d);
                    }
                }
            }
            if let Some(list) = paths(&changed, "ActiveConnections") {
                st.active.retain(|a| list.contains(&a.path));
                for p in list {
                    if !st.active.iter().any(|a| a.path == p)
                        && let Some(a) = read_active(conn, &p).await
                    {
                        st.active.push(a);
                    }
                }
            }
        }
        DEVICE | WIRED | WIRELESS => {
            if let Some(d) = st.devices.iter_mut().find(|d| d.path == obj) {
                d.apply(&iface, &changed);
            }
        }
        ACTIVE => {
            if let Some(a) = st.active.iter_mut().find(|a| a.path == obj) {
                a.apply(&changed);
            }
        }
        AP => {
            if let Some(a) = st.ap.as_mut().filter(|a| a.path == obj) {
                a.apply(&changed);
            }
        }
        _ => {}
    }
}

/// Reads the manager, its devices and active connections.
async fn read_all(conn: &Connection, st: &mut State) {
    let Ok(root) = get_all(conn, NM, ROOT, NM).await else {
        st.running = false;
        return;
    };
    st.running = true;
    st.apply_root(&root);
    st.devices.clear();
    for p in paths(&root, "Devices").unwrap_or_default() {
        if let Some(d) = read_device(conn, &p).await {
            st.devices.push(d);
        }
    }
    st.active.clear();
    for p in paths(&root, "ActiveConnections").unwrap_or_default() {
        if let Some(a) = read_active(conn, &p).await {
            st.active.push(a);
        }
    }
}

async fn read_device(conn: &Connection, p: &str) -> Option<Device> {
    let mut d = Device {
        path: p.to_owned(),
        ..Device::default()
    };
    d.apply(DEVICE, &get_all(conn, NM, p, DEVICE).await.ok()?);
    let extra = match d.kind {
        TYPE_ETHERNET => Some(WIRED),
        TYPE_WIFI => Some(WIRELESS),
        _ => None,
    };
    if let Some(i) = extra
        && let Ok(m) = get_all(conn, NM, p, i).await
    {
        d.apply(i, &m);
    }
    Some(d)
}

async fn read_active(conn: &Connection, p: &str) -> Option<Active> {
    let mut a = Active {
        path: p.to_owned(),
        ..Active::default()
    };
    a.apply(&get_all(conn, NM, p, ACTIVE).await.ok()?);
    Some(a)
}

async fn read_ap(conn: &Connection, p: &str, device: &str) -> Option<Ap> {
    let mut a = Ap {
        path: p.to_owned(),
        device: device.to_owned(),
        ..Ap::default()
    };
    a.apply(&get_all(conn, NM, p, AP).await.ok()?);
    Some(a)
}

async fn read_saved(conn: &Connection, p: &str) -> Option<Saved> {
    let s: HashMap<String, Props> = conn
        .call_method(Some(NM), p, Some(CONNECTION), "GetSettings", &())
        .await
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    Some(Saved::parse(p.to_owned(), &s))
}

/// Access points and saved connections while the popup shows. With
/// `request`, asks each Wi-Fi device for a fresh scan once.
pub fn scan(request: bool, deliver: impl Fn(Scan) + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = scanning(request, deliver).await {
            eprintln!("caelum-shell: NetworkManager scan: {e}");
        }
    })
}

async fn scanning(request: bool, deliver: impl Fn(Scan) + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::System).await?;
    let mut all = stream(
        &conn,
        changed_rule("path_namespace='/org/freedesktop/NetworkManager/AccessPoint'", AP),
    )
    .await?
    .or(stream(
        &conn,
        rule(&format!(
            "type='signal',interface='{WIRELESS}',path_namespace='/org/freedesktop/NetworkManager/Devices'"
        )),
    )
    .await?)
    .or(stream(
        &conn,
        rule(&format!("type='signal',interface='{SETTINGS}',path='{SETTINGS_PATH}'")),
    )
    .await?)
    .or(stream(
        &conn,
        rule(&format!(
            "type='signal',interface='{CONNECTION}',member='Updated',path_namespace='{SETTINGS_PATH}'"
        )),
    )
    .await?);

    let mut sc = Scan::default();
    let root = get_all(&conn, NM, ROOT, NM).await?;
    for dev in paths(&root, "Devices").unwrap_or_default() {
        let Ok(d) = get_all(&conn, NM, &dev, DEVICE).await else {
            continue;
        };
        if uint(&d, "DeviceType") != Some(TYPE_WIFI) {
            continue;
        }
        if request {
            let opts: HashMap<&str, Value> = HashMap::new();
            let _ = conn
                .call_method(
                    Some(NM),
                    dev.as_str(),
                    Some(WIRELESS),
                    "RequestScan",
                    &(opts,),
                )
                .await;
        }
        let aps: Vec<OwnedObjectPath> = match conn
            .call_method(
                Some(NM),
                dev.as_str(),
                Some(WIRELESS),
                "GetAllAccessPoints",
                &(),
            )
            .await
        {
            Ok(m) => m.body().deserialize().unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        for p in aps {
            if let Some(a) = read_ap(&conn, p.as_str(), &dev).await {
                sc.aps.push(a);
            }
        }
    }
    let list: Vec<OwnedObjectPath> = conn
        .call_method(
            Some(NM),
            SETTINGS_PATH,
            Some(SETTINGS),
            "ListConnections",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    for p in list {
        if let Some(s) = read_saved(&conn, p.as_str()).await {
            sc.saved.push(s);
        }
    }
    deliver(sc.clone());
    let mut sent = sc.clone();
    while let Some(m) = all.next().await {
        scan_handle(&conn, &mut sc, m).await;
        while let Some(Some(m)) = futures_lite::future::poll_once(all.next()).await {
            scan_handle(&conn, &mut sc, m).await;
        }
        if sc != sent {
            deliver(sc.clone());
            sent = sc.clone();
        }
    }
    Ok(())
}

async fn scan_handle(conn: &Connection, sc: &mut Scan, m: zbus::Result<Message>) {
    let Ok(m) = m else {
        return;
    };
    let h = m.header();
    let (Some(obj), Some(iface), Some(member)) = (h.path(), h.interface(), h.member()) else {
        return;
    };
    let obj = obj.to_string();
    match (iface.as_str(), member.as_str()) {
        (PROPERTIES, "PropertiesChanged") => {
            if let Ok((_, changed, _)) = m.body().deserialize::<(String, Props, Vec<String>)>()
                && let Some(a) = sc.aps.iter_mut().find(|a| a.path == obj)
            {
                a.apply(&changed);
            }
        }
        (WIRELESS, "AccessPointAdded") => {
            if let Ok(p) = m.body().deserialize::<OwnedObjectPath>()
                && !sc.aps.iter().any(|a| a.path == p.as_str())
                && let Some(a) = read_ap(conn, p.as_str(), &obj).await
            {
                sc.aps.push(a);
            }
        }
        (WIRELESS, "AccessPointRemoved") => {
            if let Ok(p) = m.body().deserialize::<OwnedObjectPath>() {
                sc.aps.retain(|a| a.path != p.as_str());
            }
        }
        (SETTINGS, "NewConnection") | (CONNECTION, "Updated") => {
            let p = if member.as_str() == "Updated" {
                Some(obj)
            } else {
                m.body()
                    .deserialize::<OwnedObjectPath>()
                    .ok()
                    .map(|p| p.to_string())
            };
            if let Some(p) = p
                && let Some(s) = read_saved(conn, &p).await
            {
                match sc.saved.iter_mut().find(|x| x.path == p) {
                    Some(x) => *x = s,
                    None => sc.saved.push(s),
                }
            }
        }
        (SETTINGS, "ConnectionRemoved") => {
            if let Ok(p) = m.body().deserialize::<OwnedObjectPath>() {
                sc.saved.retain(|s| s.path != p.as_str());
            }
        }
        _ => {}
    }
}

/// `ActivateConnection`; `done` gets the error text if it failed.
pub fn activate(
    connection: &str,
    device: &str,
    specific: &str,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let args =
        [connection, device, specific].map(|p| if p.is_empty() { "/" } else { p }.to_owned());
    bus::run(
        async move {
            let conn = bus::connection(Bus::System).await?;
            let [c, d, s] = args
                .each_ref()
                .map(|p| zbus::zvariant::ObjectPath::try_from(p.as_str()));
            conn.call_method(
                Some(NM),
                ROOT,
                Some(NM),
                "ActivateConnection",
                &(c?, d?, s?),
            )
            .await
            .map(drop)
        },
        move |r: zbus::Result<()>| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// `AddAndActivateConnection` for an access point never used before. The
/// password goes to NetworkManager in this one call and is kept nowhere
/// here.
pub fn add_wifi(
    device: &str,
    ap: &str,
    ssid: Vec<u8>,
    psk: Option<String>,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let (device, ap) = (device.to_owned(), ap.to_owned());
    bus::run(
        async move {
            let conn = bus::connection(Bus::System).await?;
            let mut settings: HashMap<&str, HashMap<&str, Value>> = HashMap::new();
            settings.insert(
                "802-11-wireless",
                HashMap::from([("ssid", Value::from(ssid))]),
            );
            if let Some(psk) = psk {
                settings.insert(
                    "802-11-wireless-security",
                    HashMap::from([
                        ("key-mgmt", Value::from("wpa-psk")),
                        ("psk", Value::from(psk)),
                    ]),
                );
            }
            let d = zbus::zvariant::ObjectPath::try_from(device.as_str())?;
            let a = zbus::zvariant::ObjectPath::try_from(ap.as_str())?;
            conn.call_method(
                Some(NM),
                ROOT,
                Some(NM),
                "AddAndActivateConnection",
                &(settings, d, a),
            )
            .await
            .map(drop)
        },
        move |r: zbus::Result<()>| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// `DeactivateConnection`.
pub fn deactivate(active: &str, done: impl FnOnce(Result<(), String>) + Send + 'static) {
    let active = active.to_owned();
    bus::run(
        async move {
            let conn = bus::connection(Bus::System).await?;
            let a = zbus::zvariant::ObjectPath::try_from(active.as_str())?;
            conn.call_method(Some(NM), ROOT, Some(NM), "DeactivateConnection", &(a,))
                .await
                .map(drop)
        },
        move |r: zbus::Result<()>| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// Sets `WirelessEnabled` or `WwanEnabled`.
pub fn set_radio(
    name: &'static str,
    on: bool,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    bus::run(
        async move {
            let conn = bus::connection(Bus::System).await?;
            set_prop(&conn, NM, ROOT, NM, name, Value::Bool(on)).await
        },
        move |r: zbus::Result<()>| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// Powers Bluetooth adapters (BlueZ) on or off: with `on == false` all
/// powered ones, and `done` gets the paths it turned off; with `on`, the
/// adapters in `which`.
pub fn bluetooth(on: bool, which: Vec<String>, done: impl FnOnce(Vec<String>) + Send + 'static) {
    bus::run(
        async move {
            let Ok(conn) = bus::connection(Bus::System).await else {
                return Vec::new();
            };
            let targets = if on {
                which
            } else {
                let objects: HashMap<OwnedObjectPath, HashMap<String, Props>> = match conn
                    .call_method(
                        Some("org.bluez"),
                        "/",
                        Some("org.freedesktop.DBus.ObjectManager"),
                        "GetManagedObjects",
                        &(),
                    )
                    .await
                {
                    Ok(m) => m.body().deserialize().unwrap_or_default(),
                    Err(_) => return Vec::new(),
                };
                objects
                    .into_iter()
                    .filter_map(|(p, ifaces)| {
                        let a = ifaces.get("org.bluez.Adapter1")?;
                        (boolean(a, "Powered") == Some(true)).then(|| p.to_string())
                    })
                    .collect()
            };
            let mut changed = Vec::new();
            for p in targets {
                if set_prop(
                    &conn,
                    "org.bluez",
                    &p,
                    "org.bluez.Adapter1",
                    "Powered",
                    Value::Bool(on),
                )
                .await
                .is_ok()
                {
                    changed.push(p);
                }
            }
            changed
        },
        done,
    )
    .detach();
}

/// The message of a D-Bus error without its name.
fn error_text(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(_, Some(text), _) => text.clone(),
        e => e.to_string(),
    }
}

fn set<T>(field: &mut T, v: Option<T>) {
    if let Some(v) = v {
        *field = v;
    }
}

fn value<'a>(m: &'a Props, k: &str) -> Option<&'a Value<'a>> {
    let mut v: &Value = m.get(k)?;
    while let Value::Value(inner) = v {
        v = inner;
    }
    Some(v)
}

fn string(m: &Props, k: &str) -> Option<String> {
    match value(m, k)? {
        Value::Str(s) => Some(s.to_string()),
        _ => None,
    }
}

fn uint(m: &Props, k: &str) -> Option<u32> {
    match *value(m, k)? {
        Value::U32(x) => Some(x),
        Value::U8(x) => Some(x.into()),
        Value::I32(x) => u32::try_from(x).ok(),
        _ => None,
    }
}

fn boolean(m: &Props, k: &str) -> Option<bool> {
    match *value(m, k)? {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

/// An object path; NetworkManager's `/` means none.
fn path(m: &Props, k: &str) -> Option<String> {
    match value(m, k)? {
        Value::ObjectPath(p) if p.as_str() == "/" => Some(String::new()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn paths(m: &Props, k: &str) -> Option<Vec<String>> {
    match value(m, k)? {
        Value::Array(a) => Some(
            a.iter()
                .filter_map(|v| match v {
                    Value::ObjectPath(p) => Some(p.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}

fn bytes(m: &Props, k: &str) -> Option<Vec<u8>> {
    match value(m, k)? {
        Value::Array(a) => Some(
            a.iter()
                .filter_map(|v| match v {
                    Value::U8(b) => Some(*b),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}
