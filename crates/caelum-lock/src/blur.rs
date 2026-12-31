//! Plasma's lock-screen background on the CPU: Breeze's `WallpaperFader`
//! (a Qt5Compat `FastBlur` of radius `50·f`, then a colour matrix) as
//! keyframes and a packed crossfade.
//!
//! The pyramid does not depend on the factor `f`; a frame at `f` is
//! `M(f)[Σ wₖ(f)·Uₖ]`, `Uₖ` level `k` sampled bilinearly. Keyframes at
//! `f = j/n` are computed once, and a frame between two of them is one
//! carry-free two-channel lerp per pixel, exact at
//! every keyframe (LS5).

use crate::wallpaper::Pixels;

/// `WallpaperFader`'s blur radius at `f = 1`.
pub const RADIUS: f32 = 50.0;

/// One pyramid level: 8-bit RGB (`0xffRRGGBB`), as Qt's textures hold it.
#[derive(Clone)]
struct Level {
    w: usize,
    h: usize,
    px: Vec<u32>,
}

fn rgb(p: u32) -> [f32; 3] {
    [
        ((p >> 16) & 0xff) as f32,
        ((p >> 8) & 0xff) as f32,
        (p & 0xff) as f32,
    ]
}

fn pack(c: [f32; 3]) -> u32 {
    let q = |v: f32| (v + 0.5).clamp(0.0, 255.0) as u32;
    0xff00_0000 | q(c[0]) << 16 | q(c[1]) << 8 | q(c[2])
}

impl Level {
    /// Bilinear sample at texel coordinates (`u·w − 0.5`), edges clamped.
    fn sample(&self, x: f32, y: f32) -> [f32; 3] {
        let x = x.clamp(0.0, (self.w - 1) as f32);
        let y = y.clamp(0.0, (self.h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let p = |xx: usize, yy: usize| rgb(self.px[yy * self.w + xx]);
        let (a, b, c, d) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
        let mut o = [0f32; 3];
        for i in 0..3 {
            let top = a[i] + (b[i] - a[i]) * fx;
            let bot = c[i] + (d[i] - c[i]) * fx;
            o[i] = top + (bot - top) * fy;
        }
        o
    }
}

/// Rows `0..h` split over threads; `f(y, row)` fills one row of `w`.
fn par_rows(out: &mut [u32], w: usize, f: impl Fn(usize, &mut [u32]) + Sync) {
    let h = out.len() / w.max(1);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(16);
    let per = h.div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (k, chunk) in out.chunks_mut(per * w).enumerate() {
            let f = &f;
            s.spawn(move || {
                for (r, row) in chunk.chunks_mut(w).enumerate() {
                    f(k * per + r, row);
                }
            });
        }
    });
}

/// `FastBlur`'s six levels: level 1 is the source; level `k+1` is half of
/// the 32-aligned size, each texel the mean of four bilinear taps of level
/// `k` at `(±1, ±0.36)` steps of the coarser level (`fastblur_internal`).
pub struct Pyramid {
    levels: Vec<Level>,
}

impl Pyramid {
    pub fn new(base: &Pixels) -> Pyramid {
        let (w, h) = (base.width as usize, base.height as usize);
        let mut levels = vec![Level {
            w,
            h,
            px: base.data.clone(),
        }];
        let (mut lw, mut lh) = (w.div_ceil(32) * 32, h.div_ceil(32) * 32);
        const TAPS: [(f32, f32); 4] = [(1.0, 0.36), (0.36, -1.0), (-0.36, 1.0), (-1.0, -0.36)];
        for _ in 1..6 {
            (lw, lh) = (lw / 2, lh / 2);
            let src = levels.last().expect("level 1 exists");
            let mut px = vec![0u32; lw * lh];
            let (sw, sh) = (src.w as f32, src.h as f32);
            par_rows(&mut px, lw, |y, row| {
                let v = (y as f32 + 0.5) / lh as f32;
                for (x, o) in row.iter_mut().enumerate() {
                    let u = (x as f32 + 0.5) / lw as f32;
                    let mut acc = [0f32; 3];
                    for (a, b) in TAPS {
                        let s = src.sample(
                            (u + a / lw as f32) * sw - 0.5,
                            (v + b / lh as f32) * sh - 0.5,
                        );
                        for i in 0..3 {
                            acc[i] += s[i] * 0.25;
                        }
                    }
                    *o = pack(acc);
                }
            });
            levels.push(Level { w: lw, h: lh, px });
        }
        Pyramid { levels }
    }

    /// The blurred and colour-processed image at factor `f`, at the
    /// source's size: the reference every keyframe is.
    pub fn frame(&self, f: f32, light: bool) -> Vec<u32> {
        let (w, h) = (self.levels[0].w, self.levels[0].h);
        let weights = weights(RADIUS * f);
        let m = Matrix::new(f, light);
        let mut out = vec![0u32; w * h];
        par_rows(&mut out, w, |y, row| {
            let v = (y as f32 + 0.5) / h as f32;
            for (x, o) in row.iter_mut().enumerate() {
                let u = (x as f32 + 0.5) / w as f32;
                let mut acc = [0f32; 3];
                for (l, &wk) in self.levels.iter().zip(&weights) {
                    if wk > 0.0 {
                        let s = l.sample(u * l.w as f32 - 0.5, v * l.h as f32 - 0.5);
                        for i in 0..3 {
                            acc[i] += s[i] * wk;
                        }
                    }
                }
                // The blur lands in an 8-bit texture before the matrix.
                *o = pack(m.apply(rgb(pack(acc))));
            }
        });
        out
    }
}

/// `FastBlur`'s normalised level weights at `radius`.
pub fn weights(radius: f32) -> [f32; 6] {
    let lod = (radius / 64.0).sqrt() * 1.2 - 0.2;
    let weight = |v: f32| {
        if v <= 0.0 {
            1.0
        } else if v >= 0.5 {
            0.0
        } else {
            1.0 - v * 2.0
        }
    };
    let mut w = [0f32; 6];
    for (k, wk) in w.iter_mut().enumerate() {
        *wk = weight((lod - (0.1 + 0.2 * k as f32)).abs());
    }
    let sum: f32 = w.iter().sum();
    w.map(|x| x / sum)
}

/// `WallpaperFader`'s colour matrix at factor `f`, on 0..255 values.
#[derive(Clone, Copy, Debug)]
pub struct Matrix {
    contrast: f32,
    saturation: f32,
    intensity: f32,
}

impl Matrix {
    /// `light`: the Complementary background's brightest channel is above
    /// one half (then the picture brightens instead of darkening).
    pub fn new(f: f32, light: bool) -> Matrix {
        Matrix {
            contrast: 0.8 * f + (1.0 - f),
            saturation: 1.5 * f + (1.0 - f),
            intensity: (if light { 1.6 } else { 0.7 }) * f + (1.0 - f),
        }
    }

    /// `tex · C·S·I` (a row vector, as the shader multiplies).
    pub fn apply(&self, x: [f32; 3]) -> [f32; 3] {
        let half = 255.0 * (1.0 - self.contrast) / 2.0;
        let y = x.map(|v| self.contrast * v + half);
        let luma = 0.2126 * y[0] + 0.7152 * y[1] + 0.0722 * y[2];
        y.map(|v| {
            (self.intensity * (self.saturation * v + (1.0 - self.saturation) * luma))
                .clamp(0.0, 255.0)
        })
    }
}

/// Per channel `a + (b − a)·t/256` for two channels at once: no carry between them, no clamping.
#[inline]
pub fn lerp(a: u32, b: u32, t: u32) -> u32 {
    let rb = (((a & 0x00ff_00ff) * (256 - t) + (b & 0x00ff_00ff) * t) >> 8) & 0x00ff_00ff;
    let g = ((((a >> 8) & 0xff) * (256 - t) + ((b >> 8) & 0xff) * t) >> 8) & 0xff;
    0xff00_0000 | rb | g << 8
}

/// Every channel times `t/256` (a lerp toward black).
#[inline]
fn dim(a: u32, t: u32) -> u32 {
    let rb = (((a & 0x00ff_00ff) * t) >> 8) & 0x00ff_00ff;
    let g = ((((a >> 8) & 0xff) * t) >> 8) & 0xff;
    0xff00_0000 | rb | g << 8
}

/// The background of one output: keyframes at `f = j/n`, `n ≥ 1`.
pub struct Keyframes {
    pub width: u32,
    pub height: u32,
    frames: Vec<Vec<u32>>,
}

impl std::fmt::Debug for Keyframes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Keyframes({}x{}, {} frames)",
            self.width,
            self.height,
            self.frames.len()
        )
    }
}

/// Quantised `(position, opacity)`: the position is `f·n` in 1/256 steps
/// (keyframe `j` at `256·j`), the opacity in 1/256 steps.
pub type Key = (u32, u32);

impl Keyframes {
    /// Only the sharp picture (no processed keyframes yet): every factor
    /// shows it.
    pub fn sharp(base: Pixels) -> Keyframes {
        Keyframes {
            width: base.width,
            height: base.height,
            frames: vec![base.data],
        }
    }

    /// The sharp picture and the processed keyframes at `j/n`, `j = 1..=n`.
    pub fn new(base: Pixels, n: u32, light: bool) -> Keyframes {
        let pyramid = Pyramid::new(&base);
        let mut frames = vec![base.data];
        for j in 1..=n.max(1) {
            frames.push(pyramid.frame(j as f32 / n.max(1) as f32, light));
        }
        Keyframes {
            width: base.width,
            height: base.height,
            frames,
        }
    }

    /// The sharp picture and the processed keyframes, in order.
    pub fn frames(&self) -> &[Vec<u32>] {
        &self.frames
    }

    /// Keyframes read back (the disk cache): at least two frames, each
    /// `width × height`.
    pub fn from_frames(width: u32, height: u32, frames: Vec<Vec<u32>>) -> Option<Keyframes> {
        let len = width as usize * height as usize;
        (frames.len() >= 2 && len > 0 && frames.iter().all(|f| f.len() == len)).then_some(
            Keyframes {
                width,
                height,
                frames,
            },
        )
    }

    /// How many frames it holds (1: the sharp picture alone).
    pub fn count(&self) -> usize {
        self.frames.len()
    }

    fn n(&self) -> u32 {
        (self.frames.len() as u32 - 1).max(1)
    }

    pub fn key(&self, f: f32, opacity: f32) -> Key {
        // The sharp picture alone looks the same at every factor.
        let pos = if self.frames.len() == 1 {
            0
        } else {
            (f.clamp(0.0, 1.0) * self.n() as f32 * 256.0).round() as u32
        };
        (pos, (opacity.clamp(0.0, 1.0) * 256.0).round() as u32)
    }

    /// The frame for `key`: keyframe `j` and `j+1` blended, `j =
    /// min(pos/256, n−1)` (LS5), then dimmed by the opacity.
    pub fn frame(&self, (pos, alpha): Key) -> Vec<u32> {
        if self.frames.len() == 1 {
            return self.frames[0]
                .iter()
                .map(|&p| if alpha >= 256 { p } else { dim(p, alpha) })
                .collect();
        }
        let j = (pos / 256).min(self.n() - 1);
        let t = (pos - 256 * j).min(256);
        let (a, b) = (&self.frames[j as usize], &self.frames[j as usize + 1]);
        match (t, alpha >= 256) {
            (0, true) => a.clone(),
            (256, true) => b.clone(),
            (_, true) => a.iter().zip(b).map(|(&a, &b)| lerp(a, b, t)).collect(),
            _ => a
                .iter()
                .zip(b)
                .map(|(&a, &b)| dim(lerp(a, b, t), alpha))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_match_the_table() {
        let w = weights(RADIUS);
        let want = [0.0, 0.0, 0.116, 0.283, 0.384, 0.217];
        for (a, b) in w.iter().zip(want) {
            assert!((a - b).abs() < 0.001, "{w:?}");
        }
        assert_eq!(
            weights(0.0),
            [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "radius 0 is the source"
        );
    }

    #[test]
    fn matrix_is_identity_at_rest_and_darkens_when_shown() {
        let id = Matrix::new(0.0, false);
        assert_eq!(id.apply([10.0, 128.0, 250.0]), [10.0, 128.0, 250.0]);
        let on = Matrix::new(1.0, false);
        // Grey stays grey: contrast toward 127.5, then times 0.7.
        let g = on.apply([200.0, 200.0, 200.0]);
        assert!(
            (g[0] - 0.7 * (0.8 * 200.0 + 25.5)).abs() < 0.01 && g[0] == g[1] && g[1] == g[2],
            "{g:?}"
        );
        let light = Matrix::new(1.0, true).apply([100.0; 3]);
        assert!(light[0] > 100.0, "light schemes brighten");
    }

    #[test]
    fn lerp_is_exact_at_the_ends_and_between_them() {
        let (a, b) = (0xff10_80f0, 0xfff0_2001);
        assert_eq!(lerp(a, b, 0), a);
        assert_eq!(lerp(a, b, 256), b);
        let m = lerp(a, b, 128);
        assert_eq!(m, 0xff80_5078);
        // Every channel pair and weight: within one of the exact blend.
        for t in [1u32, 77, 200, 255] {
            for (x, y) in [(0u32, 255u32), (255, 0), (3, 250), (128, 129)] {
                let p = lerp(x << 16 | y << 8 | x, y << 16 | x << 8 | y, t);
                let exact = |a: u32, b: u32| (a * (256 - t) + b * t) / 256;
                assert_eq!((p >> 16) & 0xff, exact(x, y));
                assert_eq!((p >> 8) & 0xff, exact(y, x));
                assert_eq!(p & 0xff, exact(x, y));
            }
        }
    }

    fn checker(w: u32, h: u32) -> Pixels {
        let data = (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    if (x / 8 + y / 8) % 2 == 0 {
                        0xff20_4080
                    } else {
                        0xffe0_c0a0
                    }
                })
            })
            .collect();
        Pixels {
            width: w,
            height: h,
            data,
        }
    }

    #[test]
    fn keyframes_are_exact_at_their_factors() {
        let base = checker(96, 64);
        let k = Keyframes::new(base.clone(), 2, false);
        let p = Pyramid::new(&base);
        assert_eq!(k.frame(k.key(0.0, 1.0)), base.data, "f = 0 is the picture");
        assert_eq!(k.frame(k.key(0.5, 1.0)), p.frame(0.5, false));
        assert_eq!(k.frame(k.key(1.0, 1.0)), p.frame(1.0, false));
        // Fully processed: the blur flattened the checkerboard.
        let rest = k.frame(k.key(1.0, 1.0));
        let (lo, hi) = rest
            .iter()
            .fold((255, 0), |(lo, hi), p| (lo.min(p & 0xff), hi.max(p & 0xff)));
        assert!(hi - lo < 40, "blurred: blue spans {lo}..{hi}");
        // Half opacity halves every channel.
        assert_eq!(k.frame(k.key(0.0, 0.5))[0], 0xff10_2040);
    }

    #[test]
    fn pyramid_sizes_halve_the_aligned_base() {
        let p = Pyramid::new(&checker(100, 50));
        let sizes: Vec<_> = p.levels.iter().map(|l| (l.w, l.h)).collect();
        assert_eq!(
            sizes,
            [(100, 50), (64, 32), (32, 16), (16, 8), (8, 4), (4, 2)]
        );
    }
}
