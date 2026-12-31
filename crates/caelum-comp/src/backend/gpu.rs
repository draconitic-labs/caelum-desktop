//! Choosing the GPU from sysfs, without opening a primary node.
//!
//! The rule (headless and DRM alike): the card whose
//! connectors include an output named in the config; else a card with a
//! connected connector; else the first card that has a render node. Never
//! `boot_vga`, which here names the iGPU that drives no monitor.

use std::fs;
use std::path::{Path, PathBuf};

use caelum_config::Config;

const DRM: &str = "/sys/class/drm";

/// A DRM card as sysfs describes it.
#[derive(Debug, Clone)]
pub struct Card {
    /// `card2`
    pub name: String,
    pub number: u32,
    /// Connector names without the card prefix (`DP-3`) and whether connected.
    pub connectors: Vec<(String, bool)>,
    /// `/dev/dri/renderD129`
    pub render_node: Option<PathBuf>,
}

impl Card {
    /// `/dev/dri/card2`
    pub fn primary_node(&self) -> PathBuf {
        Path::new("/dev/dri").join(&self.name)
    }
}

/// Every card, lowest number first.
pub fn cards() -> Vec<Card> {
    let Ok(dir) = fs::read_dir(DRM) else {
        return Vec::new();
    };
    let names: Vec<String> = dir
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let mut cards: Vec<Card> = names
        .iter()
        .filter_map(|n| {
            let number: u32 = n.strip_prefix("card")?.parse().ok()?;
            let prefix = format!("{n}-");
            let mut connectors: Vec<(String, bool)> = names
                .iter()
                .filter_map(|c| {
                    c.strip_prefix(&prefix)
                        .map(|conn| (conn.to_owned(), connected(&Path::new(DRM).join(c))))
                })
                .collect();
            connectors.sort();
            Some(Card {
                name: n.clone(),
                number,
                connectors,
                render_node: render_node_of(n),
            })
        })
        .collect();
    cards.sort_by_key(|c| c.number);
    cards
}

fn connected(connector: &Path) -> bool {
    fs::read_to_string(connector.join("status")).is_ok_and(|s| s.trim() == "connected")
}

fn render_node_of(card: &str) -> Option<PathBuf> {
    let dir = fs::read_dir(Path::new(DRM).join(card).join("device/drm")).ok()?;
    dir.filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("renderD"))
        .map(|n| Path::new("/dev/dri").join(n))
}

/// The kernel driver bound to `card` (`nvidia`, `i915`, `amdgpu`).
pub fn driver(card: &str) -> Option<String> {
    let link = fs::read_link(Path::new(DRM).join(card).join("device/driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// The cards besides `primary` whose outputs Caelum drives too: those with
/// a monitor connected now. A card with
/// free ports is only watched (sysfs status, udev events) until one is
/// plugged in: no DRM master, no copy engine. Render-only cards (this
/// machine's Navi 12) have nothing to light.
pub fn secondaries(cards: Vec<Card>, primary: &str) -> Vec<Card> {
    cards
        .into_iter()
        .filter(|c| c.name != primary && c.connectors.iter().any(|(_, up)| *up))
        .collect()
}

/// The card to drive (see the module docs).
pub fn pick(config: &Config) -> Option<Card> {
    let wanted: Vec<&str> = config
        .outputs
        .iter()
        .filter(|o| o.enabled)
        .map(|o| o.name.as_str())
        .collect();
    let score = |c: &Card| {
        if c.connectors
            .iter()
            .any(|(n, _)| wanted.contains(&n.as_str()))
        {
            3
        } else if c.connectors.iter().any(|(_, up)| *up) {
            2
        } else if c.render_node.is_some() {
            1
        } else {
            0
        }
    };
    let cards = cards();
    let best = cards.iter().map(score).max()?;
    cards.into_iter().find(|c| score(c) == best && best > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, connectors: &[(&str, bool)]) -> Card {
        Card {
            name: name.to_owned(),
            number: name.trim_start_matches("card").parse().unwrap_or(0),
            connectors: connectors
                .iter()
                .map(|(n, up)| ((*n).to_owned(), *up))
                .collect(),
            render_node: Some(PathBuf::from("/dev/dri/renderD128")),
        }
    }

    /// This machine: NVIDIA (card3) renders; Intel (card1) has six free
    /// ports and is only watched until a monitor is plugged into one; the
    /// Navi 12 (card0) has none.
    #[test]
    fn secondaries_are_the_other_cards_with_a_monitor() {
        let machine = |intel_up: bool| {
            vec![
                card("card0", &[]),
                card("card1", &[("DP-1", false), ("HDMI-A-1", intel_up)]),
                card("card3", &[("DP-3", true), ("DP-4", false)]),
            ]
        };
        let names = |cards| -> Vec<String> {
            secondaries(cards, "card3")
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert!(names(machine(false)).is_empty());
        assert_eq!(names(machine(true)), ["card1"]);
    }
}
