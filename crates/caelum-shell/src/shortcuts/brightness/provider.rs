//! The Display page's brightness for DDC/CI monitors, as powerdevil gives
//! it to KWin: one
//! `kde_external_brightness_device_v1` per display the brightness model
//! knows ([`Shown`]): its EDID, so the compositor finds its output, the
//! VCP maximum, and the value of its level. The compositor's
//! `requested_brightness` goes to the model ([`Handle::request`]), whose
//! writer also serves the keys, so the page and the keys share one level
//! and one writer; the levels the keys set go back as observed values.

use std::sync::{Arc, Mutex, MutexGuard};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

use super::{Handle, Shown};

/// Generated from the compositor's copy of
/// `kde-external-brightness-v1.xml` (plasma-wayland-protocols 1.23.0,
/// MIT-CMU; version 3).
#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    unused_variables,
    missing_docs,
    clippy::all,
    clippy::pedantic
)]
mod proto {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!(
            "../caelum-comp/protocols/kde-external-brightness-v1.xml"
        );
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!(
        "../caelum-comp/protocols/kde-external-brightness-v1.xml"
    );
}

use proto::kde_external_brightness_device_v1::{self as device_v1, KdeExternalBrightnessDeviceV1};
use proto::kde_external_brightness_v1::KdeExternalBrightnessV1;

/// A registered display: what the compositor was last told or asked.
struct Device {
    shown: Shown,
    proxy: KdeExternalBrightnessDeviceV1,
    value: u16,
}

struct Devices {
    conn: Connection,
    qh: QueueHandle<App>,
    manager: KdeExternalBrightnessV1,
    list: Vec<Device>,
}

fn lock(d: &Mutex<Devices>) -> MutexGuard<'_, Devices> {
    d.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the registered devices need to become `shown`: the names to
/// drop (gone, or another monitor now), the displays to add, and the
/// values to report.
fn plan(had: &[(Shown, u16)], shown: &[Shown]) -> (Vec<String>, Vec<Shown>, Vec<(String, u16)>) {
    let same = |a: &Shown, b: &Shown| a.name == b.name && a.edid == b.edid && a.vmax == b.vmax;
    let drop = had
        .iter()
        .filter(|(h, _)| !shown.iter().any(|s| same(h, s)))
        .map(|(h, _)| h.name.clone())
        .collect::<Vec<_>>();
    // Never an empty EDID: it would match every output.
    let add = shown
        .iter()
        .filter(|s| {
            s.edid.len() >= 128
                && (drop.contains(&s.name) || !had.iter().any(|(h, _)| h.name == s.name))
        })
        .cloned()
        .collect();
    let report = shown
        .iter()
        .filter_map(|s| {
            let (_, value) = had.iter().find(|(h, _)| same(h, s))?;
            (*value != s.value).then(|| (s.name.clone(), s.value))
        })
        .collect();
    (drop, add, report)
}

impl Devices {
    fn sync(&mut self, shown: &[Shown]) {
        let had: Vec<(Shown, u16)> = self
            .list
            .iter()
            .map(|d| (d.shown.clone(), d.value))
            .collect();
        let (drop, add, report) = plan(&had, shown);
        self.list.retain(|d| {
            let keep = !drop.contains(&d.shown.name);
            if !keep {
                d.proxy.destroy();
            }
            keep
        });
        for s in add {
            let proxy = self
                .manager
                .create_brightness_control(&self.qh, s.name.clone());
            proxy.set_internal(0);
            proxy.set_edid(base64(&s.edid));
            proxy.set_max_brightness(u32::from(s.vmax));
            proxy.set_observed_brightness(u32::from(s.value));
            proxy.set_uses_ddc_ci(1);
            proxy.commit();
            eprintln!(
                "caelum-shell: brightness: {} offered to the Display page",
                s.name
            );
            self.list.push(Device {
                value: s.value,
                shown: s,
                proxy,
            });
        }
        for (name, value) in report {
            if let Some(d) = self.list.iter_mut().find(|d| d.shown.name == name) {
                d.value = value;
                d.shown.value = value;
                d.proxy.set_observed_brightness(u32::from(value));
                d.proxy.commit();
            }
        }
        let _ = self.conn.flush();
    }
}

struct App {
    devices: Arc<Mutex<Devices>>,
    handle: Handle,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut App,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<KdeExternalBrightnessV1, ()> for App {
    fn event(
        _: &mut App,
        _: &KdeExternalBrightnessV1,
        _: <KdeExternalBrightnessV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<KdeExternalBrightnessDeviceV1, String> for App {
    fn event(
        app: &mut App,
        _: &KdeExternalBrightnessDeviceV1,
        event: device_v1::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let device_v1::Event::RequestedBrightness { value } = event;
        let mut d = lock(&app.devices);
        let Some(dev) = d.list.iter_mut().find(|x| &x.shown.name == name) else {
            return;
        };
        let value = value.min(u32::from(dev.shown.vmax)) as u16;
        // Asked, so not to be reported back.
        dev.value = value;
        dev.shown.value = value;
        drop(d);
        app.handle.request(name, value);
    }
}

/// Connects to the compositor and registers the model's displays from
/// now on; false without a compositor that takes them.
pub fn start(handle: Handle) -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let Ok((globals, mut queue)) = registry_queue_init::<App>(&conn) else {
        return false;
    };
    let qh = queue.handle();
    let Ok(manager) = globals.bind::<KdeExternalBrightnessV1, _, _>(&qh, 3..=3, ()) else {
        return false;
    };
    let devices = Arc::new(Mutex::new(Devices {
        conn: conn.clone(),
        qh,
        manager,
        list: Vec::new(),
    }));
    let mut app = App {
        devices: devices.clone(),
        handle: handle.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name("caelum-brightness-devices".into())
        .spawn(move || while queue.blocking_dispatch(&mut app).is_ok() {});
    if let Err(e) = spawned {
        eprintln!("caelum-shell: brightness: no Display page devices: {e}");
        return false;
    }
    handle.listen(move |shown| lock(&devices).sync(shown));
    true
}

/// Standard base64 with padding (what the compositor and Qt read).
fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= c.len() {
                out.push(char::from(ABC[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(name: &str, id: u8, vmax: u16, value: u16) -> Shown {
        let mut edid = vec![0u8; 128];
        edid[12] = id;
        Shown {
            name: name.into(),
            edid,
            vmax,
            value,
        }
    }

    #[test]
    fn base64_as_qt_reads_it() {
        assert_eq!(
            base64(&[0, 255, 255, 255, 255, 255, 255, 0]),
            "AP///////wA="
        );
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b""), "");
    }

    #[test]
    fn devices_follow_the_displays() {
        let dp3 = shown("DP-3", 1, 100, 40);
        // A new display is added with its value; nothing to report.
        assert_eq!(
            plan(&[], std::slice::from_ref(&dp3)),
            (vec![], vec![dp3.clone()], vec![])
        );
        // Its level moved (a key): reported, not re-added.
        let moved = shown("DP-3", 1, 100, 45);
        assert_eq!(
            plan(&[(dp3, 40)], std::slice::from_ref(&moved)),
            (vec![], vec![], vec![("DP-3".into(), 45)])
        );
        // What the page asked is not reported back.
        assert_eq!(
            plan(&[(moved.clone(), 45)], std::slice::from_ref(&moved)),
            (vec![], vec![], vec![])
        );
        // Another monitor on the connector: dropped and added again.
        let other = shown("DP-3", 2, 100, 45);
        assert_eq!(
            plan(&[(moved.clone(), 45)], std::slice::from_ref(&other)),
            (vec!["DP-3".into()], vec![other], vec![])
        );
        // Gone.
        assert_eq!(
            plan(&[(moved, 45)], &[]),
            (vec!["DP-3".into()], vec![], vec![])
        );
        // No EDID: never offered.
        let blind = Shown {
            edid: Vec::new(),
            ..shown("HDMI-A-1", 0, 100, 10)
        };
        assert_eq!(plan(&[], &[blind]), (vec![], vec![], vec![]));
    }
}
