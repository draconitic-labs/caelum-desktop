//! `devices`: the tray's Disks & Devices item (Plasma's `org.kde.plasma.devicenotifier`):
//! removable and optical drives with mount, unmount, eject or safe
//! removal, free space, open in the file manager, and a notification when
//! one is plugged in. That notification takes the place of kded6's "USB
//! Device Detected" for the same stick, as Plasma's applet dismisses
//! kded's when it shows a new device: one notice per device. It stands in
//! for the applet's popup, so it follows the same setting
//! ([`Options::popup_on_new_device`]).
//!
//! The service side is [`udisks`]. Free space is read (`statvfs`, on a
//! worker thread) when the popup opens and after a mount, never in the
//! background.

pub mod udisks;

use super::volume::services::{self, Emit};
use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::bus::{self, Bus, Task};
use crate::widget::Msg;
use serde::Deserialize;
use std::any::Any;
use std::collections::HashMap;
use udisks::{Block, Drive, Model};
use wisp::prelude::*;

/// The tray's constructor: options from the tray's `devices` table (the
/// importer fills it from Plasma's Disks & Devices applet).
pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    let options = cx
        .widget
        .options
        .get("devices")
        .cloned()
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    Box::new(Devices {
        options,
        ..Devices::default()
    })
}

/// The item's options.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Plasma's "Show popup when new device is plugged in"
    /// (`popupOnNewDevice`, default true). Caelum's item opens no popup;
    /// the "Device connected" notice stands in for it. Off, as in Plasma,
    /// there is neither, and kded6's "USB Device Detected" stays the only
    /// notice (for USB sticks).
    pub popup_on_new_device: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            popup_on_new_device: true,
        }
    }
}

/// The item's messages.
pub enum DevMsg {
    Model(Model),
    Mount {
        block: String,
        open: bool,
    },
    Mounted {
        open: bool,
        result: Result<String, String>,
    },
    Unmount(String),
    /// Eject or safely remove a drive.
    Remove(String),
    Done(Result<(), String>),
    /// An unmount or removal ended; `free`: its drive was left with nothing
    /// mounted, so it can be removed safely.
    Unmounted(Result<(), String>, bool),
    Open(String),
    /// Free and total bytes by mount point.
    Free(HashMap<String, (u64, u64)>),
}

#[derive(Default)]
pub struct Devices {
    options: Options,
    model: Model,
    task: Option<Task<()>>,
    /// The first model arrived (later volumes are insertions).
    seen: bool,
    open: bool,
    free: HashMap<String, (u64, u64)>,
    error: Option<String>,
    /// Do not start the file manager (tests).
    no_file_manager: bool,
}

/// Closes kded6's "USB Device Detected" notice (its `devicenotifications`
/// module), as Plasma's applet does when it shows a new device
/// (`DeviceFilterControl::dismissUsbDeviceAddedNotification`). Only a
/// running kded6 is asked: D-Bus activation would start one without
/// Caelum's module policy (`caelum-kded.service`).
fn dismiss_kded_notice() {
    use zbus::message::Flags;
    bus::spawn(async {
        let Ok(conn) = bus::connection(Bus::Session).await else {
            return;
        };
        let msg =
            zbus::Message::method_call("/modules/devicenotifications", "dismissUsbDeviceAdded")
                .and_then(|m| m.destination("org.kde.kded6"))
                .and_then(|m| m.interface("org.kde.plasma.devicenotifications"))
                .and_then(|m| m.with_flags(Flags::NoAutoStart))
                .and_then(|m| m.with_flags(Flags::NoReplyExpected))
                .and_then(|m| m.build(&()));
        if let Ok(msg) = msg {
            let _ = conn.send(&msg).await;
        }
    })
    .detach();
}

/// What to call a volume: its label, else its size and kind, as Plasma.
pub fn volume_name(b: &Block, d: &Drive) -> String {
    if !b.label.is_empty() {
        b.label.clone()
    } else if d.optical {
        d.name()
    } else {
        format!("{} Removable Media", services::bytes(b.size))
    }
}

fn drive_icon(d: &Drive) -> &'static str {
    if d.optical {
        "media-optical"
    } else if d.bus == "usb" {
        "drive-removable-media-usb"
    } else {
        "drive-removable-media"
    }
}

impl Devices {
    fn count(&self) -> usize {
        self.model.volumes().count()
    }

    fn refresh_free(&mut self, cx: &mut ItemCx) {
        let mounts: Vec<String> = self
            .model
            .volumes()
            .flat_map(|(b, _)| b.mounts.first().cloned())
            .collect();
        if mounts.is_empty() {
            self.free.clear();
            return;
        }
        cx.spawn(move || {
            DevMsg::Free(
                mounts
                    .into_iter()
                    .filter_map(|m| Some((m.clone(), udisks::free_space(&m)?)))
                    .collect(),
            )
        });
    }

    fn unmounted(cx: &ItemCx, free: bool) -> impl FnOnce(Result<(), String>) + Send + 'static {
        let proxy = cx.proxy();
        move |r| proxy.send(DevMsg::Unmounted(r, free))
    }

    /// Opens `dir` with the default file manager (`inode/directory` in
    /// mimeapps.list), launched like the launcher launches apps.
    fn open_dir(&self, dir: &str, cx: &mut ItemCx) {
        if self.no_file_manager {
            return;
        }
        let uri = format!("file://{}", services::uri_path(dir));
        cx.spawn(move || DevMsg::Done(crate::apps::open_uri(&uri).map_err(|e| e.to_string())));
    }
}

impl TrayItem for Devices {
    fn title(&self) -> String {
        "Disks & Devices".into()
    }

    fn icon(&self) -> Icon {
        Icon::name("device-notifier")
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    /// In the panel while a removable device is attached, as Plasma's.
    fn status(&self) -> Status {
        if self.count() > 0 {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let names: Vec<String> = self
            .model
            .volumes()
            .map(|(b, d)| volume_name(b, d))
            .collect();
        Some(Tooltip {
            title: "Disks & Devices".into(),
            text: if names.is_empty() {
                "No removable devices attached".into()
            } else {
                names.join("\n")
            },
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if self.task.is_none() {
            let proxy = cx.proxy();
            self.task = Some(udisks::watch(move |m| proxy.send(DevMsg::Model(m))));
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<DevMsg>() else {
            return;
        };
        match msg {
            DevMsg::Model(m) => {
                if self.seen && self.options.popup_on_new_device {
                    let mut added = false;
                    for (b, d) in m.volumes() {
                        if !self.model.volumes().any(|(old, _)| old.path == b.path) {
                            services::notify(
                                "Device connected".into(),
                                format!("{} is available", volume_name(b, d)),
                                drive_icon(d),
                            );
                            added = true;
                        }
                    }
                    if added {
                        dismiss_kded_notice();
                    }
                }
                self.seen = true;
                self.model = m.clone();
                if self.open {
                    self.refresh_free(cx);
                }
            }
            DevMsg::Mount { block, open } => {
                self.error = None;
                let (proxy, open) = (cx.proxy(), *open);
                udisks::mount(block, move |result| {
                    proxy.send(DevMsg::Mounted { open, result })
                });
            }
            DevMsg::Mounted { open, result } => match result {
                Ok(dir) => {
                    if *open {
                        self.open_dir(dir, cx);
                    }
                    self.refresh_free(cx);
                }
                Err(e) => self.error = Some(e.clone()),
            },
            DevMsg::Unmount(block) => {
                self.error = None;
                // Plasma's `isSafelyRemovable`: no other filesystem of the
                // drive stays mounted.
                let drive = self
                    .model
                    .blocks
                    .iter()
                    .find(|b| &b.path == block)
                    .map(|b| b.drive.clone());
                let free = !self.model.blocks.iter().any(|b| {
                    Some(&b.drive) == drive.as_ref() && &b.path != block && !b.mounts.is_empty()
                });
                udisks::unmount(block, Self::unmounted(cx, free));
            }
            DevMsg::Remove(drive) => {
                self.error = None;
                let Some(d) = self.model.drive(drive) else {
                    return;
                };
                let mounted: Vec<String> = self
                    .model
                    .blocks
                    .iter()
                    .filter(|b| &b.drive == drive && !b.mounts.is_empty())
                    .map(|b| b.path.clone())
                    .collect();
                let eject = d.ejectable || d.optical || !d.can_power_off;
                udisks::remove(drive, mounted, eject, Self::unmounted(cx, true));
            }
            DevMsg::Unmounted(r, free) => {
                // The device notifier's `safelyRemovable` event (Plasma's
                // `MessageInfo`, on a teardown without error).
                if r.is_ok() && *free {
                    crate::sound::event("devicenotifications", "safelyRemovable");
                }
                self.error = r.clone().err();
                if self.open {
                    self.refresh_free(cx);
                }
            }
            DevMsg::Done(r) => {
                self.error = r.clone().err();
                if self.open {
                    self.refresh_free(cx);
                }
            }
            DevMsg::Open(dir) => self.open_dir(dir, cx),
            DevMsg::Free(f) => self.free = f.clone(),
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.open {
            self.open = true;
            self.refresh_free(cx);
        }
        cx.toggle_popup();
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(view(self, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((400.0, 320.0))
    }

    fn popup_closed(&mut self) {
        self.open = false;
        self.error = None;
    }
}

fn view(n: &Devices, v: &ItemView) -> Element<Msg> {
    let e = Emit::of(v);
    let dim = crate::theme::color(v.palette.text_inactive);
    let fg = crate::theme::color(v.palette.text);
    if !n.model.running || n.count() == 0 {
        let (title, sub) = if n.model.running {
            (
                "No removable devices",
                "Plugged-in drives and discs appear here.",
            )
        } else {
            ("Disk service not running", "UDisks2 is not available.")
        };
        let empty = container(col![text(title).bold(), text(sub).color(dim)].gap(6.0)).center();
        return Element::new(empty).fill();
    }
    let mut list = column(Vec::new()).gap(12.0);
    if let Some(err) = &n.error {
        list = list.push(
            text(err.clone())
                .size(12.0)
                .color(crate::theme::color(v.palette.negative)),
        );
    }
    let small = |label: &'static str, msg: Msg| {
        button(text(label).size(12.0))
            .secondary()
            .padding((8.0, 4.0))
            .on_press(msg)
    };
    for (b, d) in n.model.volumes() {
        let mount = b.mounts.first();
        let detail = match mount.and_then(|m| n.free.get(m).map(|f| (m, f))) {
            Some((m, (free, total))) => format!(
                "{} free of {} · {m}",
                services::bytes(*free),
                services::bytes(*total)
            ),
            None => match mount {
                Some(m) => m.clone(),
                None => {
                    let mut s = services::bytes(b.size);
                    if !b.fstype.is_empty() {
                        s.push_str(&format!(" · {}", b.fstype));
                    }
                    s.push_str(" · Not mounted");
                    s
                }
            },
        };
        let mut used = None;
        if let Some((free, total)) = mount.and_then(|m| n.free.get(m))
            && *total > 0
        {
            used = Some(1.0 - *free as f32 / *total as f32);
        }
        let mut info = column(Vec::new())
            .gap(3.0)
            .push(text(volume_name(b, d)).semibold())
            .push(text(detail).size(12.0).color(dim));
        if let Some(u) = used {
            info = info.push(progress(u));
        }
        let mut actions = row(Vec::new()).gap(4.0);
        match mount {
            Some(m) => {
                actions = actions
                    .push(small("Open", e.msg(DevMsg::Open(m.clone()))))
                    .push(small("Unmount", e.msg(DevMsg::Unmount(b.path.clone()))));
            }
            None => {
                actions = actions
                    .push(small(
                        "Open",
                        e.msg(DevMsg::Mount {
                            block: b.path.clone(),
                            open: true,
                        }),
                    ))
                    .push(small(
                        "Mount",
                        e.msg(DevMsg::Mount {
                            block: b.path.clone(),
                            open: false,
                        }),
                    ));
            }
        }
        let remove = button(crate::glyphs::icon("media-eject", 16.0, fg))
            .ghost()
            .padding(5.0)
            .on_press(e.msg(DevMsg::Remove(d.path.clone())));
        actions = actions.push(remove);
        let info = info.push(actions);
        list = list.push(
            row![
                crate::glyphs::icon(drive_icon(d), 32.0, fg),
                Element::new(info).fill_width()
            ]
            .gap(10.0),
        );
    }
    scroll(list).fill()
}

#[cfg(test)]
mod tests;
