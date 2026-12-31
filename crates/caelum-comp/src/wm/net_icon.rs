//! X11 windows' own icons (`_NET_WM_ICON`): Wine and Proton windows have
//! no desktop file, and their class (`steam_proton`, `steam_app_N`) names
//! no theme icon. KWin's order (`X11Window::getIcons`) is the desktop
//! file's icon, then `_NET_WM_ICON`, then an icon named after the class;
//! the title bar, the switcher (`DecoCache::window_icon`) and the shell
//! (`WindowInfo::icon`, a PNG in the runtime directory) follow it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use smithay::xwayland::xwm::WmIcon;

/// A window's icon list as Smithay hands it out: a new one on every
/// change, so its address keys caches (held by them, so not reused).
pub type Icons = Arc<Vec<WmIcon>>;

/// The image to draw at `px` pixels: the smallest at least that large,
/// else the largest.
pub fn pick(icons: &[WmIcon], px: u32) -> Option<&WmIcon> {
    let side = |i: &WmIcon| i.width.min(i.height);
    icons
        .iter()
        .filter(|i| side(i) >= px)
        .min_by_key(|i| side(i))
        .or_else(|| icons.iter().max_by_key(|i| side(i)))
}

/// `icon` fitted into `px` × `px` (centred, aspect kept) by averaging
/// the pixels each target pixel covers, as premultiplied `0xAARRGGBB`
/// (what `decoration::upload` takes).
pub fn scaled(icon: &WmIcon, px: u32) -> Vec<u32> {
    let (w, h) = (icon.width as f64, icon.height as f64);
    let s = (px as f64 / w).min(px as f64 / h);
    let (dw, dh) = (w * s, h * s);
    let (ox, oy) = ((px as f64 - dw) / 2.0, (px as f64 - dh) / 2.0);
    let mut out = vec![0u32; (px * px) as usize];
    for ty in 0..px {
        for tx in 0..px {
            // The source rectangle under this target pixel.
            let x0 = ((tx as f64 - ox) / s).max(0.0);
            let x1 = ((tx as f64 + 1.0 - ox) / s).min(w);
            let y0 = ((ty as f64 - oy) / s).max(0.0);
            let y1 = ((ty as f64 + 1.0 - oy) / s).min(h);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let mut acc = [0.0f64; 4];
            let mut sy = y0;
            while sy < y1 {
                let ey = (sy.floor() + 1.0).min(y1);
                let mut sx = x0;
                while sx < x1 {
                    let ex = (sx.floor() + 1.0).min(x1);
                    let a = (ex - sx) * (ey - sy);
                    let p = icon.pixels[sy as usize * icon.width as usize + sx as usize];
                    let alpha = (p >> 24) as f64 / 255.0;
                    acc[0] += a * alpha;
                    acc[1] += a * alpha * ((p >> 16) & 0xff) as f64;
                    acc[2] += a * alpha * ((p >> 8) & 0xff) as f64;
                    acc[3] += a * alpha * (p & 0xff) as f64;
                    sx = ex;
                }
                sy = ey;
            }
            // The average over the source area times the part of the
            // target pixel it covers (`area * s * s`, 1 inside the image).
            let k = s * s;
            let a = (acc[0] * k).clamp(0.0, 1.0);
            let c = |v: f64| ((v * k).round() as u32).min(255);
            out[(ty * px + tx) as usize] =
                ((a * 255.0).round() as u32) << 24 | c(acc[1]) << 16 | c(acc[2]) << 8 | c(acc[3]);
        }
    }
    out
}

/// The image the shell gets (`WindowInfo::icon`): the smallest at least
/// 64 pixels, else the largest.
pub const SHELL_PX: u32 = 64;

/// Where the shell's icon files go: `$XDG_RUNTIME_DIR/caelum-icons`.
pub fn icon_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("caelum-icons"))
}

/// Writes `icon` as a PNG named after its content into `dir` (once;
/// windows with the same icon share it) and returns its path.
pub fn png_file(dir: &Path, icon: &WmIcon) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (icon.width, icon.height, &icon.pixels).hash(&mut h);
    let path = dir.join(format!("{:016x}.png", h.finish()));
    if path.exists() {
        return Some(path);
    }
    std::fs::create_dir_all(dir).ok()?;
    let rgba: Vec<u8> = icon
        .pixels
        .iter()
        .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, (p >> 24) as u8])
        .collect();
    // Written beside it and renamed, so a reader never sees half a file.
    let tmp = dir.join(format!(".{:016x}.tmp", h.finish()));
    let file = std::fs::File::create(&tmp).ok()?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), icon.width, icon.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let written = enc
        .write_header()
        .and_then(|mut w| {
            w.write_image_data(&rgba)?;
            w.finish()
        })
        .is_ok();
    if !written || std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon(side: u32, px: u32) -> WmIcon {
        WmIcon {
            width: side,
            height: side,
            pixels: vec![px; (side * side) as usize],
        }
    }

    #[test]
    fn picks_the_smallest_large_enough() {
        let icons = [icon(16, 0), icon(32, 0), icon(256, 0), icon(48, 0)];
        assert_eq!(pick(&icons, 24).unwrap().width, 32);
        assert_eq!(pick(&icons, 48).unwrap().width, 48);
        assert_eq!(pick(&icons, 64).unwrap().width, 256);
        assert_eq!(pick(&icons[..2], 64).unwrap().width, 32);
        assert!(pick(&[], 16).is_none());
    }

    #[test]
    fn scaling_averages_and_premultiplies() {
        // Opaque red stays opaque red at any size.
        let red = scaled(&icon(32, 0xffff_0000), 24);
        assert!(red.iter().all(|p| *p == 0xffff_0000));
        // Half-transparent white premultiplies to half grey.
        let half = scaled(&icon(16, 0x80ff_ffff), 16);
        assert!(half.iter().all(|p| *p == 0x8080_8080));
        // A 2x2 checker of opaque black and transparent averages to half
        // coverage at 1 pixel.
        let checker = WmIcon {
            width: 2,
            height: 2,
            pixels: vec![0xff00_0000, 0, 0, 0xff00_0000],
        };
        assert_eq!(scaled(&checker, 1), vec![0x8000_0000]);
        // A wide image is centred with transparent bands.
        let wide = WmIcon {
            width: 4,
            height: 2,
            pixels: vec![0xffff_ffff; 8],
        };
        let out = scaled(&wide, 4);
        assert_eq!(out[0], 0);
        assert_eq!(out[4], 0xffff_ffff);
        assert_eq!(out[12], 0);
    }

    #[test]
    fn png_round_trip() {
        let dir = std::env::temp_dir().join(format!("caelum-net-icon-{}", std::process::id()));
        let i = icon(8, 0xff12_3456);
        let path = png_file(&dir, &i).unwrap();
        assert_eq!(png_file(&dir, &i).unwrap(), path);
        let dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        r.next_frame(&mut buf).unwrap();
        assert_eq!(&buf[..4], &[0x12, 0x34, 0x56, 0xff]);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
