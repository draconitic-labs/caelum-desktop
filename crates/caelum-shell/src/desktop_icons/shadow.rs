//! Plasma's drop shadows, baked once into the images the icons layer
//! paints: the label's (`ShadowedLabel`: offset 1,1, radius 4, spread
//! 0.35, black) and the icon's (`DropShadow`: offset 0,1, radius 5, spread
//! 0.05, black at 0.6). Qt's Gaussian has deviation `(radius + 1) / 3.3333`;
//! three box blurs of matched width stand in for it.

use wisp::image::Image;
use wisp::render::{DisplayList, Painter, Pixmap, Renderer};
use wisp::text::{Fonts, TextStyle};
use wisp::{Color, IRect, Point};

#[derive(Clone, Copy, Debug)]
pub struct Shadow {
    pub dx: f32,
    pub dy: f32,
    pub radius: f32,
    pub spread: f32,
    pub opacity: f32,
}

pub const LABEL: Shadow = Shadow {
    dx: 1.0,
    dy: 1.0,
    radius: 4.0,
    spread: 0.35,
    opacity: 1.0,
};
pub const ICON: Shadow = Shadow {
    dx: 0.0,
    dy: 1.0,
    radius: 5.0,
    spread: 0.05,
    opacity: 0.6,
};

impl Shadow {
    /// Logical pixels of room the shadow needs around its source.
    pub fn pad(&self) -> f32 {
        (self.radius + self.dx.abs().max(self.dy.abs())).ceil()
    }
}

/// Puts a black shadow under the premultiplied ARGB `px` (`w×h`, with room
/// for it at the edges), at `scale` device pixels per logical pixel.
pub fn apply(px: &mut [u32], w: usize, h: usize, s: Shadow, scale: f32) {
    let mut a: Vec<f32> = vec![0.0; w * h];
    let (ox, oy) = (
        (s.dx * scale).round() as isize,
        (s.dy * scale).round() as isize,
    );
    for y in 0..h as isize {
        for x in 0..w as isize {
            let (sx, sy) = (x - ox, y - oy);
            if sx >= 0 && sy >= 0 && (sx as usize) < w && (sy as usize) < h {
                a[y as usize * w + x as usize] =
                    (px[sy as usize * w + sx as usize] >> 24) as f32 / 255.0;
            }
        }
    }
    let sigma = (s.radius + 1.0) / 3.3333 * scale;
    blur(&mut a, w, h, sigma);
    let gain = 1.0 / (1.0 - s.spread).max(0.01);
    for (p, sa) in px.iter_mut().zip(a) {
        let shadow = (sa * gain).min(1.0) * s.opacity;
        let ta = (*p >> 24) as f32 / 255.0;
        // Source over the black shadow: colour stays, alpha adds.
        let out_a = ta + shadow * (1.0 - ta);
        *p = (*p & 0x00ff_ffff) | (((out_a * 255.0).round() as u32).min(255) << 24);
    }
}

/// Three box blurs approximating a Gaussian of deviation `sigma`.
fn blur(a: &mut [f32], w: usize, h: usize, sigma: f32) {
    if sigma < 0.3 {
        return;
    }
    // Box widths for three passes (Kovesi, "Fast almost-Gaussian filtering").
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let mut wl = ideal.floor() as usize;
    if wl.is_multiple_of(2) {
        wl -= 1;
    }
    let wu = wl + 2;
    let m = ((12.0 * sigma * sigma - 3.0 * (wl * wl) as f32 - 12.0 * wl as f32 - 9.0)
        / (-4.0 * wl as f32 - 4.0))
        .round() as usize;
    let mut tmp = vec![0.0; a.len()];
    for pass in 0..3 {
        let r = (if pass < m { wl } else { wu }) / 2;
        box_h(a, &mut tmp, w, h, r);
        box_v(&tmp, a, w, h, r);
    }
}

fn box_h(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f32;
    for y in 0..h {
        let row = &src[y * w..][..w];
        let mut acc: f32 = (0..=r.min(w - 1)).map(|i| row[i]).sum();
        for x in 0..w {
            dst[y * w + x] = acc * norm;
            if x + r + 1 < w {
                acc += row[x + r + 1];
            }
            if x >= r {
                acc -= row[x - r];
            }
        }
    }
}

fn box_v(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f32;
    for x in 0..w {
        let mut acc: f32 = (0..=r.min(h - 1)).map(|i| src[i * w + x]).sum();
        for y in 0..h {
            dst[y * w + x] = acc * norm;
            if y + r + 1 < h {
                acc += src[(y + r + 1) * w + x];
            }
            if y >= r {
                acc -= src[(y - r) * w + x];
            }
        }
    }
}

/// How a label is drawn: font, box width, line pitch, device scale and
/// opacity (hidden files are drawn at 0.6).
pub struct LabelLook<'a> {
    pub style: &'a TextStyle,
    pub box_w: f32,
    pub line_h: f32,
    pub scale: f32,
    pub opacity: f32,
}

/// Renders label lines, centred in the look's box, white with the label
/// shadow. The image is the box plus [`LABEL`]'s padding on every side.
pub fn label_image(
    renderer: &mut Renderer,
    fonts: &mut Fonts,
    lines: &[String],
    look: &LabelLook,
) -> Image {
    let LabelLook {
        style,
        box_w,
        line_h,
        scale,
        opacity,
    } = *look;
    let pad = LABEL.pad();
    let (lw, lh) = (box_w + 2.0 * pad, line_h * lines.len() as f32 + 2.0 * pad);
    let (pw, ph) = ((lw * scale).ceil() as i32, (lh * scale).ceil() as i32);
    let mut list = DisplayList::default();
    {
        let mut p = Painter::new(&mut list, scale, IRect::new(0, 0, pw, ph));
        for (i, line) in lines.iter().enumerate() {
            let layout = fonts.layout(line, style, None);
            let x = pad + ((box_w - layout.size.w) / 2.0).max(0.0);
            let y = pad + i as f32 * line_h + (line_h - layout.size.h) / 2.0;
            let white = Color::rgba(255, 255, 255, (opacity * 255.0) as u8);
            p.text(&layout, Point::new(x.round(), y.round()), white);
        }
    }
    let mut pix = Pixmap::new(pw, ph);
    renderer.render(
        &list,
        &mut pix.target(),
        &[IRect::new(0, 0, pw, ph)],
        fonts,
        Color::TRANSPARENT,
    );
    apply(
        &mut pix.data,
        pw as usize,
        ph as usize,
        Shadow { opacity, ..LABEL },
        scale,
    );
    Image::from_premul(pw as u32, ph as u32, pix.data)
}

/// `icon` with the icon shadow, padded by [`ICON`]'s padding (at the
/// icon's own pixel density `scale`).
pub fn icon_image(icon: &Image, scale: f32, opacity: f32) -> Image {
    let pad = (ICON.pad() * scale).ceil() as usize;
    let (iw, ih) = (icon.width() as usize, icon.height() as usize);
    let (w, h) = (iw + 2 * pad, ih + 2 * pad);
    let mut px = vec![0u32; w * h];
    let fade = |p: u32| -> u32 {
        if opacity >= 1.0 {
            return p;
        }
        let ch = |shift: u32| ((((p >> shift) & 0xff) as f32 * opacity).round() as u32) << shift;
        ch(24) | ch(16) | ch(8) | ch(0)
    };
    for y in 0..ih {
        for x in 0..iw {
            px[(y + pad) * w + x + pad] = fade(icon.pixels()[y * iw + x]);
        }
    }
    apply(
        &mut px,
        w,
        h,
        Shadow {
            opacity: ICON.opacity * opacity,
            ..ICON
        },
        scale,
    );
    Image::from_premul(w as u32, h as u32, px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shadow_falls_down_right_and_keeps_the_source() {
        let (w, h) = (21, 21);
        let mut px = vec![0u32; w * h];
        px[10 * w + 10] = 0xffff_ffff;
        apply(&mut px, w, h, LABEL, 1.0);
        assert_eq!(px[10 * w + 10], 0xffff_ffff, "the source is on top");
        let alpha = |x: usize, y: usize| px[y * w + x] >> 24;
        assert!(alpha(11, 11) > alpha(9, 9), "offset down and right");
        assert!(alpha(11, 11) > 0 && alpha(20, 20) == 0);
        // The shadow is black: colour channels stay zero outside the source.
        assert_eq!(px[11 * w + 11] & 0x00ff_ffff, 0);
    }

    #[test]
    fn the_blur_keeps_mass() {
        let (w, h) = (41, 41);
        let mut a = vec![0.0f32; w * h];
        a[20 * w + 20] = 1.0;
        blur(&mut a, w, h, 1.8);
        let sum: f32 = a.iter().sum();
        assert!((sum - 1.0).abs() < 1e-3, "{sum}");
        assert!(a[20 * w + 20] < 0.2 && a[20 * w + 22] > 0.0);
    }

    #[test]
    fn icon_images_grow_by_the_padding() {
        let icon = Image::from_premul(4, 4, vec![0xff10_2030; 16]);
        let img = icon_image(&icon, 1.0, 1.0);
        let pad = ICON.pad() as u32;
        assert_eq!((img.width(), img.height()), (4 + 2 * pad, 4 + 2 * pad));
        assert_eq!(
            img.pixels()[(pad * img.width() + pad) as usize],
            0xff10_2030
        );
    }
}
