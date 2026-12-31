//! `kdeconnect`: the tray's KDE Connect item (Plasma's `org.kde.kdeconnect`):
//! paired devices with reachability and battery, ping, ring (find my
//! phone), send files (chosen through the desktop portal), and the
//! clipboard's sharing state with a "send clipboard" action.
//!
//! The service side is [`kdc`]; it follows `kdeconnectd` with no polling.

pub mod kdc;

use super::volume::services::Emit;
use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::bus::Task;
use crate::widget::Msg;
use kdc::{Device, Model};
use std::any::Any;
use wisp::prelude::*;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(KdeConnect::default())
}

/// The item's messages.
pub enum KdcMsg {
    Model(Model),
    Ping(String),
    Ring(String),
    SendClipboard(String),
    SendFiles(String),
    Sent(Result<usize, String>),
}

#[derive(Default)]
pub struct KdeConnect {
    model: Model,
    task: Option<Task<()>>,
    /// The outcome of the last file transfer request.
    note: Option<String>,
}

impl KdeConnect {
    fn reachable(&self) -> impl Iterator<Item = &Device> {
        self.model
            .devices
            .iter()
            .filter(|d| d.paired && d.reachable)
    }
}

/// The Breeze battery icon for a charge (`battery-060-charging`).
pub fn battery_icon(charge: i32, charging: bool) -> String {
    let level = charge.clamp(0, 100) / 10 * 10;
    format!(
        "battery-{level:03}{}",
        if charging { "-charging" } else { "" }
    )
}

fn device_icon(d: &Device) -> &str {
    if !d.icon.is_empty() {
        return &d.icon;
    }
    match d.kind.as_str() {
        "tablet" => "tablet",
        "desktop" => "computer",
        "laptop" => "computer-laptop",
        "tv" => "video-television",
        _ => "smartphone",
    }
}

impl TrayItem for KdeConnect {
    fn title(&self) -> String {
        "KDE Connect".into()
    }

    fn icon(&self) -> Icon {
        Icon::name("kdeconnect-tray-symbolic")
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    /// In the panel while a paired device is reachable, as Plasma's.
    fn status(&self) -> Status {
        if self.reachable().next().is_some() {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let lines: Vec<String> = self
            .reachable()
            .map(|d| match d.battery {
                Some((c, _)) => format!("{}: {c}%", d.name),
                None => d.name.clone(),
            })
            .collect();
        Some(Tooltip {
            title: "KDE Connect".into(),
            text: if !self.model.running {
                "KDE Connect is not running".into()
            } else if lines.is_empty() {
                "No paired devices are reachable".into()
            } else {
                lines.join("\n")
            },
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if self.task.is_none() {
            let proxy = cx.proxy();
            self.task = Some(kdc::watch(move |m| proxy.send(KdcMsg::Model(m))));
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<KdcMsg>() else {
            return;
        };
        match msg {
            KdcMsg::Model(m) => self.model = m.clone(),
            KdcMsg::Ping(id) => kdc::plugin_call(id, "ping", "sendPing"),
            KdcMsg::Ring(id) => kdc::plugin_call(id, "findmyphone", "ring"),
            KdcMsg::SendClipboard(id) => kdc::plugin_call(id, "clipboard", "sendClipboard"),
            KdcMsg::SendFiles(id) => {
                self.note = None;
                let name = self
                    .model
                    .devices
                    .iter()
                    .find(|d| &d.id == id)
                    .map_or_else(String::new, |d| d.name.clone());
                let proxy = cx.proxy();
                kdc::send_files(id, &name, move |r| proxy.send(KdcMsg::Sent(r)));
            }
            KdcMsg::Sent(r) => {
                self.note = match r {
                    Ok(0) => None,
                    Ok(1) => Some("Sending 1 file".into()),
                    Ok(n) => Some(format!("Sending {n} files")),
                    Err(e) => Some(e.clone()),
                }
            }
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(view(self, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((400.0, 340.0))
    }

    fn popup_closed(&mut self) {
        self.note = None;
    }
}

fn view(k: &KdeConnect, v: &ItemView) -> Element<Msg> {
    let e = Emit::of(v);
    let dim = crate::theme::color(v.palette.text_inactive);
    let fg = crate::theme::color(v.palette.text);
    let away: Vec<&str> = k
        .model
        .devices
        .iter()
        .filter(|d| d.paired && !d.reachable)
        .map(|d| d.name.as_str())
        .collect();
    if k.reachable().next().is_none() {
        let (title, sub) = if !k.model.running {
            ("KDE Connect is not running", String::new())
        } else if k.model.devices.is_empty() {
            (
                "No paired devices",
                "Pair a device in KDE Connect's settings.".to_owned(),
            )
        } else {
            (
                "No paired devices are reachable",
                format!("Paired: {}", away.join(", ")),
            )
        };
        let mut c = column(vec![text(title).bold().into()]).gap(6.0);
        if !sub.is_empty() {
            c = c.push(text(sub).color(dim));
        }
        return Element::new(container(c).center()).fill();
    }
    let small = |label: &'static str, msg: Msg| {
        button(text(label).size(12.0))
            .secondary()
            .padding((8.0, 4.0))
            .on_press(msg)
    };
    let mut list = column(Vec::new()).gap(14.0);
    if let Some(n) = &k.note {
        list = list.push(text(n.clone()).size(12.0).color(dim));
    }
    for d in k.reachable() {
        let mut head = row![Element::new(text(d.name.clone()).semibold()).fill_width()].gap(6.0);
        if let Some((charge, charging)) = d.battery {
            head = head
                .push(crate::glyphs::icon(
                    &battery_icon(charge, charging),
                    16.0,
                    fg,
                ))
                .push(text(format!("{charge}%")).size(12.0).color(dim));
        }
        let mut actions = row(Vec::new()).gap(4.0).wrap();
        if d.has("kdeconnect_share") {
            actions = actions.push(small("Send files…", e.msg(KdcMsg::SendFiles(d.id.clone()))));
        }
        if d.has("kdeconnect_ping") {
            actions = actions.push(small("Ping", e.msg(KdcMsg::Ping(d.id.clone()))));
        }
        if d.has("kdeconnect_findmyphone") {
            actions = actions.push(small("Ring", e.msg(KdcMsg::Ring(d.id.clone()))));
        }
        let mut item = column(vec![head.into()]).gap(5.0);
        if let Some(auto) = d.clipboard_auto {
            actions = actions.push(small(
                "Send clipboard",
                e.msg(KdcMsg::SendClipboard(d.id.clone())),
            ));
            item = item.push(
                text(if auto {
                    "Clipboard shared automatically"
                } else {
                    "Clipboard sent only on request"
                })
                .size(12.0)
                .color(dim),
            );
        }
        list = list.push(
            row![
                crate::glyphs::icon(device_icon(d), 32.0, fg),
                Element::new(item.push(actions)).fill_width()
            ]
            .gap(10.0),
        );
    }
    if !away.is_empty() {
        list = list.push(
            text(format!("Not reachable: {}", away.join(", ")))
                .size(12.0)
                .color(dim),
        );
    }
    scroll(list).fill()
}

#[cfg(test)]
mod tests;
