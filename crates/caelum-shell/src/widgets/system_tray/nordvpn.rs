//! `nordvpn`: the tray's NordVPN item (the user's `com.github.korapp.nordvpn`
//! plasmoid): status, quick connect, favourites, countries, disconnect,
//! middle click to toggle.
//!
//! The plasmoid runs `nordvpn status` every second for as long as the
//! daemon runs. Here the status is read every second only while the popup
//! is open. While it is closed nothing runs until NetworkManager reports a
//! device added or removed or a state change (the tunnel comes and goes
//! with the connection); then a short burst of reads (after 0.5, 1.5, 3.5,
//! 7.5 and 15.5 s) follows the connection settling. Hidden when `nordvpn`
//! is not installed.
//!
//! Options: the tray's `nordvpn` table, `favorites = [{ country, city,
//! group }]`, `hide_when_disconnected`, `notifications`,
//! `middle_click_toggles` and `country_badge` (the plasmoid's settings).

pub mod cli;

use super::volume::services::{self, Emit};
use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::bus::Task;
use crate::widget::Msg;
use cli::Target;
use serde::Deserialize;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wisp::prelude::*;

/// Delays between the reads of a burst.
const BURST: [u64; 5] = [500, 1000, 2000, 4000, 8000];

/// Runs the CLI (a stand-in in tests).
pub type Runner = fn(&Path, &[String]) -> Result<String, String>;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Options {
    pub favorites: Vec<Target>,
    pub hide_when_disconnected: bool,
    pub notifications: bool,
    pub middle_click_toggles: bool,
    pub country_badge: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            favorites: Vec::new(),
            hide_when_disconnected: false,
            notifications: true,
            middle_click_toggles: true,
            country_badge: true,
        }
    }
}

pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    let options = cx
        .widget
        .options
        .get("nordvpn")
        .cloned()
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    let mut n = NordVpn::new(options, cli::find_binary(), cli::run);
    n.css = crate::icons::color_stylesheet(&cx.config.theme);
    Box::new(n)
}

/// The item's messages.
pub enum NvMsg {
    Status(Result<cli::Status, String>),
    /// NetworkManager saw a device or state change.
    Network,
    Burst {
        round: u64,
        step: usize,
    },
    Tick,
    Connect(Target),
    Disconnect,
    Done(Result<String, String>),
    Countries(Vec<String>),
    Logo(Option<(Image, Image)>),
}

pub struct NordVpn {
    options: Options,
    bin: Option<PathBuf>,
    runner: Runner,
    /// The last status; `Err` while the daemon does not answer.
    status: Option<Result<cli::Status, String>>,
    reading: bool,
    read_again: bool,
    /// A connect or disconnect is running.
    busy: bool,
    open: bool,
    tick_armed: bool,
    burst: u64,
    countries: Vec<String>,
    task: Option<Task<()>>,
    /// The plasmoid's logo, bright and dimmed (disconnected), if installed.
    logo: Option<(Image, Image)>,
    css: String,
    /// Watch NetworkManager (off in tests that drive [`NvMsg::Network`]).
    watch: bool,
}

impl NordVpn {
    pub fn new(options: Options, bin: Option<PathBuf>, runner: Runner) -> NordVpn {
        NordVpn {
            options,
            bin,
            runner,
            status: None,
            reading: false,
            read_again: false,
            busy: false,
            open: false,
            tick_armed: false,
            burst: 0,
            countries: Vec::new(),
            task: None,
            logo: None,
            css: String::new(),
            watch: !cfg!(test),
        }
    }

    fn current(&self) -> Option<&cli::Status> {
        self.status.as_ref().and_then(|s| s.as_ref().ok())
    }

    fn connected(&self) -> bool {
        self.current().is_some_and(cli::Status::connected)
    }

    fn read(&mut self, cx: &mut ItemCx) {
        let Some(bin) = self.bin.clone() else {
            return;
        };
        if self.reading {
            self.read_again = true;
            return;
        }
        self.reading = true;
        let run = self.runner;
        cx.spawn(move || {
            NvMsg::Status(run(&bin, &["status".into()]).map(|o| cli::parse_status(&o)))
        });
    }

    fn command(&mut self, args: Vec<String>, cx: &mut ItemCx) {
        let Some(bin) = self.bin.clone() else {
            return;
        };
        self.busy = true;
        let run = self.runner;
        cx.spawn(move || NvMsg::Done(run(&bin, &args)));
    }

    fn arm_tick(&mut self, cx: &mut ItemCx) {
        if self.open && !self.tick_armed {
            self.tick_armed = true;
            cx.after(services::to_next_second(), NvMsg::Tick);
        }
    }
}

/// The logo (`nordvpn.svgz`) from the installed plasmoid, in the panel's
/// text colour, and a 60 % copy for "disconnected" as the plasmoid dims it.
fn load_logo(css: &str) -> Option<(Image, Image)> {
    let rel = "plasma/plasmoids/com.github.korapp.nordvpn/contents/images/nordvpn.svgz";
    let mut dirs = vec![caelum_config::paths::data_home()];
    let sys =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.extend(sys.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    let path = dirs
        .into_iter()
        .map(|d| d.join(rel))
        .find(|p| p.is_file())?;
    let img = crate::icons::rasterize(&path, 64, Some(css))?;
    let dim = img
        .pixels()
        .iter()
        .map(|&p| {
            let ch = |s: u32| ((((p >> s) & 0xff) * 6 / 10) & 0xff) << s;
            ch(0) | ch(8) | ch(16) | ch(24)
        })
        .collect();
    let dim = Image::from_premul(img.width(), img.height(), dim);
    Some((img, dim))
}

impl TrayItem for NordVpn {
    fn title(&self) -> String {
        "NordVPN".into()
    }

    fn icon(&self) -> Icon {
        match &self.logo {
            Some((on, off)) => Icon::Image(if self.connected() { on } else { off }.clone()),
            None if self.connected() => Icon::name("network-vpn"),
            None => Icon::name("network-vpn-disconnected"),
        }
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn status(&self) -> Status {
        if self.bin.is_none() {
            return Status::Hidden;
        }
        match self.current() {
            Some(s) if s.connected() || !self.options.hide_when_disconnected => Status::Active,
            _ => Status::Passive,
        }
    }

    /// The server's country code over the icon, as the plasmoid's flag.
    fn badge(&self) -> Option<String> {
        self.current()
            .filter(|s| self.options.country_badge && s.connected())
            .and_then(cli::Status::country_code)
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let text = match &self.status {
            Some(Ok(s)) if s.connected() => s.place(),
            Some(Ok(s)) => s.state.clone(),
            Some(Err(e)) => e.clone(),
            None => String::new(),
        };
        Some(Tooltip {
            title: "NordVPN".into(),
            text,
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if self.watch && self.task.is_none() {
            let proxy = cx.proxy();
            self.task = Some(cli::watch_network(move || proxy.send(NvMsg::Network)));
        }
        if self.bin.is_some() {
            self.read(cx);
            if !self.css.is_empty() {
                let css = self.css.clone();
                cx.spawn(move || NvMsg::Logo(load_logo(&css)));
            }
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<NvMsg>() else {
            return;
        };
        match msg {
            NvMsg::Status(s) => {
                self.reading = false;
                self.status = Some(s.clone());
                if std::mem::take(&mut self.read_again) {
                    self.read(cx);
                }
            }
            NvMsg::Network => {
                if self.bin.is_none() {
                    // Installed since? A PATH lookup, only on network changes.
                    self.bin = cli::find_binary();
                    if self.bin.is_some() {
                        self.init(cx);
                    }
                }
                self.burst += 1;
                cx.after(
                    Duration::from_millis(BURST[0]),
                    NvMsg::Burst {
                        round: self.burst,
                        step: 0,
                    },
                );
            }
            &NvMsg::Burst { round, step } => {
                if round != self.burst {
                    return;
                }
                if !self.open {
                    self.read(cx);
                }
                if let Some(&ms) = BURST.get(step + 1) {
                    cx.after(
                        Duration::from_millis(ms),
                        NvMsg::Burst {
                            round,
                            step: step + 1,
                        },
                    );
                }
            }
            NvMsg::Tick => {
                self.tick_armed = false;
                if self.open {
                    self.read(cx);
                    self.arm_tick(cx);
                }
            }
            NvMsg::Connect(t) => self.command(t.args(), cx),
            NvMsg::Disconnect => self.command(vec!["disconnect".into()], cx),
            NvMsg::Done(r) => {
                self.busy = false;
                if let Err(e) = r
                    && self.options.notifications
                {
                    services::notify("NordVPN".into(), e.clone(), "network-vpn");
                }
                self.read(cx);
            }
            NvMsg::Countries(c) => self.countries = c.clone(),
            NvMsg::Logo(l) => self.logo = l.clone(),
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.open {
            self.open = true;
            self.read(cx);
            self.arm_tick(cx);
            if self.countries.is_empty()
                && let Some(bin) = self.bin.clone()
            {
                let run = self.runner;
                cx.spawn(move || {
                    NvMsg::Countries(
                        run(&bin, &["countries".into()])
                            .map(|o| cli::parse_list(&o))
                            .unwrap_or_default(),
                    )
                });
            }
        }
        cx.toggle_popup();
    }

    /// Middle click: connect (quick) or disconnect, as the plasmoid.
    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        if !self.options.middle_click_toggles || self.busy {
            return;
        }
        if self.connected() {
            self.command(vec!["disconnect".into()], cx);
        } else {
            self.command(Target::default().args(), cx);
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(view(self, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((380.0, 460.0))
    }

    fn popup_closed(&mut self) {
        self.open = false;
        self.countries.clear();
    }
}

fn view(n: &NordVpn, v: &ItemView) -> Element<Msg> {
    let e = Emit::of(v);
    let dim = crate::theme::color(v.palette.text_inactive);
    let fg = crate::theme::color(v.palette.text);
    let mut body = column(Vec::new()).gap(10.0);

    // The connection.
    let (title, detail): (String, Vec<String>) = match &n.status {
        None => ("Reading status…".into(), Vec::new()),
        Some(Err(e)) => ("NordVPN is not running".into(), vec![e.clone()]),
        Some(Ok(s)) if s.connected() => {
            let mut d = Vec::new();
            if let Some(server) = s.get("Server").or_else(|| s.get("Hostname")) {
                d.push(server.to_owned());
            }
            if let Some(t) = s.get("Transfer") {
                d.push(t.to_owned());
            }
            let proto = s
                .get("Protocol")
                .or_else(|| s.get("Current technology"))
                .unwrap_or_default();
            match s.get("Uptime") {
                Some(u) if !proto.is_empty() => d.push(format!("{proto} · up {u}")),
                Some(u) => d.push(format!("Up {u}")),
                None if !proto.is_empty() => d.push(proto.to_owned()),
                None => {}
            }
            (s.place(), d)
        }
        Some(Ok(s)) => (
            if s.state.is_empty() {
                "Disconnected".into()
            } else {
                s.state.clone()
            },
            if s.message.is_empty() {
                Vec::new()
            } else {
                vec![s.message.clone()]
            },
        ),
    };
    let mut info = column(vec![text(title).bold().into()]).gap(3.0);
    for d in detail {
        info = info.push(text(d).size(12.0).color(dim));
    }
    let action: Element<Msg> = if n.busy || n.current().is_some_and(cli::Status::busy) {
        text("Working…").size(12.0).color(dim).into()
    } else if n.connected() {
        button(text("Disconnect"))
            .secondary()
            .on_press(e.msg(NvMsg::Disconnect))
            .into()
    } else if matches!(n.status, Some(Ok(_))) {
        button(text("Quick connect"))
            .on_press(e.msg(NvMsg::Connect(Target::default())))
            .into()
    } else {
        gap(0.0)
    };
    let logo: Element<Msg> = match &n.logo {
        Some((on, off)) => image(if n.connected() { on } else { off }).size_px(32.0, 32.0),
        None => crate::glyphs::icon("network-vpn", 32.0, fg),
    };
    body = body.push(row![logo, Element::new(info).fill_width(), action].gap(10.0));

    if matches!(n.status, Some(Ok(_))) {
        let pick = |label: String, t: Target| -> Element<Msg> {
            let connect = button(text("Connect").size(12.0))
                .secondary()
                .padding((8.0, 4.0))
                .on_press(e.msg(NvMsg::Connect(t)));
            row![Element::new(text(label)).fill_width(), connect]
                .gap(8.0)
                .into()
        };
        let mut list = column(Vec::new()).gap(6.0);
        if !n.options.favorites.is_empty() {
            list = list.push(text("Favourites").size(12.0).color(dim));
            for f in &n.options.favorites {
                list = list.push(pick(f.label(), f.clone()));
            }
        }
        if !n.countries.is_empty() {
            list = list.push(text("Countries").size(12.0).color(dim));
            for c in &n.countries {
                let t = Target {
                    country: c.clone(),
                    ..Target::default()
                };
                list = list.push(pick(c.clone(), t));
            }
        }
        body = body.push(scroll(list).fill());
    }
    Element::new(body).fill()
}

#[cfg(test)]
mod tests;
