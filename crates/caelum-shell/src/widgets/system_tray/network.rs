//! `network`: the tray's Networks item (Plasma's `org.kde.plasma.networkmanagement`):
//! active connections with their link and transfer speed, the Wi-Fi list,
//! VPNs, connect and disconnect, Wi-Fi on/off and airplane mode.
//!
//! The service side is [`nm`]. While the popup is closed the item costs
//! nothing but the signals its icon depends on. While it shows, the access
//! point list is followed and the transfer speed is sampled from
//! `/sys/class/net/<iface>/statistics` on whole wall-clock seconds.

pub mod nm;

use super::volume::services::{self, Emit};
use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::bus::Task;
use crate::widget::Msg;
use nm::{Active, Ap, Saved, Scan, State};
use std::any::Any;
use std::collections::HashMap;
use std::time::Instant;
use wisp::prelude::*;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(Network::default())
}

/// The item's messages.
pub enum NetMsg {
    State(State),
    Scan(Scan),
    /// A wall-clock second while the popup shows.
    Tick,
    /// A command finished.
    Done(Result<(), String>),
    /// Activate a saved connection on a device (and access point).
    Activate {
        connection: String,
        device: String,
        specific: String,
    },
    /// Connect to an access point never used before.
    Join(Ap),
    Disconnect(String),
    Wireless(bool),
    Airplane(bool),
    /// Bluetooth adapters airplane mode turned off.
    BluetoothOff(Vec<String>),
    Password(String),
    SubmitPassword,
    Cancel,
}

/// Bytes counted at one sample, and the rate since the one before.
#[derive(Clone, Copy, Debug, Default)]
struct Rate {
    rx: u64,
    tx: u64,
    at: Option<Instant>,
    rx_per_s: u64,
    tx_per_s: u64,
}

#[derive(Default)]
pub struct Network {
    state: State,
    scan: Scan,
    task: Option<Task<()>>,
    scan_task: Option<Task<()>>,
    open: bool,
    tick_armed: bool,
    rates: HashMap<String, Rate>,
    /// Bluetooth adapters airplane mode powered off, to power on again.
    bluetooth_off: Vec<String>,
    /// The access point a password is being typed for.
    asking: Option<Ap>,
    password: String,
    error: Option<String>,
    /// Ask NetworkManager for a fresh scan when the popup opens (off in
    /// tests).
    request_scan: bool,
}

impl Network {
    fn airplane(&self) -> bool {
        self.state.running && !self.state.wireless && !self.state.wwan
    }

    /// A Wi-Fi or modem device exists (Plasma's `airplaneModeAvailable`).
    fn has_radio(&self) -> bool {
        self.state.devices.iter().any(|d| matches!(d.kind, 2 | 8))
    }

    /// The connection the icon shows: the primary one, else the first
    /// activated one, not counting VPNs (they lock the icon instead).
    fn base(&self) -> Option<&Active> {
        let usable = |a: &&Active| !a.is_vpn() && a.kind != "loopback" && a.state == nm::ACTIVATED;
        self.state
            .active
            .iter()
            .filter(usable)
            .find(|a| a.path == self.state.primary)
            .or_else(|| self.state.active.iter().find(usable))
    }

    fn vpn_on(&self) -> bool {
        self.state
            .active
            .iter()
            .any(|a| a.is_vpn() && a.state == nm::ACTIVATED)
    }

    /// The panel icon (Breeze's names, as Plasma picks them).
    pub fn icon_name(&self) -> String {
        let st = &self.state;
        if !st.running {
            return "network-offline".into();
        }
        if self.airplane() {
            return "network-flightmode-on".into();
        }
        let suffix = if self.vpn_on() {
            "-locked"
        } else if matches!(st.connectivity, nm::PORTAL | nm::LIMITED) {
            "-limited"
        } else {
            ""
        };
        if let Some(a) = self.base() {
            return if a.kind == "802-11-wireless" {
                let s = st.ap.as_ref().map_or(0, |ap| u32::from(ap.strength));
                format!("network-wireless-{}{suffix}", signal_bucket(s))
            } else {
                format!("network-wired-activated{suffix}")
            };
        }
        if let Some(a) = st
            .active
            .iter()
            .find(|a| a.state == nm::ACTIVATING && !a.is_vpn())
        {
            return if a.kind == "802-11-wireless" {
                "network-wireless-acquiring".into()
            } else {
                "network-wired-disconnected".into()
            };
        }
        if st.wireless {
            "network-wireless-disconnected".into()
        } else {
            "network-wired-disconnected".into()
        }
    }

    fn device(&self, path: &str) -> Option<&nm::Device> {
        self.state.devices.iter().find(|d| d.path == path)
    }

    /// Samples the byte counters of every device with an active connection.
    fn sample(&mut self, now: Instant) {
        let ifaces: Vec<String> = self
            .state
            .active
            .iter()
            .flat_map(|a| a.devices.iter())
            .filter_map(|d| self.device(d).map(|d| d.iface.clone()))
            .collect();
        self.rates.retain(|k, _| ifaces.contains(k));
        for iface in ifaces {
            let read = |f: &str| {
                std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{f}"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
            };
            let (Some(rx), Some(tx)) = (read("rx_bytes"), read("tx_bytes")) else {
                continue;
            };
            let r = self.rates.entry(iface).or_default();
            if let Some(at) = r.at {
                let dt = now.saturating_duration_since(at).as_secs_f64();
                if dt > 0.2 {
                    r.rx_per_s = (rx.saturating_sub(r.rx) as f64 / dt) as u64;
                    r.tx_per_s = (tx.saturating_sub(r.tx) as f64 / dt) as u64;
                }
            }
            (r.rx, r.tx, r.at) = (rx, tx, Some(now));
        }
    }

    fn arm_tick(&mut self, cx: &mut ItemCx) {
        if self.open && !self.tick_armed && !self.state.active.is_empty() {
            self.tick_armed = true;
            cx.after(services::to_next_second(), NetMsg::Tick);
        }
    }

    fn done(cx: &ItemCx) -> impl FnOnce(Result<(), String>) + Send + 'static {
        let proxy = cx.proxy();
        move |r| proxy.send(NetMsg::Done(r))
    }

    /// Connects to `ap`: through its saved connection, else asking for a
    /// password if it needs one.
    fn connect_ap(&mut self, ap: &Ap, cx: &mut ItemCx) {
        if let Some(s) = self
            .scan
            .saved
            .iter()
            .find(|s| s.kind == "802-11-wireless" && s.ssid == ap.ssid)
        {
            nm::activate(&s.path, &ap.device, &ap.path, Self::done(cx));
        } else if ap.secure {
            self.asking = Some(ap.clone());
            self.password.clear();
        } else {
            nm::add_wifi(&ap.device, &ap.path, ap.ssid.clone(), None, Self::done(cx));
        }
    }
}

/// Breeze's signal steps: 0, 20, 40, 60, 80, 100.
pub fn signal_bucket(strength: u32) -> u32 {
    ((strength.min(100) + 10) / 20 * 20).min(100)
}

/// `1.2 MiB/s`.
fn rate(bytes_per_s: u64) -> String {
    format!("{}/s", services::bytes(bytes_per_s))
}

impl TrayItem for Network {
    fn title(&self) -> String {
        "Networks".into()
    }

    fn icon(&self) -> Icon {
        Icon::name(self.icon_name())
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let st = &self.state;
        let text = if !st.running {
            "NetworkManager is not running".to_owned()
        } else if self.airplane() {
            "Airplane mode is on\nMiddle-click to turn off Airplane Mode".to_owned()
        } else {
            let lines: Vec<String> = st
                .active
                .iter()
                .filter(|a| a.kind != "loopback")
                .map(|a| {
                    let what = match a.state {
                        nm::ACTIVATED => "connected",
                        nm::ACTIVATING => "connecting",
                        _ => "disconnecting",
                    };
                    format!("{}: {what}", a.id)
                })
                .collect();
            let mut text = if lines.is_empty() {
                "Not connected".to_owned()
            } else {
                lines.join("\n")
            };
            if self.has_radio() {
                text.push_str("\nMiddle-click to turn on Airplane Mode");
            }
            text
        };
        Some(Tooltip {
            title: "Networks".into(),
            text,
        })
    }

    /// Middle click: airplane mode, as Plasma's.
    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        if self.state.running && self.has_radio() {
            let on = !self.airplane();
            self.update(&NetMsg::Airplane(on), cx);
        }
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if self.task.is_none() {
            let proxy = cx.proxy();
            self.task = Some(nm::watch(move |s| proxy.send(NetMsg::State(s))));
            self.request_scan = !cfg!(test);
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<NetMsg>() else {
            return;
        };
        match msg {
            NetMsg::State(s) => {
                self.state = s.clone();
                self.arm_tick(cx);
            }
            NetMsg::Scan(s) => self.scan = s.clone(),
            NetMsg::Tick => {
                self.tick_armed = false;
                if self.open {
                    self.sample(Instant::now());
                    self.arm_tick(cx);
                }
            }
            NetMsg::Done(r) => self.error = r.clone().err(),
            NetMsg::Activate {
                connection,
                device,
                specific,
            } => {
                self.error = None;
                nm::activate(connection, device, specific, Self::done(cx));
            }
            NetMsg::Join(ap) => {
                self.error = None;
                self.connect_ap(ap, cx);
            }
            NetMsg::Disconnect(active) => {
                self.error = None;
                nm::deactivate(active, Self::done(cx));
            }
            NetMsg::Wireless(on) => nm::set_radio("WirelessEnabled", *on, Self::done(cx)),
            NetMsg::Airplane(on) => {
                nm::set_radio("WirelessEnabled", !on, Self::done(cx));
                nm::set_radio("WwanEnabled", !on, Self::done(cx));
                let proxy = cx.proxy();
                if *on {
                    nm::bluetooth(false, Vec::new(), move |off| {
                        proxy.send(NetMsg::BluetoothOff(off))
                    });
                } else {
                    let back = std::mem::take(&mut self.bluetooth_off);
                    nm::bluetooth(true, back, |_| {});
                }
            }
            NetMsg::BluetoothOff(off) => self.bluetooth_off.extend(off.iter().cloned()),
            NetMsg::Password(p) => self.password = p.clone(),
            NetMsg::SubmitPassword => {
                if let Some(ap) = self.asking.take() {
                    let psk = std::mem::take(&mut self.password);
                    nm::add_wifi(&ap.device, &ap.path, ap.ssid, Some(psk), Self::done(cx));
                }
            }
            NetMsg::Cancel => {
                self.asking = None;
                self.password.clear();
            }
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.open {
            self.open = true;
            let proxy = cx.proxy();
            self.scan_task = Some(nm::scan(self.request_scan, move |s| {
                proxy.send(NetMsg::Scan(s))
            }));
            self.sample(Instant::now());
            self.arm_tick(cx);
        }
        cx.toggle_popup();
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(view(self, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((420.0, 480.0))
    }

    fn popup_closed(&mut self) {
        self.open = false;
        // Dropping the task removes its match rules from the bus.
        self.scan_task = None;
        self.scan = Scan::default();
        self.rates.clear();
        self.asking = None;
        self.password.clear();
        self.error = None;
    }
}

/// Access points by network name: the strongest of each, strongest first,
/// without the one in use.
fn networks<'a>(aps: &'a [Ap], connected: &[Vec<u8>]) -> Vec<&'a Ap> {
    let mut best: Vec<&Ap> = Vec::new();
    for a in aps
        .iter()
        .filter(|a| !a.ssid.is_empty() && !connected.contains(&a.ssid))
    {
        match best.iter_mut().find(|b| b.ssid == a.ssid) {
            Some(b) if b.strength < a.strength => *b = a,
            Some(_) => {}
            None => best.push(a),
        }
    }
    best.sort_by(|a, b| {
        b.strength
            .cmp(&a.strength)
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    best
}

fn view(n: &Network, v: &ItemView) -> Element<Msg> {
    let e = Emit::of(v);
    let dim = crate::theme::color(v.palette.text_inactive);
    let fg = crate::theme::color(v.palette.text);
    let st = &n.state;
    if !st.running {
        let msg = container(
            col![
                text("NetworkManager is not running").bold(),
                text("Connections cannot be shown or changed.").color(dim)
            ]
            .gap(6.0),
        )
        .center();
        return Element::new(msg).fill();
    }
    let wifi = switch::<Msg>(st.wireless, "Wi-Fi");
    let wifi = if st.wireless_hw {
        wifi.on_change(move |on| e.msg(NetMsg::Wireless(on)))
    } else {
        wifi
    };
    let airplane = switch::<Msg>(n.airplane(), "Airplane mode")
        .on_change(move |on| e.msg(NetMsg::Airplane(on)));
    let mut body = column(Vec::new()).gap(8.0);
    body = body.push(row![wifi, airplane].gap(24.0));
    if let Some(err) = &n.error {
        body = body.push(
            text(err.clone())
                .size(12.0)
                .color(crate::theme::color(v.palette.negative)),
        );
    }

    let mut list = column(Vec::new()).gap(10.0);
    let row_of =
        |icon: &str, title: String, detail: String, action: Option<(&'static str, Msg)>| {
            let mut info = column(Vec::new()).gap(2.0).push(text(title).semibold());
            if !detail.is_empty() {
                info = info.push(text(detail).size(12.0).color(dim));
            }
            let mut r = row![
                crate::glyphs::icon(icon, 22.0, fg),
                Element::new(info).fill_width()
            ]
            .gap(10.0);
            if let Some((label, msg)) = action {
                r = r.push(
                    button(text(label).size(12.0))
                        .secondary()
                        .padding((10.0, 4.0))
                        .on_press(msg),
                );
            }
            Element::from(r)
        };

    // Active connections.
    let mut connected_ssids = Vec::new();
    for a in st.active.iter().filter(|a| a.kind != "loopback") {
        let dev = a.devices.first().and_then(|d| n.device(d));
        let mut detail = match a.state {
            nm::ACTIVATED => "Connected".to_owned(),
            nm::ACTIVATING => "Connecting…".to_owned(),
            _ => "Disconnecting…".to_owned(),
        };
        let icon = if a.is_vpn() {
            "network-vpn".to_owned()
        } else if a.kind == "802-11-wireless" {
            let ap = st.ap.as_ref().filter(|ap| ap.path == a.specific);
            if let Some(ap) = ap {
                connected_ssids.push(ap.ssid.clone());
            }
            let s = ap.map_or(0, |ap| u32::from(ap.strength));
            if let Some(d) = dev.filter(|d| d.bitrate_kbps > 0) {
                detail.push_str(&format!(" · {} Mb/s", d.bitrate_kbps / 1000));
            }
            format!("network-wireless-{}", signal_bucket(s))
        } else {
            if let Some(d) = dev.filter(|d| d.speed_mbps > 0) {
                detail.push_str(&format!(" · {} Mb/s", d.speed_mbps));
            }
            "network-wired-activated".to_owned()
        };
        if let Some(r) = dev
            .and_then(|d| n.rates.get(&d.iface))
            .filter(|r| r.at.is_some())
            && a.state == nm::ACTIVATED
        {
            detail.push_str(&format!(" · ↓ {} ↑ {}", rate(r.rx_per_s), rate(r.tx_per_s)));
        }
        list = list.push(row_of(
            &icon,
            a.id.clone(),
            detail,
            Some(("Disconnect", e.msg(NetMsg::Disconnect(a.path.clone())))),
        ));
    }

    // Saved VPNs and wired connections that could start now.
    let active_uuids: Vec<&str> = st.active.iter().map(|a| a.uuid.as_str()).collect();
    let idle = |s: &&Saved| !active_uuids.contains(&s.uuid.as_str());
    let mut available: Vec<Element<Msg>> = Vec::new();
    for s in n.scan.saved.iter().filter(idle).filter(|s| s.is_vpn()) {
        available.push(row_of(
            "network-vpn",
            s.id.clone(),
            "VPN".into(),
            Some((
                "Connect",
                e.msg(NetMsg::Activate {
                    connection: s.path.clone(),
                    device: String::new(),
                    specific: String::new(),
                }),
            )),
        ));
    }
    for s in n
        .scan
        .saved
        .iter()
        .filter(idle)
        .filter(|s| s.kind == "802-3-ethernet")
    {
        let dev = st.devices.iter().find(|d| {
            d.kind == nm::TYPE_ETHERNET
                && d.state == nm::DEVICE_DISCONNECTED
                && (s.iface.is_empty() || s.iface == d.iface)
        });
        if let Some(d) = dev {
            available.push(row_of(
                "network-wired",
                s.id.clone(),
                format!("Wired, {}", d.iface),
                Some((
                    "Connect",
                    e.msg(NetMsg::Activate {
                        connection: s.path.clone(),
                        device: d.path.clone(),
                        specific: String::new(),
                    }),
                )),
            ));
        }
    }
    if st.wireless {
        for ap in networks(&n.scan.aps, &connected_ssids) {
            let saved = n
                .scan
                .saved
                .iter()
                .any(|s| s.kind == "802-11-wireless" && s.ssid == ap.ssid);
            let mut detail = Vec::new();
            if saved {
                detail.push("Saved");
            }
            detail.push(if ap.secure { "Secured" } else { "Open" });
            let band = if ap.frequency >= 5900 {
                "6 GHz"
            } else if ap.frequency >= 4900 {
                "5 GHz"
            } else {
                "2.4 GHz"
            };
            detail.push(band);
            let icon = format!(
                "network-wireless-{}{}",
                signal_bucket(ap.strength.into()),
                if ap.secure { "-locked" } else { "" }
            );
            available.push(row_of(
                &icon,
                ap.name(),
                detail.join(" · "),
                Some(("Connect", e.msg(NetMsg::Join(ap.clone())))),
            ));
            if n.asking.as_ref().is_some_and(|a| a.path == ap.path) {
                let input = text_input::<Msg>(n.password.clone())
                    .password()
                    .placeholder("Password")
                    .on_input(move |p| e.msg(NetMsg::Password(p)))
                    .on_submit(move || e.msg(NetMsg::SubmitPassword));
                available.push(
                    row![
                        Element::new(input).fill_width(),
                        button(text("Connect").size(12.0))
                            .secondary()
                            .on_press(e.msg(NetMsg::SubmitPassword)),
                        button(text("Cancel").size(12.0))
                            .ghost()
                            .on_press(e.msg(NetMsg::Cancel))
                    ]
                    .gap(6.0)
                    .into(),
                );
            }
        }
    }
    if !available.is_empty() {
        list = list.push(text("Available").semibold().color(dim));
        for a in available {
            list = list.push(a);
        }
    }
    body = body.push(scroll(list).fill());
    body.fill()
}

#[cfg(test)]
mod tests;
