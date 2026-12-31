//! Still wallpapers: decode once, scale once to the output (D8).
//!
//! JPEG through zune-jpeg, PNG through wisp's own decoder. Pixels are
//! `0xffRRGGBB` words, the `wl_shm` XRGB8888 layout, written straight into
//! the shared buffer the compositor reads.

use caelum_config::Fill;
use std::io;
use std::path::Path;

/// A decoded image: `0xffRRGGBB`, rows top to bottom.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u32>,
}

/// Decodes a JPEG or PNG file (by content, not by name).
pub fn decode(path: &Path) -> io::Result<Pixels> {
    let bytes = std::fs::read(path)?;
    let bad = |e: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    };
    if bytes.starts_with(&[0xff, 0xd8]) {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        use zune_jpeg::zune_core::colorspace::ColorSpace;
        use zune_jpeg::zune_core::options::DecoderOptions;
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
        let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&bytes), opts);
        let rgb = dec.decode().map_err(|e| bad(format!("{e:?}")))?;
        let info = dec.info().ok_or_else(|| bad("no JPEG header".into()))?;
        let (width, height) = (u32::from(info.width), u32::from(info.height));
        let data = rgb
            .chunks_exact(3)
            .map(|p| 0xff00_0000 | u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]))
            .collect();
        Ok(Pixels {
            width,
            height,
            data,
        })
    } else {
        let img = wisp::image::Image::from_png(&bytes).map_err(|e| bad(format!("{e:?}")))?;
        // wisp keeps premultiplied ARGB: dropping alpha composites over black.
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

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Px {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Where the image goes for `fill` on a `W×H` output: the part of the
/// source used and where it lands. Cover crops centrally to the output's
/// aspect (`cover_crop_*_fits` in Desktop.lean), contain fits inside with
/// bars, center places 1:1 (cropping when larger), stretch uses all of
/// both. Tile is handled by `fit` directly.
pub fn placement(w: u32, h: u32, ow: u32, oh: u32, fill: Fill) -> (Px, Px) {
    let full_src = Px { x: 0, y: 0, w, h };
    let full_dst = Px {
        x: 0,
        y: 0,
        w: ow,
        h: oh,
    };
    let (w64, h64, ow64, oh64) = (u64::from(w), u64::from(h), u64::from(ow), u64::from(oh));
    match fill {
        Fill::Stretch | Fill::Tile => (full_src, full_dst),
        Fill::Cover => {
            if oh64 * w64 <= ow64 * h64 {
                // The output is wider: use the full width, a band of rows.
                let ch = (w64 * oh64 / ow64).max(1) as u32;
                (
                    Px {
                        x: 0,
                        y: (h - ch) / 2,
                        w,
                        h: ch,
                    },
                    full_dst,
                )
            } else {
                let cw = (h64 * ow64 / oh64).max(1) as u32;
                (
                    Px {
                        x: (w - cw) / 2,
                        y: 0,
                        w: cw,
                        h,
                    },
                    full_dst,
                )
            }
        }
        Fill::Contain => {
            if oh64 * w64 <= ow64 * h64 {
                let dw = (w64 * oh64 / h64).max(1) as u32;
                (
                    full_src,
                    Px {
                        x: (ow - dw) / 2,
                        y: 0,
                        w: dw,
                        h: oh,
                    },
                )
            } else {
                let dh = (h64 * ow64 / w64).max(1) as u32;
                (
                    full_src,
                    Px {
                        x: 0,
                        y: (oh - dh) / 2,
                        w: ow,
                        h: dh,
                    },
                )
            }
        }
        Fill::Center => {
            let (cw, ch) = (w.min(ow), h.min(oh));
            (
                Px {
                    x: (w - cw) / 2,
                    y: (h - ch) / 2,
                    w: cw,
                    h: ch,
                },
                Px {
                    x: (ow - cw) / 2,
                    y: (oh - ch) / 2,
                    w: cw,
                    h: ch,
                },
            )
        }
    }
}

/// Fills `out` (an `ow×oh` XRGB buffer) with `img` placed by `fill`, black
/// elsewhere. Done once per output and image.
pub fn fit(img: &Pixels, out: &mut [u32], ow: u32, oh: u32, fill: Fill) {
    let black = 0xff00_0000;
    if fill == Fill::Tile {
        for y in 0..oh {
            let src = &img.data[(y % img.height * img.width) as usize..][..img.width as usize];
            let row = &mut out[(y * ow) as usize..][..ow as usize];
            for (x, p) in row.iter_mut().enumerate() {
                *p = src[x % img.width as usize];
            }
        }
        return;
    }
    let (s, d) = placement(img.width, img.height, ow, oh, fill);
    if (d.w, d.h) != (ow, oh) {
        out.fill(black);
    }
    resample(img, s, out, ow, d);
}

/// Area-weighted resampling of `src` (a rectangle of `img`) onto `dst` of
/// `out`: a tent filter whose support grows with the reduction, separable,
/// in 16.16 fixed point. 1:1 is a plain copy.
fn resample(img: &Pixels, src: Px, out: &mut [u32], ow: u32, dst: Px) {
    if (src.w, src.h) == (dst.w, dst.h) {
        for y in 0..dst.h {
            let from = &img.data[((src.y + y) * img.width + src.x) as usize..][..src.w as usize];
            out[((dst.y + y) * ow + dst.x) as usize..][..dst.w as usize].copy_from_slice(from);
        }
        return;
    }
    let xw = weights(src.w, dst.w);
    let yw = weights(src.h, dst.h);
    // Horizontal pass into planar rows of the source band: dst.w × src.h.
    let mut mid = vec![[0u32; 3]; (dst.w * src.h) as usize];
    for y in 0..src.h {
        let row = &img.data[((src.y + y) * img.width + src.x) as usize..][..src.w as usize];
        for (x, (start, ws)) in xw.iter().enumerate() {
            let mut acc = [0u64; 3];
            for (k, &wgt) in ws.iter().enumerate() {
                let p = row[*start as usize + k];
                acc[0] += u64::from(wgt) * u64::from(p >> 16 & 0xff);
                acc[1] += u64::from(wgt) * u64::from(p >> 8 & 0xff);
                acc[2] += u64::from(wgt) * u64::from(p & 0xff);
            }
            // Keep 8 fractional bits for the second pass.
            mid[(y * dst.w) as usize + x] = acc.map(|c| (c >> 8) as u32);
        }
    }
    for (y, (start, ws)) in yw.iter().enumerate() {
        let line = &mut out[((dst.y + y as u32) * ow + dst.x) as usize..][..dst.w as usize];
        for (x, p) in line.iter_mut().enumerate() {
            let mut acc = [0u64; 3];
            for (k, &wgt) in ws.iter().enumerate() {
                let m = mid[((*start as usize + k) * dst.w as usize) + x];
                for c in 0..3 {
                    acc[c] += u64::from(wgt) * u64::from(m[c]);
                }
            }
            // 16 + 8 fractional bits, rounded.
            let c = acc.map(|v| ((v + (1 << 23)) >> 24).min(255) as u32);
            *p = 0xff00_0000 | c[0] << 16 | c[1] << 8 | c[2];
        }
    }
}

/// For each output index, the first source index and the weights (summing
/// to 65536) of a tent filter of radius `max(1, src/dst)` around the
/// output pixel's centre mapped into the source.
fn weights(src: u32, dst: u32) -> Vec<(u32, Vec<u32>)> {
    let scale = f64::from(src) / f64::from(dst);
    let radius = scale.max(1.0);
    (0..dst)
        .map(|i| {
            let c = (f64::from(i) + 0.5) * scale - 0.5;
            let lo = ((c - radius).ceil().max(0.0) as u32).min(src - 1);
            let hi = ((c + radius).floor().max(0.0) as u32).min(src - 1);
            let raw: Vec<f64> = (lo..=hi)
                .map(|j| (1.0 - (f64::from(j) - c).abs() / radius).max(0.0))
                .collect();
            let sum: f64 = raw.iter().sum();
            let mut ws: Vec<u32> = if sum > 0.0 {
                raw.iter()
                    .map(|w| (w / sum * 65536.0).round() as u32)
                    .collect()
            } else {
                vec![65536]
            };
            // Make the fixed-point weights sum to exactly 1.0.
            let total: u32 = ws.iter().sum();
            let max_i = ws
                .iter()
                .enumerate()
                .max_by_key(|(_, w)| **w)
                .map_or(0, |(i, _)| i);
            ws[max_i] = (ws[max_i] + 65536).saturating_sub(total);
            (lo, ws)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, c: u32) -> Pixels {
        Pixels {
            width: w,
            height: h,
            data: vec![c; (w * h) as usize],
        }
    }

    #[test]
    fn placements_match_the_fill_modes() {
        // 4:3 image on a 16:9 output.
        assert_eq!(
            placement(1600, 1200, 1920, 1080, Fill::Cover).0,
            Px {
                x: 0,
                y: 150,
                w: 1600,
                h: 900
            }
        );
        assert_eq!(
            placement(1600, 1200, 1920, 1080, Fill::Contain).1,
            Px {
                x: 240,
                y: 0,
                w: 1440,
                h: 1080
            }
        );
        // Tall image on a wide output, the other branch of each.
        assert_eq!(
            placement(1000, 3000, 1920, 1080, Fill::Cover).0,
            Px {
                x: 0,
                y: 1219,
                w: 1000,
                h: 562
            }
        );
        assert_eq!(
            placement(3840, 1080, 1920, 1080, Fill::Cover).0,
            Px {
                x: 960,
                y: 0,
                w: 1920,
                h: 1080
            }
        );
        assert_eq!(
            placement(3840, 1080, 1920, 1080, Fill::Contain).1,
            Px {
                x: 0,
                y: 270,
                w: 1920,
                h: 540
            }
        );
        assert_eq!(
            placement(100, 50, 1920, 1080, Fill::Center).1,
            Px {
                x: 910,
                y: 515,
                w: 100,
                h: 50
            }
        );
        assert_eq!(
            placement(4000, 50, 1920, 1080, Fill::Center),
            (
                Px {
                    x: 1040,
                    y: 0,
                    w: 1920,
                    h: 50
                },
                Px {
                    x: 0,
                    y: 515,
                    w: 1920,
                    h: 50
                }
            )
        );
        // The user's fallback is the output's size: cover is the identity.
        assert_eq!(
            placement(1920, 1080, 1920, 1080, Fill::Cover),
            (
                Px {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080
                },
                Px {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080
                }
            )
        );
    }

    #[test]
    fn crops_stay_inside_for_many_shapes() {
        for (w, h) in [
            (1, 1),
            (7, 3),
            (3, 7),
            (1920, 1080),
            (1080, 1920),
            (5000, 17),
            (17, 5000),
        ] {
            for (ow, oh) in [(1920, 1080), (1080, 1920), (800, 600), (1, 1)] {
                for fill in [Fill::Cover, Fill::Contain, Fill::Center, Fill::Stretch] {
                    let (s, d) = placement(w, h, ow, oh, fill);
                    assert!(
                        s.w >= 1 && s.h >= 1 && s.x + s.w <= w && s.y + s.h <= h,
                        "{w}x{h} {fill:?} src {s:?}"
                    );
                    assert!(
                        d.w >= 1 && d.h >= 1 && d.x + d.w <= ow && d.y + d.h <= oh,
                        "{w}x{h} on {ow}x{oh} {fill:?} dst {d:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn scaling_keeps_flat_colour_and_averages_detail() {
        let mut out = vec![0; 30 * 20];
        fit(&solid(97, 61, 0xff12_3456), &mut out, 30, 20, Fill::Stretch);
        assert!(
            out.iter().all(|&p| p == 0xff12_3456),
            "flat colour survives the filter exactly"
        );
        // A 1-pixel checkerboard halved averages to grey.
        let data = (0..64 * 64)
            .map(|i| {
                if (i % 64 + i / 64) % 2 == 0 {
                    0xffff_ffff
                } else {
                    0xff00_0000
                }
            })
            .collect();
        let check = Pixels {
            width: 64,
            height: 64,
            data,
        };
        let mut out = vec![0; 32 * 32];
        fit(&check, &mut out, 32, 32, Fill::Stretch);
        for &p in &out[33..40] {
            let r = p >> 16 & 0xff;
            assert!((120..=135).contains(&r), "grey, got {r}");
        }
        // Upscaling a 2×1 image interpolates between the pixels.
        let two = Pixels {
            width: 2,
            height: 1,
            data: vec![0xff00_0000, 0xffff_ffff],
        };
        let mut out = vec![0; 8];
        fit(&two, &mut out, 8, 1, Fill::Stretch);
        let reds: Vec<u32> = out.iter().map(|p| p >> 16 & 0xff).collect();
        assert!(
            reds.windows(2).all(|w| w[0] <= w[1]),
            "monotone ramp {reds:?}"
        );
        assert_eq!((reds[0], reds[7]), (0, 255));
    }

    #[test]
    fn contain_and_center_leave_black_bars_and_tile_repeats() {
        let mut out = vec![7; 10 * 4];
        fit(&solid(2, 2, 0xffff_0000), &mut out, 10, 4, Fill::Contain);
        assert_eq!(out[0], 0xff00_0000);
        assert_eq!(out[5], 0xffff_0000);
        let img = Pixels {
            width: 2,
            height: 1,
            data: vec![1, 2],
        };
        let mut out = vec![0; 5 * 2];
        fit(&img, &mut out, 5, 2, Fill::Tile);
        assert_eq!(out, vec![1, 2, 1, 2, 1, 1, 2, 1, 2, 1]);
    }

    #[test]
    fn decodes_the_png_path() {
        let png = wisp::image::Image::from_premul(2, 1, vec![0xffff_0000, 0x8000_0080]).to_png();
        let d = crate::wallpaper::mailbox::tests::scratch("png");
        let p = d.join("a.png");
        std::fs::write(&p, png).unwrap();
        let img = decode(&p).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.data[0], 0xffff_0000);
        assert_eq!(img.data[1] & 0xffff_ff00, 0xff00_0000, "over black");
        assert!(
            (0x7f..=0x80).contains(&(img.data[1] & 0xff)),
            "half-transparent blue over black"
        );
        std::fs::remove_dir_all(d).unwrap();
    }
}
