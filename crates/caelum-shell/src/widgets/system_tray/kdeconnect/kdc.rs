//! KDE Connect (`kdeconnectd`) over the shell's session bus.
//!
//! [`watch`] lists the paired devices once and then follows only the
//! signals that change what the item shows: the daemon's device list, each
//! device's reachability, pairing, name, type and plugins, the battery's
//! `refreshed`, and the clipboard's auto-share switch. The chattier plugins
//! (notifications, remote media control, connectivity reports) never reach
//! the shell.

use super::super::volume::services::{get_all, rule};
use crate::bus::{self, Bus, Task};
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Message, MessageStream};

pub const KDC: &str = "org.kde.kdeconnect";
pub const DAEMON_PATH: &str = "/modules/kdeconnect";
pub const DAEMON: &str = "org.kde.kdeconnect.daemon";
pub const DEVICE: &str = "org.kde.kdeconnect.device";
const BATTERY: &str = "org.kde.kdeconnect.device.battery";
const CLIPBOARD: &str = "org.kde.kdeconnect.device.clipboard";

type Props = HashMap<String, OwnedValue>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// `smartphone`, `tablet`, `desktop`, `laptop`, `tv`.
    pub kind: String,
    pub icon: String,
    pub reachable: bool,
    pub paired: bool,
    pub plugins: Vec<String>,
    /// Percent, when the battery plugin reports one.
    pub battery: Option<(i32, bool)>,
    /// Whether the clipboard is shared automatically (`None`: no plugin).
    pub clipboard_auto: Option<bool>,
}

impl Device {
    pub fn path(&self) -> String {
        format!("{DAEMON_PATH}/devices/{}", self.id)
    }

    pub fn has(&self, plugin: &str) -> bool {
        self.plugins.iter().any(|p| p == plugin)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    pub running: bool,
    pub devices: Vec<Device>,
}

/// Follows kdeconnectd for as long as the task lives.
pub fn watch(deliver: impl Fn(Model) + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = follow(deliver).await {
            eprintln!("caelum-shell: KDE Connect: {e}");
        }
    })
}

async fn stream(conn: &Connection, r: &str) -> zbus::Result<MessageStream> {
    MessageStream::for_match_rule(rule(r), conn, Some(64)).await
}

async fn follow(deliver: impl Fn(Model) + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::Session).await?;
    let devices = "path_namespace='/modules/kdeconnect/devices'";
    let mut all = stream(
        &conn,
        &format!("type='signal',interface='{DAEMON}',path='{DAEMON_PATH}'"),
    )
    .await?
    .or(stream(
        &conn,
        &format!("type='signal',interface='{DEVICE}',{devices}"),
    )
    .await?)
    .or(stream(
        &conn,
        &format!("type='signal',interface='{BATTERY}',member='refreshed',{devices}"),
    )
    .await?)
    .or(stream(
        &conn,
        &format!(
            "type='signal',interface='{CLIPBOARD}',member='autoShareDisabledChanged',{devices}"
        ),
    )
    .await?)
    .or(stream(
        &conn,
        "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
             member='NameOwnerChanged',arg0='org.kde.kdeconnect'",
    )
    .await?);
    let mut model = read_all(&conn).await;
    deliver(model.clone());
    let mut sent = model.clone();
    while let Some(m) = all.next().await {
        handle(&conn, &mut model, m).await;
        while let Some(Some(m)) = futures_lite::future::poll_once(all.next()).await {
            handle(&conn, &mut model, m).await;
        }
        if model != sent {
            deliver(model.clone());
            sent = model.clone();
        }
    }
    Ok(())
}

async fn paired_ids(conn: &Connection) -> zbus::Result<Vec<String>> {
    conn.call_method(
        Some(KDC),
        DAEMON_PATH,
        Some(DAEMON),
        "devices",
        &(false, true),
    )
    .await?
    .body()
    .deserialize()
}

async fn read_all(conn: &Connection) -> Model {
    let Ok(ids) = paired_ids(conn).await else {
        return Model::default();
    };
    let mut model = Model {
        running: true,
        devices: Vec::new(),
    };
    for id in ids {
        if let Some(d) = read_device(conn, &id).await {
            model.devices.push(d);
        }
    }
    model
}

async fn read_device(conn: &Connection, id: &str) -> Option<Device> {
    let mut d = Device {
        id: id.to_owned(),
        ..Device::default()
    };
    let path = d.path();
    let m = get_all(conn, KDC, &path, DEVICE).await.ok()?;
    d.name = string(&m, "name").unwrap_or_default();
    d.kind = string(&m, "type").unwrap_or_default();
    d.icon = string(&m, "iconName").unwrap_or_default();
    d.reachable = boolean(&m, "isReachable").unwrap_or(false);
    d.paired = boolean(&m, "isPaired").unwrap_or(false);
    d.plugins = conn
        .call_method(Some(KDC), path.as_str(), Some(DEVICE), "loadedPlugins", &())
        .await
        .ok()
        .and_then(|m| m.body().deserialize().ok())
        .unwrap_or_default();
    if d.has("kdeconnect_battery")
        && let Ok(b) = get_all(conn, KDC, &format!("{path}/battery"), BATTERY).await
        && boolean(&b, "hasBattery") != Some(false)
        && let Some(charge) = int(&b, "charge")
    {
        d.battery = Some((charge, boolean(&b, "isCharging").unwrap_or(false)));
    }
    if d.has("kdeconnect_clipboard")
        && let Ok(c) = get_all(conn, KDC, &format!("{path}/clipboard"), CLIPBOARD).await
    {
        d.clipboard_auto = boolean(&c, "isAutoShareDisabled").map(|off| !off);
    }
    Some(d)
}

/// The device id in a path under `/modules/kdeconnect/devices/`.
fn device_id(path: &str) -> Option<&str> {
    path.strip_prefix("/modules/kdeconnect/devices/")
        .map(|rest| rest.split('/').next().unwrap_or(rest))
}

/// Signals that reached [`handle`] (the live checks count them).
#[cfg(test)]
pub static HANDLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn handle(conn: &Connection, model: &mut Model, m: zbus::Result<Message>) {
    #[cfg(test)]
    HANDLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Ok(m) = m else {
        return;
    };
    let h = m.header();
    let (Some(iface), Some(member), Some(path)) = (h.interface(), h.member(), h.path()) else {
        return;
    };
    match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus", "NameOwnerChanged") => *model = read_all(conn).await,
        (
            DAEMON,
            "deviceAdded" | "deviceRemoved" | "deviceVisibilityChanged" | "deviceListChanged",
        ) => {
            let Ok(ids) = paired_ids(conn).await else {
                return;
            };
            model.devices.retain(|d| ids.contains(&d.id));
            for id in ids {
                if !model.devices.iter().any(|d| d.id == id)
                    && let Some(d) = read_device(conn, &id).await
                {
                    model.devices.push(d);
                }
            }
        }
        (DEVICE, "linksChanged" | "pairingFailed") => {}
        (DEVICE, _) => {
            if let Some(id) = device_id(path.as_str()).map(str::to_owned)
                && let Some(d) = read_device(conn, &id).await
            {
                match model.devices.iter_mut().find(|x| x.id == id) {
                    Some(x) => *x = d,
                    None if d.paired => model.devices.push(d),
                    None => {}
                }
            }
        }
        (BATTERY, "refreshed") => {
            if let Some(id) = device_id(path.as_str())
                && let Some(d) = model.devices.iter_mut().find(|d| d.id == id)
                && let Ok((charging, charge)) = m.body().deserialize::<(bool, i32)>()
            {
                d.battery = (charge >= 0).then_some((charge, charging));
            }
        }
        (CLIPBOARD, "autoShareDisabledChanged") => {
            if let Some(id) = device_id(path.as_str())
                && let Some(d) = model.devices.iter_mut().find(|d| d.id == id)
                && let Ok(off) = m.body().deserialize::<bool>()
            {
                d.clipboard_auto = Some(!off);
            }
        }
        _ => {}
    }
}

/// Calls a plugin method that takes no arguments (`ping.sendPing`,
/// `findmyphone.ring`, `clipboard.sendClipboard`).
pub fn plugin_call(id: &str, plugin: &str, method: &'static str) {
    let iface: &'static str = match plugin {
        "ping" => "org.kde.kdeconnect.device.ping",
        "findmyphone" => "org.kde.kdeconnect.device.findmyphone",
        "clipboard" => CLIPBOARD,
        _ => return,
    };
    bus::call_noreply(
        Bus::Session,
        KDC.to_owned(),
        format!("{DAEMON_PATH}/devices/{id}/{plugin}"),
        iface,
        method,
        (),
    );
}

static TOKEN: AtomicU32 = AtomicU32::new(0);

/// Asks for files through the desktop portal's file chooser, then sends
/// them with the share plugin; `done` gets how many were sent (0 when the
/// chooser was cancelled).
pub fn send_files(id: &str, name: &str, done: impl FnOnce(Result<usize, String>) + Send + 'static) {
    let (id, title) = (id.to_owned(), format!("Send to {name}"));
    bus::run(
        async move {
            let conn = bus::connection(Bus::Session).await?;
            let token = format!(
                "caelum{}_{}",
                std::process::id(),
                TOKEN.fetch_add(1, Ordering::Relaxed)
            );
            let sender = conn
                .unique_name()
                .map(|n| n.trim_start_matches(':').replace('.', "_"))
                .unwrap_or_default();
            let request = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
            // Subscribe before asking: the answer may come at once.
            let mut answer = stream(
                &conn,
                &format!(
                    "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='{request}'"
                ),
            )
            .await?;
            let options: HashMap<&str, Value> = HashMap::from([
                ("handle_token", Value::from(token.as_str())),
                ("multiple", Value::from(true)),
                ("accept_label", Value::from("Send")),
            ]);
            conn.call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.FileChooser"),
                "OpenFile",
                &("", title.as_str(), options),
            )
            .await?;
            let Some(Ok(m)) = answer.next().await else {
                return Ok(0);
            };
            let (response, results) = m.body().deserialize::<(u32, Props)>()?;
            let uris: Vec<String> = results
                .get("uris")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| Vec::<String>::try_from(v).ok())
                .unwrap_or_default();
            if response != 0 || uris.is_empty() {
                return Ok(0);
            }
            conn.call_method(
                Some(KDC),
                format!("{DAEMON_PATH}/devices/{id}/share").as_str(),
                Some("org.kde.kdeconnect.device.share"),
                "shareUrls",
                &(uris.clone(),),
            )
            .await?;
            Ok(uris.len())
        },
        move |r: zbus::Result<usize>| done(r.map_err(|e| e.to_string())),
    )
    .detach();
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

fn boolean(m: &Props, k: &str) -> Option<bool> {
    match *value(m, k)? {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

fn int(m: &Props, k: &str) -> Option<i32> {
    match *value(m, k)? {
        Value::I32(x) => Some(x),
        Value::U32(x) => i32::try_from(x).ok(),
        _ => None,
    }
}
