//! `vault`: Plasma Vaults (`org.kde.plasma.vault`): the vaults listed in
//! `~/.config/plasmavaultrc`, each shown open or closed from the mount
//! table. With no vaults it is a passive empty
//! state. Unlocking needs the vault backend's password prompt and stays
//! with Plasma Vaults' own tools.

use super::icon::Icon;
use super::{Category, ItemContext, ItemCx, ItemView, Status, TrayItem};
use crate::widget::Msg;
use std::any::Any;
use std::path::{Path, PathBuf};
use wisp::prelude::*;
use wisp::ui::widgets::Align;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    let rc = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|c| c.join("plasmavaultrc"));
    let vaults = rc
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| parse(&s))
        .unwrap_or_default();
    Box::new(Vaults {
        vaults,
        mounted: Vec::new(),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Vault {
    pub name: String,
    pub mount_point: String,
    pub backend: String,
}

/// Vaults from `plasmavaultrc`: the devices listed under
/// `[EncryptedDevices]`, each described by its own group.
pub fn parse(rc: &str) -> Vec<Vault> {
    let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in rc.lines().map(str::trim) {
        if let Some(g) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            groups.push((g.to_owned(), Vec::new()));
        } else if let (Some((k, v)), Some(g)) = (line.split_once('='), groups.last_mut()) {
            g.1.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let get = |group: &str, key: &str| {
        groups
            .iter()
            .find(|g| g.0 == group)
            .and_then(|g| g.1.iter().find(|kv| kv.0 == key))
            .map(|kv| kv.1.clone())
    };
    let Some(devices) = groups.iter().find(|g| g.0 == "EncryptedDevices") else {
        return Vec::new();
    };
    devices
        .1
        .iter()
        .map(|(device, _)| Vault {
            name: get(device, "name").unwrap_or_else(|| device.clone()),
            mount_point: get(device, "mountPoint").unwrap_or_default(),
            backend: get(device, "backend").unwrap_or_default(),
        })
        .collect()
}

/// Mount points from a mount table (`/proc/self/mounts`), with the
/// table's `\040` escapes decoded.
pub fn mount_points(table: &str) -> Vec<String> {
    table
        .lines()
        .filter_map(|l| l.split(' ').nth(1))
        .map(|m| m.replace("\\040", " "))
        .collect()
}

pub struct Vaults {
    vaults: Vec<Vault>,
    mounted: Vec<String>,
}

struct Refreshed(Vec<String>);

impl TrayItem for Vaults {
    fn title(&self) -> String {
        "Vaults".to_owned()
    }

    fn icon(&self) -> Icon {
        Icon::name("plasmavault")
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        if self
            .vaults
            .iter()
            .any(|v| self.mounted.contains(&v.mount_point))
        {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if !self.vaults.is_empty() {
            cx.spawn(|| Refreshed(read_mounts()));
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.vaults.is_empty() {
            cx.spawn(|| Refreshed(read_mounts()));
        }
        cx.toggle_popup();
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), _cx: &mut ItemCx) {
        if let Some(Refreshed(m)) = msg.downcast_ref::<Refreshed>() {
            self.mounted = m.clone();
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let fg = crate::theme::color(v.palette.text);
        let muted = crate::theme::color(v.palette.text_inactive);
        if self.vaults.is_empty() {
            let pic: Element<Msg> = match Icon::name("plasmavault").image(64) {
                Some(img) => Element::new(image(&img)).size_px(64.0, 64.0),
                None => gap(64.0),
            };
            return Some(
                Element::new(
                    column(vec![
                        pic,
                        text("No vaults").semibold().color(fg).into(),
                        text("Vaults made with Plasma Vaults appear here.")
                            .color(muted)
                            .into(),
                    ])
                    .gap(8.0)
                    .align(Align::Center),
                )
                .center()
                .fill(),
            );
        }
        let rows: Vec<Element<Msg>> = self
            .vaults
            .iter()
            .map(|vault| {
                let open = self.mounted.contains(&vault.mount_point);
                let pic: Element<Msg> =
                    match Icon::name(if open { "unlock" } else { "lock" }).image(22) {
                        Some(img) => Element::new(image(&img)).size_px(22.0, 22.0),
                        None => gap(22.0),
                    };
                row![
                    pic,
                    Element::new(
                        column(vec![
                            text(vault.name.clone()).color(fg).into(),
                            text(format!(
                                "{} · {}",
                                if open { "Open" } else { "Closed" },
                                Path::new(&vault.mount_point).display()
                            ))
                            .size(12.0)
                            .color(muted)
                            .into(),
                        ])
                        .gap(2.0)
                    )
                    .fill_width()
                ]
                .gap(10.0)
                .align(Align::Center)
                .into()
            })
            .collect();
        Some(Element::new(scroll(Element::new(column(rows).gap(10.0)).fill_width())).fill())
    }
}

fn read_mounts() -> Vec<String> {
    std::fs::read_to_string("/proc/self/mounts")
        .map(|t| mount_points(&t))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plasmavaultrc_and_the_mount_table_parse() {
        let rc = "[EncryptedDevices]\n/home/u/.local/share/plasma-vault/Notes.enc=true\n\n\
                  [/home/u/.local/share/plasma-vault/Notes.enc]\nbackend=gocryptfs\nlastStatus=0\n\
                  mountPoint=/home/u/Vaults/My Notes\nname=Notes\n";
        let v = parse(rc);
        assert_eq!(
            v,
            [Vault {
                name: "Notes".into(),
                mount_point: "/home/u/Vaults/My Notes".into(),
                backend: "gocryptfs".into()
            }]
        );
        assert!(parse("").is_empty());
        let table = "gocryptfs /home/u/Vaults/My\\040Notes fuse.gocryptfs rw 0 0\n";
        assert_eq!(mount_points(table), ["/home/u/Vaults/My Notes"]);
    }
}
