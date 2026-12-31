//! UDisks2 over the shell's system bus.
//!
//! [`watch`] reads the object tree once (`GetManagedObjects`) and then
//! follows `InterfacesAdded`/`InterfacesRemoved` and the `PropertiesChanged`
//! of exactly three interfaces: `Drive`, `Block` and `Filesystem`. The
//! SMART refreshes of internal disks (`Drive.Ata`, `NVMe.Controller`, every
//! ten minutes per disk here) never reach the shell. A copy of the model
//! goes to the UI once per burst, only when it changed.

use super::super::volume::services::rule;
use crate::bus::{self, Bus, Task};
use futures_lite::StreamExt;
use std::collections::HashMap;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Message, MessageStream};

pub const UDISKS: &str = "org.freedesktop.UDisks2";
pub const ROOT: &str = "/org/freedesktop/UDisks2";
pub const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
pub const BLOCK: &str = "org.freedesktop.UDisks2.Block";
pub const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";

type Props = HashMap<String, OwnedValue>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drive {
    pub path: String,
    pub vendor: String,
    pub model: String,
    pub removable: bool,
    pub media_removable: bool,
    pub ejectable: bool,
    pub optical: bool,
    pub media_available: bool,
    pub can_power_off: bool,
    /// `usb`, `sdio`, `ieee1394`, or empty.
    pub bus: String,
    pub size: u64,
}

impl Drive {
    fn apply(&mut self, m: &Props) {
        set(&mut self.vendor, string(m, "Vendor"));
        set(&mut self.model, string(m, "Model"));
        set(&mut self.removable, boolean(m, "Removable"));
        set(&mut self.media_removable, boolean(m, "MediaRemovable"));
        set(&mut self.ejectable, boolean(m, "Ejectable"));
        set(&mut self.optical, boolean(m, "Optical"));
        set(&mut self.media_available, boolean(m, "MediaAvailable"));
        set(&mut self.can_power_off, boolean(m, "CanPowerOff"));
        set(&mut self.bus, string(m, "ConnectionBus"));
        set(&mut self.size, uint64(m, "Size"));
    }

    /// Plasma's "removable devices": anything that can leave the machine.
    pub fn is_removable(&self) -> bool {
        self.removable
            || self.media_removable
            || self.ejectable
            || self.optical
            || matches!(self.bus.as_str(), "usb" | "sdio" | "ieee1394")
    }

    pub fn name(&self) -> String {
        let n = format!("{} {}", self.vendor.trim(), self.model.trim());
        n.trim().to_owned()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    pub path: String,
    /// `/dev/sdb1`.
    pub device: String,
    pub drive: String,
    pub size: u64,
    pub fstype: String,
    pub label: String,
    pub ignore: bool,
    /// Has the `Filesystem` interface.
    pub filesystem: bool,
    pub mounts: Vec<String>,
}

impl Block {
    fn apply(&mut self, iface: &str, m: &Props) {
        match iface {
            BLOCK => {
                set(&mut self.device, bytes(m, "PreferredDevice").map(cstr));
                set(&mut self.drive, path(m, "Drive"));
                set(&mut self.size, uint64(m, "Size"));
                set(&mut self.fstype, string(m, "IdType"));
                set(&mut self.label, string(m, "IdLabel"));
                set(&mut self.ignore, boolean(m, "HintIgnore"));
            }
            FILESYSTEM => {
                self.filesystem = true;
                if let Some(Value::Array(a)) = value(m, "MountPoints") {
                    self.mounts = a
                        .iter()
                        .filter_map(|v| match v {
                            Value::Array(b) => Some(cstr(
                                b.iter()
                                    .filter_map(|x| match x {
                                        Value::U8(c) => Some(*c),
                                        _ => None,
                                    })
                                    .collect(),
                            )),
                            _ => None,
                        })
                        .collect();
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    pub running: bool,
    pub drives: Vec<Drive>,
    pub blocks: Vec<Block>,
}

impl Model {
    pub fn drive(&self, path: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.path == path)
    }

    /// The volumes the item shows: filesystems on removable drives that
    /// udev does not ask to hide.
    pub fn volumes(&self) -> impl Iterator<Item = (&Block, &Drive)> {
        self.blocks.iter().filter_map(|b| {
            let d = self.drive(&b.drive)?;
            (b.filesystem && !b.ignore && d.is_removable()).then_some((b, d))
        })
    }

    fn apply_ifaces(&mut self, obj: &str, ifaces: &HashMap<String, Props>) {
        if let Some(m) = ifaces.get(DRIVE) {
            let d = match self.drives.iter_mut().find(|d| d.path == obj) {
                Some(d) => d,
                None => {
                    self.drives.push(Drive {
                        path: obj.to_owned(),
                        ..Drive::default()
                    });
                    self.drives.last_mut().unwrap()
                }
            };
            d.apply(m);
        }
        for iface in [BLOCK, FILESYSTEM] {
            if let Some(m) = ifaces.get(iface) {
                let b = match self.blocks.iter_mut().find(|b| b.path == obj) {
                    Some(b) => b,
                    None => {
                        self.blocks.push(Block {
                            path: obj.to_owned(),
                            ..Block::default()
                        });
                        self.blocks.last_mut().unwrap()
                    }
                };
                b.apply(iface, m);
            }
        }
    }

    fn remove_ifaces(&mut self, obj: &str, ifaces: &[String]) {
        if ifaces.iter().any(|i| i == DRIVE) {
            self.drives.retain(|d| d.path != obj);
        }
        if ifaces.iter().any(|i| i == BLOCK) {
            self.blocks.retain(|b| b.path != obj);
        } else if ifaces.iter().any(|i| i == FILESYSTEM)
            && let Some(b) = self.blocks.iter_mut().find(|b| b.path == obj)
        {
            b.filesystem = false;
            b.mounts.clear();
        }
    }
}

/// Follows UDisks2 for as long as the task lives.
pub fn watch(deliver: impl Fn(Model) + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = follow(deliver).await {
            eprintln!("caelum-shell: UDisks2: {e}");
        }
    })
}

async fn stream(conn: &Connection, r: &str) -> zbus::Result<MessageStream> {
    MessageStream::for_match_rule(rule(r), conn, Some(64)).await
}

async fn follow(deliver: impl Fn(Model) + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::System).await?;
    let changed = |ns: &str, iface: &str| {
        format!(
            "type='signal',interface='{PROPERTIES}',member='PropertiesChanged',\
             path_namespace='{ROOT}/{ns}',arg0='{iface}'"
        )
    };
    let mut all = stream(
        &conn,
        &format!("type='signal',interface='{OBJECT_MANAGER}',path='{ROOT}'"),
    )
    .await?
    .or(stream(&conn, &changed("drives", DRIVE)).await?)
    .or(stream(&conn, &changed("block_devices", BLOCK)).await?)
    .or(stream(&conn, &changed("block_devices", FILESYSTEM)).await?)
    .or(stream(
        &conn,
        "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
         member='NameOwnerChanged',arg0='org.freedesktop.UDisks2'",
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

async fn read_all(conn: &Connection) -> Model {
    let objects: HashMap<OwnedObjectPath, HashMap<String, Props>> = match conn
        .call_method(
            Some(UDISKS),
            ROOT,
            Some(OBJECT_MANAGER),
            "GetManagedObjects",
            &(),
        )
        .await
    {
        Ok(m) => m.body().deserialize().unwrap_or_default(),
        Err(_) => return Model::default(),
    };
    let mut model = Model {
        running: true,
        ..Model::default()
    };
    let mut objects: Vec<_> = objects.into_iter().collect();
    objects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    for (p, ifaces) in objects {
        model.apply_ifaces(p.as_str(), &ifaces);
    }
    model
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
    let (Some(iface), Some(member)) = (h.interface(), h.member()) else {
        return;
    };
    match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus", "NameOwnerChanged") => *model = read_all(conn).await,
        (OBJECT_MANAGER, "InterfacesAdded") => {
            if let Ok((p, ifaces)) = m
                .body()
                .deserialize::<(OwnedObjectPath, HashMap<String, Props>)>()
            {
                model.apply_ifaces(p.as_str(), &ifaces);
            }
        }
        (OBJECT_MANAGER, "InterfacesRemoved") => {
            if let Ok((p, ifaces)) = m.body().deserialize::<(OwnedObjectPath, Vec<String>)>() {
                model.remove_ifaces(p.as_str(), &ifaces);
            }
        }
        (PROPERTIES, "PropertiesChanged") => {
            let Some(obj) = h.path().map(|p| p.to_string()) else {
                return;
            };
            if let Ok((iface, changed, _)) = m.body().deserialize::<(String, Props, Vec<String>)>()
            {
                let mut one = HashMap::new();
                one.insert(iface, changed);
                // Only update objects already known (a full set of
                // properties arrives with InterfacesAdded).
                if model.drives.iter().any(|d| d.path == obj)
                    || model.blocks.iter().any(|b| b.path == obj)
                {
                    model.apply_ifaces(&obj, &one);
                }
            }
        }
        _ => {}
    }
}

/// `Filesystem.Mount`; `done` gets the mount point.
pub fn mount(block: &str, done: impl FnOnce(Result<String, String>) + Send + 'static) {
    let block = block.to_owned();
    bus::run(
        async move {
            let conn = bus::connection(Bus::System).await?;
            let opts: HashMap<&str, Value> = HashMap::new();
            conn.call_method(
                Some(UDISKS),
                block.as_str(),
                Some(FILESYSTEM),
                "Mount",
                &(opts,),
            )
            .await?
            .body()
            .deserialize::<String>()
        },
        move |r| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// `Filesystem.Unmount`.
pub fn unmount(block: &str, done: impl FnOnce(Result<(), String>) + Send + 'static) {
    let block = block.to_owned();
    bus::run(async move { unmount_one(&block).await }, move |r| {
        done(r.map_err(|e| error_text(&e)))
    })
    .detach();
}

async fn unmount_one(block: &str) -> zbus::Result<()> {
    let conn = bus::connection(Bus::System).await?;
    let opts: HashMap<&str, Value> = HashMap::new();
    conn.call_method(Some(UDISKS), block, Some(FILESYSTEM), "Unmount", &(opts,))
        .await
        .map(drop)
}

/// Unmounts `mounted` (the drive's mounted filesystems), then ejects the
/// medium, or powers the drive off when it has no medium to eject (a USB
/// stick: Plasma's "Safely remove").
pub fn remove(
    drive: &str,
    mounted: Vec<String>,
    eject: bool,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let drive = drive.to_owned();
    bus::run(
        async move {
            for b in &mounted {
                unmount_one(b).await?;
            }
            let conn = bus::connection(Bus::System).await?;
            let opts: HashMap<&str, Value> = HashMap::new();
            let method = if eject { "Eject" } else { "PowerOff" };
            conn.call_method(Some(UDISKS), drive.as_str(), Some(DRIVE), method, &(opts,))
                .await
                .map(drop)
        },
        move |r| done(r.map_err(|e| error_text(&e))),
    )
    .detach();
}

/// Free and total bytes of the filesystem mounted at `dir`.
// `c_ulong` and `fsblkcnt_t` are narrower than `u64` on 32-bit targets.
#[allow(clippy::useless_conversion)]
pub fn free_space(dir: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(dir).ok()?;
    // SAFETY: `c` is a valid C string and `s` is a properly sized,
    // writable statvfs buffer for the duration of the call.
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(c.as_ptr(), s.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it filled the buffer.
    let s = unsafe { s.assume_init() };
    let unit = u64::from(s.f_frsize);
    Some((u64::from(s.f_bavail) * unit, u64::from(s.f_blocks) * unit))
}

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

fn boolean(m: &Props, k: &str) -> Option<bool> {
    match *value(m, k)? {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

fn uint64(m: &Props, k: &str) -> Option<u64> {
    match *value(m, k)? {
        Value::U64(x) => Some(x),
        Value::U32(x) => Some(x.into()),
        _ => None,
    }
}

fn path(m: &Props, k: &str) -> Option<String> {
    match value(m, k)? {
        Value::ObjectPath(p) if p.as_str() == "/" => Some(String::new()),
        Value::ObjectPath(p) => Some(p.to_string()),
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

/// A NUL-terminated byte string (UDisks' `ay` paths) as text.
fn cstr(mut b: Vec<u8>) -> String {
    if let Some(i) = b.iter().position(|&c| c == 0) {
        b.truncate(i);
    }
    String::from_utf8_lossy(&b).into_owned()
}
