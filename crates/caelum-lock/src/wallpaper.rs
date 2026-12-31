//! The picture behind the lock screen, chosen the way Plasma's greeter
//! chooses it, decoded and scaled once per output size.
//!
//! The choice: `[lock] wallpaper` from the config, else the look-and-feel
//! package's default (`kdeglobals [KDE] LookAndFeelPackage` →
//! `contents/defaults [Wallpaper] Image` → `wallpapers/<name>`, else
//! `Next`). A wallpaper package gives the image of the best size, from
//! `images_dark` when the colour scheme is dark. JPEG XL, JPEG and PNG
//! decode here; pixels are `0xffRRGGBB` with sRGB-encoded values, as Qt
//! draws them.

use caelum_config::kconfig::{Cascade, KConfig};
use caelum_config::{Color, Fill};
use std::path::{Path, PathBuf};

/// An opaque image: `0xffRRGGBB`, rows top to bottom.
#[derive(Clone, Debug, PartialEq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u32>,
}

/// Plasma's dark test for wallpaper variants: `qGray(window) < 192`.
pub fn is_dark(window: Color) -> bool {
    (u32::from(window.r) * 11 + u32::from(window.g) * 16 + u32::from(window.b) * 5) / 32 < 192
}

/// The XDG data directories, most important first.
fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![caelum_config::paths::data_home()];
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty());
    let sys = sys.as_deref().unwrap_or("/usr/local/share:/usr/share");
    dirs.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    dirs
}

/// `kdeglobals` as KConfig reads it: the user's file, Plasma's defaults
/// copy, then the system's.
pub fn kdeglobals() -> Cascade {
    let home = caelum_config::paths::config_home();
    let mut files = vec![
        KConfig::open(&home.join("kdeglobals")),
        KConfig::open(&home.join("kdedefaults/kdeglobals")),
    ];
    let sys = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty());
    for dir in sys
        .as_deref()
        .unwrap_or("/etc/xdg")
        .split(':')
        .filter(|s| !s.is_empty())
    {
        files.push(KConfig::open(&Path::new(dir).join("kdeglobals")));
    }
    Cascade(files)
}

/// `DefaultWallpaper::defaultWallpaperPackage()`: the look-and-feel's
/// wallpaper package, else `Next`.
pub fn default_package(globals: &Cascade, data: &[PathBuf]) -> Option<PathBuf> {
    let lnf = globals
        .get(&["KDE"], "LookAndFeelPackage")
        .filter(|s| !s.is_empty())
        .unwrap_or("org.kde.breeze.desktop");
    let locate = |rel: &str| data.iter().map(|d| d.join(rel)).find(|p| p.is_dir());
    let image = locate(&format!("plasma/look-and-feel/{lnf}"))
        .map(|p| KConfig::open(&p.join("contents/defaults")))
        .and_then(|d| d.get(&["Wallpaper"], "Image").map(str::to_owned))
        .filter(|s| !s.is_empty());
    let valid = |p: &PathBuf| p.join("contents/images").is_dir();
    image
        .and_then(|name| locate(&format!("wallpapers/{name}")).filter(valid))
        .or_else(|| locate("wallpapers/Next").filter(valid))
}

/// The file to show on an output of `target` pixels: the configured
/// wallpaper or Plasma's default, a package resolved to one image.
pub fn resolve(configured: Option<&Path>, dark: bool, target: (u32, u32)) -> Option<PathBuf> {
    let path = match configured {
        Some(p) => caelum_config::paths::expand_tilde(p),
        None => default_package(&kdeglobals(), &data_dirs())?,
    };
    if path.is_dir() {
        package_image(&path, target, dark)
    } else {
        path.is_file().then_some(path)
    }
}

/// `WallpaperPackage::findPreferredImageInPackage`: the entry whose
/// `WxH` name is nearest the target (aspect mismatch weighs 25000 per
/// unit, scaling up twice as much as down), from `images_dark` when dark
/// and it has one.
pub fn package_image(dir: &Path, target: (u32, u32), dark: bool) -> Option<PathBuf> {
    let (tw, th) = if target.0 == 0 || target.1 == 0 {
        (1920, 1080)
    } else {
        target
    };
    let best = |folder: &str| -> Option<PathBuf> {
        let entries = std::fs::read_dir(dir.join("contents").join(folder)).ok()?;
        let mut best: Option<(f64, PathBuf)> = None;
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let stem = name.split('.').next().unwrap_or("");
            let Some((w, h)) = stem
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            else {
                continue;
            };
            if w == 0 || h == 0 {
                continue;
            }
            let d = distance((w, h), (tw, th));
            if best.as_ref().is_none_or(|(b, _)| d < *b) {
                best = Some((d, e.path()));
            }
        }
        best.map(|b| b.1)
    };
    let dark_image = if dark { best("images_dark") } else { None };
    dark_image.or_else(|| best("images"))
}

fn distance((w, h): (u32, u32), (tw, th): (u32, u32)) -> f64 {
    let aspect = |w: u32, h: u32| f64::from(w) / f64::from(h);
    let delta = f64::from(w) - f64::from(tw);
    let delta = if delta >= 0.0 { delta } else { -delta * 2.0 };
    (aspect(w, h) - aspect(tw, th)).abs() * 25000.0 + delta
}

/// Decode a JPEG XL, JPEG or PNG file.
pub fn decode(path: &Path) -> Result<Pixels, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bad = |e: String| format!("{}: {e}", path.display());
    let pack =
        |r: u8, g: u8, b: u8| 0xff00_0000 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
    if bytes.starts_with(&[0xff, 0x0a]) || bytes.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n") {
        decode_jxl(&bytes).map_err(bad)
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        use zune_jpeg::zune_core::colorspace::ColorSpace;
        use zune_jpeg::zune_core::options::DecoderOptions;
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
        let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&bytes), opts);
        let rgb = dec.decode().map_err(|e| bad(format!("{e:?}")))?;
        let info = dec.info().ok_or_else(|| bad("no JPEG header".into()))?;
        let data = rgb
            .chunks_exact(3)
            .map(|p| pack(p[0], p[1], p[2]))
            .collect();
        Ok(Pixels {
            width: u32::from(info.width),
            height: u32::from(info.height),
            data,
        })
    } else {
        let img = wisp::image::Image::from_png(&bytes).map_err(|e| bad(format!("{e:?}")))?;
        // Premultiplied: dropping alpha composites over black.
        let data = img
            .pixels()
            .iter()
            .map(|p| 0xff00_0000 | (p & 0x00ff_ffff))
            .collect();
        Ok(Pixels {
            width: img.width(),
            height: img.height(),
            data,
        })
    }
}

fn decode_jxl(bytes: &[u8]) -> Result<Pixels, String> {
    use jxl_oxide::{EnumColourEncoding, JxlImage, RenderingIntent};
    let mut image = JxlImage::builder()
        .read(std::io::Cursor::new(bytes))
        .map_err(|e| e.to_string())?;
    image.request_color_encoding(EnumColourEncoding::srgb(RenderingIntent::Relative));
    let render = image.render_frame(0).map_err(|e| e.to_string())?;
    let mut stream = render.stream();
    let (w, h, ch) = (stream.width(), stream.height(), stream.channels() as usize);
    let mut buf = vec![0u8; w as usize * h as usize * ch];
    stream.write_to_buffer(&mut buf);
    // Over black, as the greeter's window draws a translucent picture.
    let over = |v: u8, a: u8| (u32::from(v) * u32::from(a) + 127) / 255;
    let data = match ch {
        1 => buf
            .iter()
            .map(|&v| 0xff00_0000 | (u32::from(v) * 0x01_0101))
            .collect(),
        2 => buf
            .chunks_exact(2)
            .map(|p| 0xff00_0000 | (over(p[0], p[1]) * 0x01_0101))
            .collect(),
        3 => buf
            .chunks_exact(3)
            .map(|p| 0xff00_0000 | u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]))
            .collect(),
        _ => buf
            .chunks_exact(ch)
            .map(|p| {
                0xff00_0000 | over(p[0], p[3]) << 16 | over(p[1], p[3]) << 8 | over(p[2], p[3])
            })
            .collect(),
    };
    Ok(Pixels {
        width: w,
        height: h,
        data,
    })
}

/// The image as Plasma's `Image` item draws it at `w × h` with `fill`
/// (smooth scaling: an area average when shrinking, bilinear when
/// growing); uncovered parts are black.
pub fn place(src: &Pixels, fill: Fill, w: u32, h: u32) -> Pixels {
    let (sw, sh) = (f64::from(src.width), f64::from(src.height));
    let (fw, fh) = (f64::from(w), f64::from(h));
    let mut out = Pixels {
        width: w,
        height: h,
        data: vec![0xff00_0000; w as usize * h as usize],
    };
    if src.width == 0 || src.height == 0 || w == 0 || h == 0 {
        return out;
    }
    match fill {
        Fill::Tile => {
            // Tiles centred like `Image.Tile`.
            let ox = (i64::from(w) - i64::from(src.width)).div_euclid(2);
            let oy = (i64::from(h) - i64::from(src.height)).div_euclid(2);
            for y in 0..h as usize {
                let sy = (y as i64 - oy).rem_euclid(i64::from(src.height)) as usize;
                for x in 0..w as usize {
                    let sx = (x as i64 - ox).rem_euclid(i64::from(src.width)) as usize;
                    out.data[y * w as usize + x] = src.data[sy * src.width as usize + sx];
                }
            }
            return out;
        }
        Fill::Center => {
            let (dw, dh) = (src.width.min(w), src.height.min(h));
            let (sx0, sy0) = ((src.width - dw) / 2, (src.height - dh) / 2);
            let (dx0, dy0) = ((w - dw) / 2, (h - dh) / 2);
            for y in 0..dh {
                let s = ((sy0 + y) * src.width + sx0) as usize;
                let d = ((dy0 + y) * w + dx0) as usize;
                out.data[d..d + dw as usize].copy_from_slice(&src.data[s..s + dw as usize]);
            }
            return out;
        }
        _ => {}
    }
    // Source window (x, y, width, height) and destination rectangle.
    let (crop, dst) = match fill {
        Fill::Cover => {
            let s = (fw / sw).max(fh / sh);
            let (cw, ch) = (fw / s, fh / s);
            (((sw - cw) / 2.0, (sh - ch) / 2.0, cw, ch), (0, 0, w, h))
        }
        Fill::Contain => {
            let s = (fw / sw).min(fh / sh);
            let (dw, dh) = (
                ((sw * s).round() as u32).clamp(1, w),
                ((sh * s).round() as u32).clamp(1, h),
            );
            ((0.0, 0.0, sw, sh), ((w - dw) / 2, (h - dh) / 2, dw, dh))
        }
        _ => ((0.0, 0.0, sw, sh), (0, 0, w, h)),
    };
    let scaled = resample(src, crop, dst.2, dst.3);
    for y in 0..dst.3 as usize {
        let d = (dst.1 as usize + y) * w as usize + dst.0 as usize;
        out.data[d..d + dst.2 as usize]
            .copy_from_slice(&scaled[y * dst.2 as usize..(y + 1) * dst.2 as usize]);
    }
    out
}

/// Per output sample: the source indices and weights along one axis.
fn taps(start: f64, span: f64, n: u32, len: u32) -> Vec<Vec<(u32, f32)>> {
    let scale = span / f64::from(n);
    let last = f64::from(len - 1);
    (0..n)
        .map(|i| {
            if scale <= 1.0 {
                // Growing: bilinear at the sample's centre.
                let c = (start + (f64::from(i) + 0.5) * scale - 0.5).clamp(0.0, last);
                let (i0, t) = (c.floor(), c - c.floor());
                let i1 = (i0 + 1.0).min(last);
                vec![(i0 as u32, (1.0 - t) as f32), (i1 as u32, t as f32)]
            } else {
                // Shrinking: the area the output pixel covers.
                let (a, b) = (
                    start + f64::from(i) * scale,
                    start + f64::from(i + 1) * scale,
                );
                let mut v = Vec::with_capacity(scale.ceil() as usize + 1);
                let mut x = a.floor();
                while x < b {
                    let cover = (b.min(x + 1.0) - a.max(x)) / scale;
                    if cover > 0.0 {
                        v.push((x.clamp(0.0, last) as u32, cover as f32));
                    }
                    x += 1.0;
                }
                v
            }
        })
        .collect()
}

/// Separable resample of the window `crop` of `src` to `w × h`.
fn resample(src: &Pixels, crop: (f64, f64, f64, f64), w: u32, h: u32) -> Vec<u32> {
    let xt = taps(crop.0, crop.2, w, src.width);
    let yt = taps(crop.1, crop.3, h, src.height);
    let (y0, y1) = yt
        .iter()
        .flatten()
        .fold((u32::MAX, 0), |(lo, hi), &(i, _)| (lo.min(i), hi.max(i)));
    // Horizontal pass over the rows the vertical pass reads.
    let rows = (y1 - y0 + 1) as usize;
    let mut mid = vec![[0f32; 3]; rows * w as usize];
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(16);
    let per = rows.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (k, chunk) in mid.chunks_mut(per * w as usize).enumerate() {
            let xt = &xt;
            s.spawn(move || {
                for (r, out) in chunk.chunks_mut(w as usize).enumerate() {
                    let sy = y0 as usize + k * per + r;
                    let row = &src.data[sy * src.width as usize..(sy + 1) * src.width as usize];
                    for (o, t) in out.iter_mut().zip(xt) {
                        let mut acc = [0f32; 3];
                        for &(i, wgt) in t {
                            let p = row[i as usize];
                            acc[0] += ((p >> 16) & 0xff) as f32 * wgt;
                            acc[1] += ((p >> 8) & 0xff) as f32 * wgt;
                            acc[2] += (p & 0xff) as f32 * wgt;
                        }
                        *o = acc;
                    }
                }
            });
        }
    });
    let mut out = vec![0u32; w as usize * h as usize];
    let per = (h as usize).div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (k, chunk) in out.chunks_mut(per * w as usize).enumerate() {
            let (yt, mid) = (&yt, &mid);
            s.spawn(move || {
                for (r, row) in chunk.chunks_mut(w as usize).enumerate() {
                    let t = &yt[k * per + r];
                    for (x, o) in row.iter_mut().enumerate() {
                        let mut acc = [0f32; 3];
                        for &(i, wgt) in t {
                            let m = mid[(i - y0) as usize * w as usize + x];
                            acc[0] += m[0] * wgt;
                            acc[1] += m[1] * wgt;
                            acc[2] += m[2] * wgt;
                        }
                        let q = |v: f32| (v + 0.5).clamp(0.0, 255.0) as u32;
                        *o = 0xff00_0000 | q(acc[0]) << 16 | q(acc[1]) << 8 | q(acc[2]);
                    }
                }
            });
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let home = std::env::var("HOME").expect("HOME");
        let d = PathBuf::from(home).join(format!(
            ".cache/caelum-test/lock-wallpaper-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn plasma_dark_rule() {
        assert!(is_dark(Color::rgb(32, 35, 38)), "BreezeDark");
        assert!(!is_dark(Color::rgb(239, 240, 241)), "Breeze");
    }

    #[test]
    fn package_picks_the_nearest_size_and_the_dark_variant() {
        let d = scratch("pkg");
        for (folder, names) in [
            (
                "images",
                ["1920x1080.png", "3840x2160.png", "1280x1024.png"],
            ),
            (
                "images_dark",
                ["1920x1080.jxl", "2560x1440.jxl", "1024x768.jxl"],
            ),
        ] {
            std::fs::create_dir_all(d.join("contents").join(folder)).unwrap();
            for n in names {
                std::fs::write(d.join("contents").join(folder).join(n), b"").unwrap();
            }
        }
        let name = |p: Option<PathBuf>| p.unwrap().strip_prefix(&d).unwrap().display().to_string();
        assert_eq!(
            name(package_image(&d, (1920, 1080), false)),
            "contents/images/1920x1080.png"
        );
        // 2880x1620 is 960 px from either; scaling 1920x1080 up costs twice.
        assert_eq!(
            name(package_image(&d, (2880, 1620), false)),
            "contents/images/3840x2160.png"
        );
        assert_eq!(
            name(package_image(&d, (2560, 1440), true)),
            "contents/images_dark/2560x1440.jxl"
        );
        assert_eq!(
            name(package_image(&d, (1280, 1024), true)),
            "contents/images_dark/1024x768.jxl",
            "aspect first"
        );
    }

    #[test]
    fn default_follows_the_look_and_feel() {
        let d = scratch("lnf");
        let lnf = d.join("plasma/look-and-feel/org.example.desktop/contents");
        std::fs::create_dir_all(&lnf).unwrap();
        std::fs::write(lnf.join("defaults"), "[Wallpaper]\nImage=Example\n").unwrap();
        std::fs::create_dir_all(d.join("wallpapers/Example/contents/images")).unwrap();
        std::fs::create_dir_all(d.join("wallpapers/Next/contents/images")).unwrap();
        let globals = Cascade(vec![KConfig::parse(
            "[KDE]\nLookAndFeelPackage=org.example.desktop\n",
        )]);
        assert_eq!(
            default_package(&globals, std::slice::from_ref(&d)),
            Some(d.join("wallpapers/Example"))
        );
        let other = Cascade(vec![KConfig::parse(
            "[KDE]\nLookAndFeelPackage=org.missing.desktop\n",
        )]);
        assert_eq!(
            default_package(&other, std::slice::from_ref(&d)),
            Some(d.join("wallpapers/Next")),
            "falls back to Next"
        );
    }

    #[test]
    fn cover_crops_the_middle_and_averages_areas() {
        // 4x2 source: left half black, right half white; cover to 2x2
        // keeps the middle 2x2: one black column, one white.
        let k = 0xff00_0000;
        let wh = 0xffff_ffff;
        let src = Pixels {
            width: 4,
            height: 2,
            data: vec![k, k, wh, wh, k, k, wh, wh],
        };
        let out = place(&src, Fill::Cover, 2, 2);
        assert_eq!(out.data, vec![k, wh, k, wh]);
        // Shrinking 4x2 → 2x1 averages each 2x2 block.
        let src = Pixels {
            width: 4,
            height: 2,
            data: vec![k, wh, k, k, wh, k, k, k],
        };
        let out = place(&src, Fill::Stretch, 2, 1);
        assert_eq!(out.data, vec![0xff80_8080, k]);
        // Contain leaves black bars.
        let src = Pixels {
            width: 2,
            height: 1,
            data: vec![wh, wh],
        };
        assert_eq!(place(&src, Fill::Contain, 2, 2).data, vec![wh, wh, k, k]);
    }
}
