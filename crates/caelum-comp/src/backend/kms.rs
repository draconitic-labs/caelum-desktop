//! Mode choice shared by the udev backend and `--check`, and the
//! `--check` report itself.
//!
//! `--check` never opens a card's primary node (`card*`): opening one
//! when nobody holds it makes the opener DRM master. It reads connectors,
//! their status, mode sizes and EDID from sysfs, and asks the render node
//! (`renderD*`, which can never be master) for the driver's capabilities.
//! Planes, CRTCs, `vrr_capable` and the kernel's exact mode list need the
//! primary node; the udev backend logs them when it starts.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

use caelum_config::Config;
use smithay::output::Mode as WlMode;
use smithay::reexports::drm::control::{
    self, Device as ControlDevice, ModeTypeFlags, ResourceHandles, connector, crtc,
};
use smithay::reexports::drm::{Device, DriverCapability};

use crate::backend::{edid, gpu};

/// A mode as far as choosing goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeKey {
    pub w: i32,
    pub h: i32,
    pub refresh_mhz: i32,
    pub preferred: bool,
}

impl std::fmt::Display for ModeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}x{}@{}.{:03}",
            self.w,
            self.h,
            self.refresh_mhz / 1000,
            self.refresh_mhz % 1000
        )
    }
}

impl ModeKey {
    /// A kernel mode, with the refresh in mHz as Smithay and the kernel round it.
    pub fn of(mode: &control::Mode) -> ModeKey {
        let wl = WlMode::from(*mode);
        ModeKey {
            w: wl.size.w,
            h: wl.size.h,
            refresh_mhz: wl.refresh,
            preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        }
    }
}

/// The name Wayland and the config use for a connector: `DP-3`, `HDMI-A-1`.
pub fn connector_name(info: &connector::Info) -> String {
    format!("{}-{}", info.interface().as_str(), info.interface_id())
}

/// The connector's subpixel layout as wl_output names it (KWin's
/// `DrmConnector::subpixel`).
pub fn subpixel(s: connector::SubPixel) -> smithay::output::Subpixel {
    use smithay::output::Subpixel;
    match s {
        connector::SubPixel::HorizontalRgb => Subpixel::HorizontalRgb,
        connector::SubPixel::HorizontalBgr => Subpixel::HorizontalBgr,
        connector::SubPixel::VerticalRgb => Subpixel::VerticalRgb,
        connector::SubPixel::VerticalBgr => Subpixel::VerticalBgr,
        connector::SubPixel::None => Subpixel::None,
        _ => Subpixel::Unknown,
    }
}

/// A CRTC that can drive `conn` and is not in `used`: the one already
/// driving it first (no modeset flicker), else the first possible one.
pub fn pick_crtc(
    dev: &impl ControlDevice,
    res: &ResourceHandles,
    conn: &connector::Info,
    used: &HashSet<crtc::Handle>,
) -> Option<crtc::Handle> {
    let current = conn
        .current_encoder()
        .and_then(|e| dev.get_encoder(e).ok())
        .and_then(|e| e.crtc());
    if let Some(c) = current.filter(|c| !used.contains(c)) {
        return Some(c);
    }
    conn.encoders()
        .iter()
        .filter_map(|e| dev.get_encoder(*e).ok())
        .flat_map(|e| res.filter_crtcs(e.possible_crtcs()))
        .find(|c| !used.contains(c))
}

/// Logs what `--check` cannot see without the primary node: every
/// connector's exact modes, and the planes of each CRTC in use.
pub fn log_device(dev: &impl ControlDevice, res: &ResourceHandles, crtcs: &[crtc::Handle]) {
    for handle in res.connectors() {
        let Ok(info) = dev.get_connector(*handle, false) else {
            continue;
        };
        let modes: Vec<String> = info
            .modes()
            .iter()
            .map(|m| ModeKey::of(m).to_string())
            .collect();
        tracing::info!(connector = connector_name(&info), state = ?info.state(), modes = modes.join(" "), "kms connector");
    }
    let Ok(planes) = dev.plane_handles() else {
        return;
    };
    for crtc in crtcs {
        for p in &planes {
            let Ok(info) = dev.get_plane(*p) else {
                continue;
            };
            if res.filter_crtcs(info.possible_crtcs()).contains(crtc) {
                tracing::info!(?crtc, plane = ?p, formats = info.formats().len(), "kms plane");
            }
        }
    }
}

/// The mode to use: the configured size with the refresh nearest to the
/// configured one (the highest when none is given; KDE writes 239.76 as
/// `@239.76`, the kernel reports 239760 mHz); else the preferred mode;
/// else the first. `None` only for an empty list.
pub fn pick_mode(modes: &[ModeKey], want: Option<(u32, u32, Option<u32>)>) -> Option<usize> {
    if let Some((w, h, hz)) = want {
        let fits = modes
            .iter()
            .enumerate()
            .filter(|(_, m)| m.w == w as i32 && m.h == h as i32);
        let best = match hz {
            Some(mhz) => {
                fits.min_by_key(|(_, m)| ((m.refresh_mhz as i64 - mhz as i64).abs(), !m.preferred))
            }
            None => fits.max_by_key(|(_, m)| (m.refresh_mhz, m.preferred)),
        };
        if let Some((i, _)) = best {
            return Some(i);
        }
    }
    modes
        .iter()
        .position(|m| m.preferred)
        .or(if modes.is_empty() { None } else { Some(0) })
}

/// A render node opened for queries (render nodes cannot become master).
struct RenderNode(File);

impl AsFd for RenderNode {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Device for RenderNode {}
impl ControlDevice for RenderNode {}

/// Whether the kernel can signal an eventfd from a syncobj point, which
/// linux-drm-syncobj needs. Probed on a scratch syncobj of this fd only.
pub fn syncobj_eventfd_supported(dev: &impl ControlDevice) -> bool {
    let Ok(handle) = dev.create_syncobj(false) else {
        return false;
    };
    // SAFETY: eventfd(2) with valid flags; the result is checked before use.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    let ok = raw >= 0 && {
        // SAFETY: `raw` is a fresh eventfd owned by nothing else.
        let efd = unsafe { OwnedFd::from_raw_fd(raw) };
        dev.syncobj_eventfd(handle, 0, efd.as_fd(), false).is_ok()
    };
    let _ = dev.destroy_syncobj(handle);
    ok
}

/// `caelum-comp --check`: what the udev backend would drive, read-only.
pub fn check(config: &Config) -> Result<(), String> {
    let cards = gpu::cards();
    if cards.is_empty() {
        return Err("no DRM cards in /sys/class/drm".into());
    }
    let chosen = gpu::pick(config);
    println!(
        "GPU choice (configured connector, else connected, else first with a render node; never boot_vga):"
    );
    match &chosen {
        Some(c) => println!(
            "  {} ({}), render node {}",
            c.name,
            c.primary_node().display(),
            c.render_node
                .as_ref()
                .map_or("none".into(), |p| p.display().to_string())
        ),
        None => println!("  none"),
    }
    for card in &cards {
        let mark = if chosen.as_ref().is_some_and(|c| c.name == card.name) {
            " <- chosen"
        } else {
            ""
        };
        println!("\n{}{mark}", card.name);
        match &card.render_node {
            Some(node) => {
                if let Err(e) = report_render_node(node) {
                    println!("  {}: {e}", node.display());
                }
            }
            None => println!("  no render node"),
        }
        for (name, _) in &card.connectors {
            report_connector(config, &card.name, name);
        }
    }
    println!(
        "\nPlanes, CRTCs, vrr_capable and the kernel's exact mode list need the card's primary node; the udev backend logs them at start."
    );
    match chosen {
        Some(_) => Ok(()),
        None => Err("no usable GPU".into()),
    }
}

fn report_render_node(path: &Path) -> std::io::Result<()> {
    let node = RenderNode(OpenOptions::new().read(true).write(true).open(path)?);
    let driver = node.get_driver()?;
    let cap = |c| node.get_driver_capability(c).unwrap_or(0) == 1;
    println!(
        "  {} driver {} ({})",
        path.display(),
        driver.name().to_string_lossy(),
        driver.description().to_string_lossy()
    );
    println!(
        "  modifiers {}, async flip {} (atomic {}), timeline syncobj {}, syncobj eventfd {}",
        yes(cap(DriverCapability::AddFB2Modifiers)),
        yes(cap(DriverCapability::ASyncPageFlip)),
        yes(cap(DriverCapability::AtomicASyncPageFlip)),
        yes(cap(DriverCapability::TimelineSyncObj)),
        yes(syncobj_eventfd_supported(&node)),
    );
    Ok(())
}

fn report_connector(config: &Config, card: &str, name: &str) {
    let dir = Path::new("/sys/class/drm").join(format!("{card}-{name}"));
    let read = |f: &str| {
        fs::read_to_string(dir.join(f))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let status = read("status");
    println!("  connector {name}: {status}");
    if status != "connected" {
        return;
    }
    let edid = fs::read(dir.join("edid"))
        .ok()
        .and_then(|d| edid::parse(&d));
    let mut sizes: Vec<String> = Vec::new();
    for s in read("modes").lines() {
        if !sizes.iter().any(|x| x == s) {
            sizes.push(s.to_owned());
        }
    }
    println!("    kernel mode sizes: {}", sizes.join(" "));
    let timings = edid
        .as_ref()
        .map(|e| e.timings.as_slice())
        .unwrap_or_default();
    if let Some(e) = &edid {
        let range = e.vrange.map_or(String::new(), |(lo, hi)| {
            format!(", vertical range {lo}-{hi} Hz")
        });
        println!(
            "    monitor {} {}{range}",
            e.manufacturer,
            e.name.as_deref().unwrap_or("?")
        );
        let list: Vec<String> = timings
            .iter()
            .map(|m| format!("{m}{}", if m.preferred { "*" } else { "" }))
            .collect();
        println!("    EDID detailed timings: {}", list.join(" "));
    }
    let cfg = config.output(name);
    if cfg.is_some_and(|c| !c.enabled) {
        println!("    disabled in config");
    }
    let asked = cfg.and_then(|c| c.mode.clone());
    let want = cfg.and_then(|c| c.parsed_mode());
    let in_edid = pick_mode(timings, want)
        .map(|i| timings[i])
        .filter(|m| want.is_none_or(|(w, h, _)| m.w == w as i32 && m.h == h as i32));
    match (asked, in_edid) {
        (Some(a), Some(m)) => println!("    config asks {a}: would use {m} (EDID timing)"),
        (Some(a), None) if want.is_some_and(|(w, h, _)| sizes.contains(&format!("{w}x{h}"))) => {
            println!(
                "    config asks {a}: size offered; refresh chosen from the kernel's list at login"
            )
        }
        (Some(a), None) => println!("    config asks {a}: not offered; the preferred mode is used"),
        (None, Some(m)) => println!("    no mode configured: would use {m}"),
        (None, None) => println!("    no mode configured: the kernel's preferred mode is used"),
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: i32, h: i32, refresh_mhz: i32, preferred: bool) -> ModeKey {
        ModeKey {
            w,
            h,
            refresh_mhz,
            preferred,
        }
    }

    /// DP-3's list on this machine, abridged.
    fn dp3() -> Vec<ModeKey> {
        vec![
            m(1920, 1080, 60_000, true),
            m(1920, 1080, 239_760, false),
            m(1920, 1080, 143_981, false),
            m(1920, 1080, 59_940, false),
            m(1280, 720, 60_000, false),
        ]
    }

    #[test]
    fn configured_refresh_wins() {
        assert_eq!(
            pick_mode(&dp3(), Some((1920, 1080, Some(239_760)))),
            Some(1)
        );
        // KDE rounds: 239.76 Hz and the kernel's 239.760 agree; 144 picks 143.981.
        assert_eq!(
            pick_mode(&dp3(), Some((1920, 1080, Some(144_000)))),
            Some(2)
        );
        assert_eq!(pick_mode(&dp3(), Some((1920, 1080, Some(59_940)))), Some(3));
    }

    #[test]
    fn size_only_takes_the_fastest() {
        assert_eq!(pick_mode(&dp3(), Some((1920, 1080, None))), Some(1));
    }

    #[test]
    fn unknown_size_falls_back_to_preferred() {
        assert_eq!(
            pick_mode(&dp3(), Some((2560, 1440, Some(144_000)))),
            Some(0)
        );
        assert_eq!(pick_mode(&dp3(), None), Some(0));
    }

    #[test]
    fn no_preferred_takes_the_first() {
        assert_eq!(pick_mode(&[m(800, 600, 60_000, false)], None), Some(0));
        assert_eq!(pick_mode(&[], None), None);
    }

    #[test]
    fn equal_distance_prefers_the_preferred_mode() {
        let modes = [m(1920, 1080, 59_000, false), m(1920, 1080, 61_000, true)];
        assert_eq!(pick_mode(&modes, Some((1920, 1080, Some(60_000)))), Some(1));
    }
}
