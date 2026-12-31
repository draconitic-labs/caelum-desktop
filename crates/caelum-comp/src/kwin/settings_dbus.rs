//! System Settings under Caelum, the D-Bus side: the objects of
//! `org.kde.KWin` the Virtual Desktops, Mouse and Touchpad pages call
//! (kwin `dbusinterface.h` `VirtualDesktopManagerDBusInterface`,
//! `backends/libinput/connection.cpp`, `device.h`; the pages:
//! plasma-desktop `kcms/desktop`, `kcms/libkwindevices`, `kcms/mouse`,
//! `kcms/touchpad`).
//!
//! The thread keeps a [`Mirror`] of what the pages read, from the main
//! loop's snapshots (`settings.rs`). Edits go to the main loop as
//! [`SettingsCall::Write`], which answers with the new state; the mirror
//! takes it and the KWin signals for what changed go out. The same state
//! also comes through the update channel, possibly late: snapshots are
//! numbered, and an older one never replaces a newer, so what a page reads
//! after an edit returns is that edit's state (as from KWin).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use smithay::reexports::calloop::channel::Sender;
use zbus::fdo;
use zbus::message::Header;
use zbus::names::{InterfaceName, MemberName};
use zbus::object_server::{DispatchResult2, Interface, SignalEmitter};
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, ObjectServer};

use super::dbus::Call;
use super::desktops::{Desktops, Edit};
use super::devices::{self, InputDevice};
use super::settings::{SettingsCall, Snapshot};
use super::sync::Change;
use crate::wm::desktops::DesktopEdit;

pub const DESKTOPS_PATH: &str = "/VirtualDesktopManager";
pub const DEVICES_PATH: &str = "/org/kde/KWin/InputDevice";

/// What the pages read.
#[derive(Default)]
pub struct Mirror {
    pub desktops: Desktops,
    pub input: caelum_config::Input,
    pub devices: Vec<InputDevice>,
    /// The snapshots the desktops and the input settings came from
    /// ([`Snapshot::seq`]). Edits answer with one of the two parts; the
    /// devices come only from the update loop, in order.
    desktops_seq: u64,
    input_seq: u64,
    turn: Turn,
}

pub type Shared = Arc<Mutex<Mirror>>;

fn lock(m: &Shared) -> MutexGuard<'_, Mirror> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The desktops' turn. A desktop edit holds it from its change to the
/// mirror until its answer is in, and the update loop takes it for each
/// snapshot: a snapshot made before the edit cannot undo it halfway,
/// with the ids the edit gave its desktops.
#[derive(Clone)]
struct Turn(async_channel::Sender<()>, async_channel::Receiver<()>);

impl Default for Turn {
    fn default() -> Turn {
        let (tx, rx) = async_channel::bounded(1);
        let _ = tx.try_send(());
        Turn(tx, rx)
    }
}

/// Gives the turn back when dropped.
struct TurnHeld(async_channel::Sender<()>);

impl Drop for TurnHeld {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

/// Waits for the desktops' turn.
async fn turn(mirror: &Shared) -> TurnHeld {
    let Turn(tx, rx) = lock(mirror).turn.clone();
    // Never closed: `tx` is a sender.
    let _ = rx.recv().await;
    TurnHeld(tx)
}

/// What a snapshot changed, as KWin signals it. The desktops' values are
/// read when the signal goes out ([`desktops_signal`]), so a signal sent
/// after a later edit carries that edit's value, as the property does.
#[derive(Debug, PartialEq)]
enum Note {
    Count,
    Rows,
    Current,
    Desktops,
    DeviceAdded(String),
    DeviceRemoved(String),
}

impl Mirror {
    /// Takes `s` (its desktops and input settings only when no newer
    /// snapshot brought them); what changed. Applying the same snapshot
    /// twice changes nothing the second time.
    fn apply(&mut self, s: &Snapshot) -> Vec<Note> {
        let mut notes = self.take_desktops(s);
        self.take_input(s);
        let had: Vec<&str> = self.devices.iter().map(|d| d.sys_name.as_str()).collect();
        let has: Vec<&str> = s.devices.iter().map(|d| d.sys_name.as_str()).collect();
        for n in has.iter().filter(|n| !had.contains(n)) {
            notes.push(Note::DeviceAdded((*n).to_owned()));
        }
        for n in had.iter().filter(|n| !has.contains(n)) {
            notes.push(Note::DeviceRemoved((*n).to_owned()));
        }
        self.devices = s.devices.clone();
        notes
    }

    /// Takes `s`'s desktops unless they come from an older snapshot than
    /// the mirror's; what changed.
    fn take_desktops(&mut self, s: &Snapshot) -> Vec<Note> {
        let mut notes = Vec::new();
        if s.seq < self.desktops_seq {
            return notes;
        }
        self.desktops_seq = s.seq;
        let d = &mut self.desktops;
        let (count, rows, current) = (d.count(), d.rows, d.current_id());
        if d.names != s.names {
            d.set_names(&s.names);
            notes.push(Note::Desktops);
        }
        d.rows = s.rows;
        d.current = s.current.min(d.count().saturating_sub(1));
        if d.count() != count {
            notes.push(Note::Count);
        }
        if d.rows != rows {
            notes.push(Note::Rows);
        }
        if d.current_id() != current {
            notes.push(Note::Current);
        }
        notes
    }

    /// Takes `s`'s input settings unless they come from an older snapshot
    /// than the mirror's.
    fn take_input(&mut self, s: &Snapshot) {
        if s.seq >= self.input_seq {
            self.input = s.input.clone();
            self.input_seq = s.seq;
        }
    }
}

/// KWin's signal for a desktops note (device notes are not theirs), with
/// the mirror's value now.
async fn desktops_signal(e: &SignalEmitter<'_>, mirror: &Shared, note: Note) -> zbus::Result<()> {
    match note {
        Note::Count => {
            let n = lock(mirror).desktops.count();
            VirtualDesktops::count_changed(e, n).await
        }
        Note::Rows => {
            let r = lock(mirror).desktops.rows.max(1);
            VirtualDesktops::rows_changed(e, r).await
        }
        Note::Current => {
            let id = lock(mirror).desktops.current_id();
            VirtualDesktops::current_changed(e, &id).await
        }
        Note::Desktops => {
            let list = lock(mirror).desktops.list();
            VirtualDesktops::desktops_changed(e, list).await
        }
        Note::DeviceAdded(_) | Note::DeviceRemoved(_) => Ok(()),
    }
}

/// The main loop's answer to an edit.
async fn write(
    calls: &Sender<Call>,
    changes: Vec<Change>,
    edit: Option<DesktopEdit>,
) -> fdo::Result<Snapshot> {
    let (reply, answer) = async_channel::bounded(1);
    let gone = || fdo::Error::Failed("the compositor is not answering".into());
    calls
        .send(Call::Settings(SettingsCall::Write {
            changes,
            edit,
            reply,
        }))
        .map_err(|_| gone())?;
    answer.recv().await.map_err(|_| gone())?.map_err(fdo::Error::Failed)
}

/// The config change for a desktop edit, and the window move it asks for.
fn desktop_change(edit: &Edit) -> (Change, Option<DesktopEdit>) {
    let names = |n: &[String]| Change {
        path: vec!["windows".into(), "desktops".into()],
        value: Some(toml::Value::Array(
            n.iter().cloned().map(toml::Value::String).collect(),
        )),
    };
    match edit {
        Edit::Names(n) => (names(n), None),
        Edit::Insert { index, names: n } => {
            (names(n), Some(DesktopEdit::Insert { index: *index }))
        }
        Edit::Remove { index, names: n } => {
            (names(n), Some(DesktopEdit::Remove { index: *index }))
        }
        Edit::Rows(r) => (
            Change {
                path: vec!["windows".into(), "desktop_rows".into()],
                value: Some(toml::Value::Integer(i64::from(*r))),
            },
            None,
        ),
    }
}

/// `org.kde.KWin.VirtualDesktopManager` on `/VirtualDesktopManager`.
pub struct VirtualDesktops {
    pub mirror: Shared,
    pub calls: Sender<Call>,
}

impl VirtualDesktops {
    /// Applies `edit`, already made in the mirror (`before` is the mirror's
    /// desktops before it) by a caller holding the desktops' turn: written,
    /// and the answer's desktops taken (with signals for whatever else
    /// changed in them), or the mirror goes back.
    async fn commit(
        &self,
        edit: &Edit,
        before: Desktops,
        emitter: &SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let (change, moves) = desktop_change(edit);
        match write(&self.calls, vec![change], moves).await {
            Ok(snap) => {
                let notes = lock(&self.mirror).take_desktops(&snap);
                for note in notes {
                    if let Err(e) = desktops_signal(emitter, &self.mirror, note).await {
                        tracing::debug!("desktops signal: {e}");
                    }
                }
                Ok(())
            }
            Err(e) => {
                lock(&self.mirror).desktops = before;
                Err(e)
            }
        }
    }
}

#[zbus::interface(name = "org.kde.KWin.VirtualDesktopManager")]
impl VirtualDesktops {
    #[zbus(property(emits_changed_signal = "false"), name = "count")]
    fn count(&self) -> u32 {
        lock(&self.mirror).desktops.count()
    }

    #[zbus(property(emits_changed_signal = "false"), name = "rows")]
    fn rows(&self) -> u32 {
        lock(&self.mirror).desktops.rows.max(1)
    }

    #[zbus(property, name = "rows")]
    async fn set_rows(
        &mut self,
        rows: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let _turn = turn(&self.mirror).await;
        let (before, r) = {
            let m = lock(&self.mirror);
            (m.desktops.clone(), rows.clamp(1, m.desktops.count().max(1)))
        };
        if r == before.rows.max(1) {
            return Ok(());
        }
        lock(&self.mirror).desktops.rows = r;
        self.commit(&Edit::Rows(r), before, &emitter).await?;
        let _ = Self::rows_changed(&emitter, r).await;
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "false"), name = "current")]
    fn current(&self) -> String {
        lock(&self.mirror).desktops.current_id()
    }

    #[zbus(property, name = "current")]
    fn set_current(&mut self, id: String) {
        if let Some(i) = lock(&self.mirror).desktops.index_of(&id) {
            let _ = self
                .calls
                .send(Call::Settings(SettingsCall::Switch(i as u32)));
        }
    }

    /// Caelum's desktops do not wrap around (KWin's `RollOverDesktops` off).
    #[zbus(property(emits_changed_signal = "false"), name = "navigationWrappingAround")]
    fn navigation_wrapping_around(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "false"), name = "desktops")]
    fn desktops(&self) -> Vec<(u32, String, String)> {
        lock(&self.mirror).desktops.list()
    }

    /// KWin clamps the position to the count and names an unnamed desktop
    /// "Desktop N".
    #[zbus(name = "createDesktop")]
    async fn create_desktop(
        &self,
        position: u32,
        name: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let _turn = turn(&self.mirror).await;
        let (before, made) = {
            let mut m = lock(&self.mirror);
            let before = m.desktops.clone();
            (before, m.desktops.create(position, &name))
        };
        let Some((edit, id)) = made else {
            return Ok(());
        };
        self.commit(&edit, before, &emitter).await?;
        let (data, count, list) = {
            let m = lock(&self.mirror);
            let i = m.desktops.index_of(&id).unwrap_or(0);
            (m.desktops.data(i), m.desktops.count(), m.desktops.list())
        };
        let _ = Self::desktop_created(&emitter, &id, data).await;
        let _ = Self::count_changed(&emitter, count).await;
        let _ = Self::desktops_changed(&emitter, list).await;
        Ok(())
    }

    /// Never the last one (KWin).
    #[zbus(name = "removeDesktop")]
    async fn remove_desktop(
        &self,
        id: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let _turn = turn(&self.mirror).await;
        let (before, edit) = {
            let mut m = lock(&self.mirror);
            let before = m.desktops.clone();
            (before, m.desktops.remove(&id))
        };
        let Some(edit) = edit else {
            return Ok(());
        };
        self.commit(&edit, before, &emitter).await?;
        let (count, list) = {
            let m = lock(&self.mirror);
            (m.desktops.count(), m.desktops.list())
        };
        let _ = Self::desktop_removed(&emitter, &id).await;
        let _ = Self::count_changed(&emitter, count).await;
        let _ = Self::desktops_changed(&emitter, list).await;
        Ok(())
    }

    #[zbus(name = "setDesktopName")]
    async fn set_desktop_name(
        &self,
        id: String,
        name: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let _turn = turn(&self.mirror).await;
        let (before, edit) = {
            let mut m = lock(&self.mirror);
            let before = m.desktops.clone();
            (before, m.desktops.rename(&id, &name))
        };
        let Some(edit) = edit else {
            return Ok(());
        };
        self.commit(&edit, before, &emitter).await?;
        let (data, list) = {
            let m = lock(&self.mirror);
            let i = m.desktops.index_of(&id).unwrap_or(0);
            (m.desktops.data(i), m.desktops.list())
        };
        let _ = Self::desktop_data_changed(&emitter, &id, data).await;
        let _ = Self::desktops_changed(&emitter, list).await;
        Ok(())
    }

    #[zbus(signal, name = "countChanged")]
    async fn count_changed(e: &SignalEmitter<'_>, count: u32) -> zbus::Result<()>;

    #[zbus(signal, name = "rowsChanged")]
    async fn rows_changed(e: &SignalEmitter<'_>, rows: u32) -> zbus::Result<()>;

    #[zbus(signal, name = "currentChanged")]
    async fn current_changed(e: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;

    #[zbus(signal, name = "desktopsChanged")]
    async fn desktops_changed(
        e: &SignalEmitter<'_>,
        desktops: Vec<(u32, String, String)>,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "desktopDataChanged")]
    async fn desktop_data_changed(
        e: &SignalEmitter<'_>,
        id: &str,
        desktop: (u32, String, String),
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "desktopCreated")]
    async fn desktop_created(
        e: &SignalEmitter<'_>,
        id: &str,
        desktop: (u32, String, String),
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "desktopRemoved")]
    async fn desktop_removed(e: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;

    #[zbus(signal, name = "navigationWrappingAroundChanged")]
    async fn navigation_wrapping_around_changed(
        e: &SignalEmitter<'_>,
        wraps: bool,
    ) -> zbus::Result<()>;
}

/// `org.kde.KWin.InputDeviceManager` on `/org/kde/KWin/InputDevice`.
pub struct DeviceManager {
    pub mirror: Shared,
}

#[zbus::interface(name = "org.kde.KWin.InputDeviceManager")]
impl DeviceManager {
    #[zbus(property(emits_changed_signal = "false"), name = "devicesSysNames")]
    fn devices_sys_names(&self) -> Vec<String> {
        lock(&self.mirror)
            .devices
            .iter()
            .map(|d| d.sys_name.clone())
            .collect()
    }

    #[zbus(name = "ListPointers")]
    fn list_pointers(&self) -> Vec<String> {
        devices::listed(&lock(&self.mirror).devices, "pointer")
    }

    #[zbus(name = "ListKeyboards")]
    fn list_keyboards(&self) -> Vec<String> {
        devices::listed(&lock(&self.mirror).devices, "keyboard")
    }

    #[zbus(name = "ListTouch")]
    fn list_touch(&self) -> Vec<String> {
        devices::listed(&lock(&self.mirror).devices, "touch")
    }

    #[zbus(signal, name = "deviceAdded")]
    async fn device_added(e: &SignalEmitter<'_>, sys_name: &str) -> zbus::Result<()>;

    #[zbus(signal, name = "deviceRemoved")]
    async fn device_removed(e: &SignalEmitter<'_>, sys_name: &str) -> zbus::Result<()>;
}

/// `org.kde.KWin.InputDevice` on `/org/kde/KWin/InputDevice/<sysName>`.
/// Its properties are the device's (`devices.rs`), so the interface is
/// written out here rather than declared.
pub struct Device {
    pub sys_name: String,
    pub mirror: Shared,
    pub calls: Sender<Call>,
}

impl Device {
    fn current(&self) -> Option<(InputDevice, caelum_config::Input)> {
        let m = lock(&self.mirror);
        let d = m.devices.iter().find(|d| d.sys_name == self.sys_name)?;
        Some((d.clone(), m.input.clone()))
    }
}

#[zbus::export::async_trait::async_trait]
impl Interface for Device {
    fn name() -> InterfaceName<'static> {
        InterfaceName::from_static_str_unchecked("org.kde.KWin.InputDevice")
    }

    async fn get(
        &self,
        property_name: &str,
        _server: &ObjectServer,
        _connection: &Connection,
        _header: Option<&Header<'_>>,
        _emitter: &SignalEmitter<'_>,
    ) -> Option<fdo::Result<OwnedValue>> {
        let (d, input) = self.current()?;
        devices::properties(&d, &input)
            .remove(property_name)
            .map(Ok)
    }

    async fn get_all(
        &self,
        _server: &ObjectServer,
        _connection: &Connection,
        _header: Option<&Header<'_>>,
        _emitter: &SignalEmitter<'_>,
    ) -> fdo::Result<HashMap<String, OwnedValue>> {
        let (d, input) = self
            .current()
            .ok_or_else(|| fdo::Error::UnknownObject(self.sys_name.clone()))?;
        Ok(devices::properties(&d, &input))
    }

    async fn set_mut(
        &mut self,
        property_name: &str,
        value: &Value<'_>,
        _server: &ObjectServer,
        _connection: &Connection,
        _header: Option<&Header<'_>>,
        _emitter: &SignalEmitter<'_>,
    ) -> Option<fdo::Result<()>> {
        let (d, input) = self.current()?;
        if !d.properties.contains_key(property_name) {
            return None;
        }
        let changes = match devices::set(&input, devices::kind(&d), property_name, value) {
            Ok(c) => c,
            Err(e) => return Some(Err(fdo::Error::NotSupported(e))),
        };
        if changes.is_empty() {
            return Some(Ok(()));
        }
        Some(write(&self.calls, changes, None).await.map(|snap| {
            // Only the settings: desktop and device changes in the
            // snapshot are signalled by the update loop.
            lock(&self.mirror).take_input(&snap);
        }))
    }

    fn call<'call>(
        &'call self,
        _server: &'call ObjectServer,
        _connection: &'call Connection,
        _msg: &'call zbus::Message,
        _name: MemberName<'call>,
    ) -> DispatchResult2<'call> {
        DispatchResult2::NotFound
    }

    fn call_mut<'call>(
        &'call mut self,
        _server: &'call ObjectServer,
        _connection: &'call Connection,
        _msg: &'call zbus::Message,
        _name: MemberName<'call>,
    ) -> DispatchResult2<'call> {
        DispatchResult2::NotFound
    }

    fn introspect_to_writer(&self, writer: &mut dyn std::fmt::Write, level: usize) {
        let pad = " ".repeat(level);
        let _ = writeln!(writer, "{pad}<interface name=\"org.kde.KWin.InputDevice\">");
        if let Some((d, _)) = self.current() {
            let mut props = devices::signatures(&d);
            props.sort();
            for (name, sig) in props {
                let _ = writeln!(
                    writer,
                    "{pad}  <property name=\"{name}\" type=\"{sig}\" access=\"readwrite\"/>"
                );
            }
        }
        let _ = writeln!(writer, "{pad}</interface>");
    }
}

/// The current desktop for `/KWin`'s `currentDesktop` (1-based, as KWin).
pub fn current_desktop(mirror: &Shared) -> i32 {
    lock(mirror).desktops.current as i32 + 1
}

/// `/KWin`'s `setCurrentDesktop` (1-based), `nextDesktop`,
/// `previousDesktop` (`step`: +1, -1; no wrap-around).
pub fn switch_desktop(mirror: &Shared, calls: &Sender<Call>, to: Option<i32>, step: i32) -> bool {
    let (count, current) = {
        let m = lock(mirror);
        (m.desktops.count() as i32, m.desktops.current as i32)
    };
    let target = to.map_or(current + step, |n| n - 1);
    if !(0..count).contains(&target) {
        return false;
    }
    calls
        .send(Call::Settings(SettingsCall::Switch(target as u32)))
        .is_ok()
}

/// `/KWin`'s `reconfigure`: Plasma's files are read again, then this
/// returns.
pub async fn reconfigure(calls: &Sender<Call>) {
    let (reply, done) = async_channel::bounded(1);
    if calls
        .send(Call::Settings(SettingsCall::Reconfigure(reply)))
        .is_ok()
    {
        let _ = done.recv().await;
    }
}

/// Serves the settings objects: takes each snapshot from the main loop,
/// adds and removes device objects, and sends KWin's signals for what
/// changed. Runs until the main loop goes away.
pub async fn run(
    conn: &Connection,
    mirror: Shared,
    calls: Sender<Call>,
    updates: async_channel::Receiver<Snapshot>,
) {
    let server = conn.object_server();
    while let Ok(snap) = updates.recv().await {
        let notes = {
            let _turn = turn(&mirror).await;
            lock(&mirror).apply(&snap)
        };
        for note in notes {
            let r = match note {
                Note::DeviceAdded(sys) => {
                    let device = Device {
                        sys_name: sys.clone(),
                        mirror: mirror.clone(),
                        calls: calls.clone(),
                    };
                    let path = format!("{DEVICES_PATH}/{sys}");
                    let _ = server.at(path, device).await;
                    match server.interface::<_, DeviceManager>(DEVICES_PATH).await {
                        Ok(i) => DeviceManager::device_added(i.signal_emitter(), &sys).await,
                        Err(e) => Err(e),
                    }
                }
                Note::DeviceRemoved(sys) => {
                    let path = format!("{DEVICES_PATH}/{sys}");
                    let _ = server.remove::<Device, _>(path).await;
                    match server.interface::<_, DeviceManager>(DEVICES_PATH).await {
                        Ok(i) => DeviceManager::device_removed(i.signal_emitter(), &sys).await,
                        Err(e) => Err(e),
                    }
                }
                note => match server.interface::<_, VirtualDesktops>(DESKTOPS_PATH).await {
                    Ok(i) => desktops_signal(i.signal_emitter(), &mirror, note).await,
                    Err(e) => Err(e),
                },
            };
            if let Err(e) = r {
                tracing::debug!("settings signal: {e}");
            }
        }
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(names: &[&str], current: u32, devices: &[&str]) -> Snapshot {
        Snapshot {
            seq: 0,
            names: names.iter().map(|s| s.to_string()).collect(),
            rows: 1,
            current,
            input: Default::default(),
            devices: devices
                .iter()
                .map(|s| InputDevice {
                    sys_name: s.to_string(),
                    properties: Default::default(),
                })
                .collect(),
        }
    }

    #[test]
    fn mirror_notes_once() {
        let mut m = Mirror::default();
        let s = snap(&["A", "B"], 1, &["event3"]);
        let notes = m.apply(&s);
        assert!(notes.contains(&Note::Desktops));
        assert!(notes.contains(&Note::Count));
        assert_eq!(m.desktops.count(), 2);
        assert!(notes.contains(&Note::DeviceAdded("event3".into())));
        assert!(notes.contains(&Note::Current));
        assert_eq!(m.desktops.current_id(), m.desktops.ids[1]);
        // The same snapshot again: nothing.
        assert!(m.apply(&s).is_empty());
        // A rename keeps the ids; a device goes.
        let ids = m.desktops.ids.clone();
        let notes = m.apply(&snap(&["A", "Mail"], 1, &[]));
        assert_eq!(
            notes,
            vec![Note::Desktops, Note::DeviceRemoved("event3".into())]
        );
        assert_eq!(m.desktops.ids, ids);
    }

    /// The test run that failed: the slider's state reached the update
    /// loop after createDesktop's answer. An older snapshot changes
    /// neither the desktops nor the input settings; a newer one does.
    #[test]
    fn older_snapshots_change_nothing() {
        let at = |seq, names: &[&str], accel| {
            let mut s = snap(names, 0, &["event7"]);
            s.seq = seq;
            s.input.pointer.accel_speed = accel;
            s
        };
        let mut m = Mirror::default();
        m.apply(&at(1, &["One"], -0.25));
        // The slider's answer: the input settings only.
        m.take_input(&at(2, &["One"], 0.5));
        // createDesktop: the edit in the mirror, then its answer.
        let (_, id) = m.desktops.create(1, "Two").unwrap();
        assert!(m.take_desktops(&at(3, &["One", "Two"], 0.5)).is_empty());
        // The update loop's copies of 2 and 1, late.
        assert!(m.apply(&at(2, &["One"], 0.5)).is_empty());
        m.take_input(&at(1, &["One"], -0.25));
        assert_eq!(m.desktops.count(), 2);
        assert_eq!(m.desktops.index_of(&id), Some(1));
        assert_eq!(m.input.pointer.accel_speed, 0.5);
        // Its copy of 3 changes nothing; a later removal does.
        assert!(m.apply(&at(3, &["One", "Two"], 0.5)).is_empty());
        let notes = m.apply(&at(4, &["One"], 0.5));
        assert_eq!(notes, vec![Note::Desktops, Note::Count]);
        assert_eq!(m.desktops.count(), 1);
    }
}

/// The objects on a private bus, driven as the Mouse and Virtual Desktops
/// pages drive them, with a stand-in main loop that writes a config text.
#[cfg(test)]
mod bus {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;
    use std::time::Duration;

    use smithay::reexports::calloop::EventLoop;
    use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};
    use toml_edit::DocumentMut;
    use zbus::export::futures_core::Stream;
    use zbus::zvariant::{OwnedValue, Value};
    use zbus::{MatchRule, Message, MessageStream};

    use super::*;
    use crate::kwin::sync;
    use caelum_sysui::testbus::{self, PrivateBus};

    const DEV: &str = "/org/kde/KWin/InputDevice/event7";
    const DEV_IFACE: &str = "org.kde.KWin.InputDevice";
    const MGR_IFACE: &str = "org.kde.KWin.InputDeviceManager";
    const VDM_IFACE: &str = "org.kde.KWin.VirtualDesktopManager";
    const PROPS: &str = "org.freedesktop.DBus.Properties";

    /// dbus-daemon with no service directories (nothing is activated), on
    /// an abstract socket; it ends with the test, killed outright too.
    fn bus() -> PrivateBus {
        let dir = std::path::PathBuf::from(std::env::var("HOME").expect("HOME"))
            .join(".cache/caelum-comp-test/settings-bus");
        PrivateBus::start(&dir).expect("dbus-daemon")
    }

    /// Run by `a_killed_test_leaves_no_bus` only.
    #[test]
    fn bus_victim() {
        if let Some(how) = testbus::victim() {
            let bus = bus();
            testbus::victim_ready(&how, &[bus.dir()]);
        }
    }

    /// The bus ends with its test however the test ends: a panic, or the
    /// test binary killed outright.
    #[test]
    fn a_killed_test_leaves_no_bus() {
        for how in ["panic", "kill"] {
            let left = testbus::left_after_killing(concat!(module_path!(), "::bus_victim"), how);
            assert!(left.is_empty(), "{how}: left {left:?}");
        }
    }

    fn mouse() -> InputDevice {
        let props = serde_json::json!({
            "name": "Stand-in Mouse", "sysName": "event7", "pointer": true, "keyboard": false,
            "touchpad": false, "touch": false, "vendor": 1133, "product": 49271,
            "supportedButtons": 7, "leftHanded": false, "naturalScroll": false,
            "pointerAcceleration": 0.0, "pointerAccelerationProfileFlat": false,
            "pointerAccelerationProfileAdaptive": true, "scrollFactor": 1.0,
            "enabled": true, "supportsDisableEvents": true,
        });
        InputDevice {
            sys_name: "event7".into(),
            properties: props.as_object().unwrap().clone(),
        }
    }

    /// The state of `text`, numbered in the order made, as the main loop
    /// numbers its snapshots.
    fn snapshot(text: &str, devices: &[InputDevice]) -> Snapshot {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let c = caelum_config::Config::from_toml(text).unwrap();
        Snapshot {
            seq: SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            names: c.windows.desktops,
            rows: c.windows.desktop_rows,
            current: 0,
            input: c.input,
            devices: devices.to_vec(),
        }
    }

    /// The main loop's side: an edit is written into the config text and
    /// answered with the new snapshot, which also goes to the update
    /// channel (as `kwin_settings_changed` after the reload). That copy
    /// arrives late, as from a busy update loop: during the next edit,
    /// 50 ms before that edit's answer.
    fn stand_in(
        config: &str,
        devices: Vec<InputDevice>,
        updates: async_channel::Sender<Snapshot>,
    ) -> (Sender<Call>, Shared, Arc<Mutex<String>>) {
        let text = Arc::new(Mutex::new(config.to_owned()));
        let (tx, rx) = channel::channel::<Call>();
        let shared = text.clone();
        std::thread::spawn(move || {
            let mut ev: EventLoop<bool> = EventLoop::try_new().unwrap();
            let mut late: Option<Snapshot> = None;
            let inserted = ev.handle().insert_source(rx, move |e, _, closed| match e {
                ChannelEvent::Msg(Call::Settings(SettingsCall::Write { changes, reply, .. })) => {
                    if let Some(s) = late.take() {
                        let _ = updates.try_send(s);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let mut t = shared.lock().unwrap();
                    let mut doc: DocumentMut = t.parse().unwrap();
                    sync::apply(&mut doc, &changes).unwrap();
                    *t = doc.to_string();
                    let s = snapshot(&t, &devices);
                    late = Some(s.clone());
                    let _ = reply.try_send(Ok(s));
                }
                ChannelEvent::Msg(_) => {}
                ChannelEvent::Closed => *closed = true,
            });
            assert!(inserted.is_ok());
            let mut closed = false;
            while !closed {
                ev.dispatch(Some(Duration::from_millis(50)), &mut closed)
                    .unwrap();
            }
        });
        (tx, Shared::default(), text)
    }

    /// The next message of `s`, or `None` after 5 s.
    async fn next(s: &mut MessageStream) -> Option<Message> {
        let mut timer = async_io::Timer::after(Duration::from_secs(5));
        std::future::poll_fn(|cx| {
            if let Poll::Ready(m) = Pin::new(&mut *s).poll_next(cx) {
                return Poll::Ready(m.and_then(Result::ok));
            }
            if Pin::new(&mut timer).poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    }

    async fn call<B>(c: &Connection, path: &str, iface: &str, method: &str, body: &B) -> zbus::Result<Message>
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        c.call_method(Some("org.kde.KWin"), path, Some(iface), method, body)
            .await
    }

    async fn get_all(c: &Connection, path: &str, iface: &str) -> HashMap<String, OwnedValue> {
        let r = call(c, path, PROPS, "GetAll", &iface).await.unwrap();
        r.body().deserialize().unwrap()
    }

    fn member(m: &Message) -> String {
        m.header().member().map(|n| n.to_string()).unwrap_or_default()
    }

    #[test]
    fn pages_over_the_bus() {
        let bus = bus();
        async_io::block_on(async {
            let start = "[input.pointer]\naccel_speed = -0.25\n\n[windows]\n# mine\ndesktops = [\"One\"]\n";
            let (up_tx, up_rx) = async_channel::unbounded();
            let (calls, mirror, text) = stand_in(start, vec![mouse()], up_tx.clone());
            let server = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .serve_at(
                    DESKTOPS_PATH,
                    VirtualDesktops {
                        mirror: mirror.clone(),
                        calls: calls.clone(),
                    },
                )
                .unwrap()
                .serve_at(
                    DEVICES_PATH,
                    DeviceManager {
                        mirror: mirror.clone(),
                    },
                )
                .unwrap()
                .name("org.kde.KWin")
                .unwrap()
                .build()
                .await
                .unwrap();
            let c = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .path(DEVICES_PATH)
                .unwrap()
                .build();
            let mut signals = MessageStream::for_match_rule(rule, &c, None).await.unwrap();
            {
                let (server, mirror, calls) = (server.clone(), mirror.clone(), calls.clone());
                std::thread::spawn(move || async_io::block_on(run(&server, mirror, calls, up_rx)));
            }
            let first = snapshot(start, &[mouse()]);
            up_tx.send(first).await.unwrap();

            // The Mouse page: the list, then every property of the device.
            let added = next(&mut signals).await.expect("deviceAdded");
            assert_eq!(member(&added), "deviceAdded");
            assert_eq!(added.body().deserialize::<String>().unwrap(), "event7");
            let r = call(&c, DEVICES_PATH, MGR_IFACE, "ListPointers", &()).await.unwrap();
            assert_eq!(r.body().deserialize::<Vec<String>>().unwrap(), vec!["event7"]);
            let r = call(&c, DEVICES_PATH, MGR_IFACE, "ListTouch", &()).await.unwrap();
            assert!(r.body().deserialize::<Vec<String>>().unwrap().is_empty());
            let all = get_all(&c, DEV, DEV_IFACE).await;
            assert_eq!(
                String::try_from(all["name"].try_clone().unwrap()).unwrap(),
                "Stand-in Mouse"
            );
            assert_eq!(f64::try_from(&all["pointerAcceleration"]).unwrap(), -0.25);

            // The slider: written to the config, read back.
            call(&c, DEV, PROPS, "Set", &(DEV_IFACE, "pointerAcceleration", Value::from(0.5f64)))
                .await
                .unwrap();
            let p = caelum_config::Config::from_toml(&text.lock().unwrap().clone())
                .unwrap()
                .input
                .pointer;
            assert_eq!(p.accel_speed, 0.5);
            let all = get_all(&c, DEV, DEV_IFACE).await;
            assert_eq!(f64::try_from(&all["pointerAcceleration"]).unwrap(), 0.5);
            // Not a Caelum setting: refused by name.
            let e = call(&c, DEV, PROPS, "Set", &(DEV_IFACE, "enabled", Value::from(false)))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("NotSupported"), "{e}");

            // The Virtual Desktops page adds one after the first, while the
            // update loop still brings the slider's older state.
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .path(DESKTOPS_PATH)
                .unwrap()
                .build();
            let mut desktop_signals = MessageStream::for_match_rule(rule, &c, None).await.unwrap();
            call(&c, DESKTOPS_PATH, VDM_IFACE, "createDesktop", &(1u32, "Two"))
                .await
                .unwrap();
            let t = text.lock().unwrap().clone();
            assert!(t.contains("# mine\ndesktops = [\"One\", \"Two\"]"), "{t}");
            let r = call(&c, DESKTOPS_PATH, PROPS, "Get", &(VDM_IFACE, "count")).await.unwrap();
            let count: OwnedValue = r.body().deserialize().unwrap();
            assert_eq!(u32::try_from(&count).unwrap(), 2);
            // Signals up to desktopCreated: no count went back, and the new
            // desktop's id is the one listed.
            let created = loop {
                let m = next(&mut desktop_signals).await.expect("desktopCreated");
                match member(&m).as_str() {
                    "desktopCreated" => break m,
                    "countChanged" => {
                        assert_eq!(m.body().deserialize::<u32>().unwrap(), 2, "count went back")
                    }
                    _ => {}
                }
            };
            let (id, desktop): (String, (u32, String, String)) =
                created.body().deserialize().unwrap();
            assert_eq!(desktop, (1, id.clone(), "Two".to_owned()));
            let listed = lock(&mirror).desktops.list();
            assert_eq!(listed[1], desktop, "{listed:?}");

            // The mouse is unplugged.
            let now = snapshot(&t, &[]);
            up_tx.send(now).await.unwrap();
            let gone = next(&mut signals).await.expect("deviceRemoved");
            assert_eq!(member(&gone), "deviceRemoved");
            assert!(call(&c, DEV, PROPS, "GetAll", &DEV_IFACE).await.is_err());
        });
        drop(bus);
    }
}
