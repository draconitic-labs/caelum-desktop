//! ICC display profiles (the Display page's "Color profile: ICC", KWin's
//! `iccProfilePath`). A matrix-shaper
//! profile (v2 or v4) gives the output its primaries and white, which the
//! colour pipeline converts every surface to, and its tone curves, which
//! the gamma LUT applies: the pipeline encodes with gamma 2.2 as for any
//! SDR output, and the LUT turns each code `v` into the device code that
//! shows the same light, `TRC⁻¹(v^2.2)`, then through the calibration
//! curves (`vcgt`) when the profile has them. Opaque pixels come out as the
//! profile says; blending happens on gamma-2.2 codes, as on every other
//! SDR output. Profiles with lookup tables (`A2B0`) and no matrix are
//! refused.

use std::sync::{Arc, Mutex};

use smithay::output::Output;

use crate::color::{Colorimetry, Mat3, Xy, apply, inv, mul};

/// A tone curve: device code (0 to 1) to relative light (0 to 1).
#[derive(Clone, Debug, PartialEq)]
enum Curve {
    Gamma(f64),
    /// Samples at equal steps of the code.
    Table(Vec<f64>),
    /// ICC parametric curve: function type and its parameters g, a to f.
    Param(u16, [f64; 7]),
}

impl Curve {
    fn eval(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        let y = match self {
            Curve::Gamma(g) => x.powf(*g),
            Curve::Table(t) => interpolate(t, x),
            Curve::Param(kind, [g, a, b, c, d, e, f]) => {
                let pw = |x: f64| (a * x + b).max(0.0).powf(*g);
                match *kind {
                    0 => x.powf(*g),
                    1 => if x >= -b / a { pw(x) } else { 0.0 },
                    2 => if x >= -b / a { pw(x) + c } else { *c },
                    3 => if x >= *d { pw(x) } else { c * x },
                    _ => if x >= *d { pw(x) + e } else { c * x + f },
                }
            }
        };
        y.clamp(0.0, 1.0)
    }

    /// The code that gives light `y` (the curves are non-decreasing):
    /// bisection, to well under a 16-bit step.
    fn inverse(&self, y: f64) -> f64 {
        let (mut lo, mut hi) = (0.0f64, 1.0f64);
        for _ in 0..40 {
            let mid = 0.5 * (lo + hi);
            if self.eval(mid) < y {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        0.5 * (lo + hi)
    }
}

/// Linear interpolation in samples at equal steps over 0 to 1.
fn interpolate(t: &[f64], x: f64) -> f64 {
    match t.len() {
        0 => x,
        1 => t[0],
        n => {
            let p = x.clamp(0.0, 1.0) * (n - 1) as f64;
            let i = (p.floor() as usize).min(n - 2);
            t[i] + (t[i + 1] - t[i]) * (p - i as f64)
        }
    }
}

/// A display profile, as far as the output needs it.
#[derive(Clone, Debug)]
pub struct Profile {
    /// The display's own primaries and white (adaptation to D50 undone).
    pub colorimetry: Colorimetry,
    trc: [Curve; 3],
    /// Calibration curves (Apple's `vcgt`), code to code.
    vcgt: Option<[Curve; 3]>,
}

const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// Bradford's cone response matrix.
const BRADFORD: Mat3 = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];

/// The Bradford adaptation from white `from` to white `to` (XYZ).
fn bradford(from: [f64; 3], to: [f64; 3]) -> Mat3 {
    let (s, d) = (apply(&BRADFORD, from), apply(&BRADFORD, to));
    let scale = [[d[0] / s[0], 0.0, 0.0], [0.0, d[1] / s[1], 0.0], [0.0, 0.0, d[2] / s[2]]];
    mul(&inv(&BRADFORD), &mul(&scale, &BRADFORD))
}

fn xy(v: [f64; 3]) -> Xy {
    let s = v[0] + v[1] + v[2];
    if s <= 0.0 { Xy::new(0.0, 0.0) } else { Xy::new(v[0] / s, v[1] / s) }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes(&self, at: usize, n: usize) -> Result<&[u8], String> {
        self.0.get(at..at + n).ok_or_else(|| format!("the profile ends before byte {}", at + n))
    }
    fn u16(&self, at: usize) -> Result<u16, String> {
        let b = self.bytes(at, 2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&self, at: usize) -> Result<u32, String> {
        let b = self.bytes(at, 4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    /// s15Fixed16Number.
    fn fixed(&self, at: usize) -> Result<f64, String> {
        Ok(f64::from(self.u32(at)? as i32) / 65536.0)
    }
    fn xyz(&self, at: usize) -> Result<[f64; 3], String> {
        if self.bytes(at, 4)? != b"XYZ " {
            return Err("an XYZ tag of another type".into());
        }
        Ok([self.fixed(at + 8)?, self.fixed(at + 12)?, self.fixed(at + 16)?])
    }
    fn curve(&self, at: usize) -> Result<Curve, String> {
        match self.bytes(at, 4)? {
            b"curv" => {
                let n = self.u32(at + 8)? as usize;
                match n {
                    0 => Ok(Curve::Gamma(1.0)),
                    1 => Ok(Curve::Gamma(f64::from(self.u16(at + 12)?) / 256.0)),
                    _ => (0..n)
                        .map(|i| Ok(f64::from(self.u16(at + 12 + 2 * i)?) / 65535.0))
                        .collect::<Result<Vec<_>, String>>()
                        .map(Curve::Table),
                }
            }
            b"para" => {
                let kind = self.u16(at + 8)?;
                let count = match kind {
                    0 => 1,
                    1 => 3,
                    2 => 4,
                    3 => 5,
                    4 => 7,
                    _ => return Err(format!("parametric curve type {kind}")),
                };
                let mut p = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
                for (i, v) in p.iter_mut().enumerate().take(count) {
                    *v = self.fixed(at + 12 + 4 * i)?;
                }
                Ok(Curve::Param(kind, p))
            }
            other => Err(format!("a tone curve of type {:?}", String::from_utf8_lossy(other))),
        }
    }
    fn vcgt(&self, at: usize) -> Result<[Curve; 3], String> {
        if self.bytes(at, 4)? != b"vcgt" {
            return Err("a vcgt tag of another type".into());
        }
        match self.u32(at + 8)? {
            0 => {
                let channels = self.u16(at + 12)? as usize;
                let n = self.u16(at + 14)? as usize;
                let size = self.u16(at + 16)? as usize;
                if !(channels == 1 || channels == 3) || !(size == 1 || size == 2) || n < 2 {
                    return Err("an unusual vcgt table".into());
                }
                let max = if size == 1 { 255.0 } else { 65535.0 };
                let channel = |c: usize| -> Result<Curve, String> {
                    (0..n)
                        .map(|i| {
                            let p = at + 18 + (c * n + i) * size;
                            let v = if size == 1 { u16::from(self.bytes(p, 1)?[0]) } else { self.u16(p)? };
                            Ok(f64::from(v) / max)
                        })
                        .collect::<Result<Vec<_>, String>>()
                        .map(Curve::Table)
                };
                let r = channel(0)?;
                if channels == 1 {
                    return Ok([r.clone(), r.clone(), r]);
                }
                Ok([r, channel(1)?, channel(2)?])
            }
            1 => {
                // Gamma, min and max per channel: min + (max − min)·x^gamma,
                // as a type-2 parametric curve.
                let channel = |c: usize| -> Result<Curve, String> {
                    let p = at + 12 + 12 * c;
                    let (g, lo, hi) = (self.fixed(p)?, self.fixed(p + 4)?, self.fixed(p + 8)?);
                    let a = (hi - lo).max(0.0).powf(1.0 / g.max(1e-6));
                    Ok(Curve::Param(2, [g, a, 0.0, lo, 0.0, 0.0, 0.0]))
                };
                Ok([channel(0)?, channel(1)?, channel(2)?])
            }
            t => Err(format!("vcgt type {t}")),
        }
    }
}

/// Reads a display profile.
pub fn parse(data: &[u8]) -> Result<Profile, String> {
    let r = Reader(data);
    if r.bytes(36, 4)? != b"acsp" {
        return Err("not an ICC profile".into());
    }
    if r.bytes(16, 4)? != b"RGB " {
        return Err("not an RGB profile".into());
    }
    let count = r.u32(128)? as usize;
    let mut tags: Vec<([u8; 4], usize)> = Vec::new();
    for i in 0..count.min(256) {
        let at = 132 + 12 * i;
        let mut sig = [0u8; 4];
        sig.copy_from_slice(r.bytes(at, 4)?);
        tags.push((sig, r.u32(at + 4)? as usize));
    }
    let tag = |sig: &[u8; 4]| tags.iter().find(|(s, _)| s == sig).map(|(_, at)| *at);
    let need = |sig: &[u8; 4]| {
        tag(sig).ok_or_else(|| format!("no {} tag (a matrix-shaper profile is needed)", String::from_utf8_lossy(sig)))
    };
    let (red, green, blue) = (r.xyz(need(b"rXYZ")?)?, r.xyz(need(b"gXYZ")?)?, r.xyz(need(b"bXYZ")?)?);
    // Undo the adaptation to D50: the `chad` tag's, else Bradford from the
    // media white (what v2 profiles assume).
    let undo = match tag(b"chad") {
        Some(at) if r.bytes(at, 4)? == b"sf32" => {
            let mut m = [[0.0; 3]; 3];
            for (i, v) in m.iter_mut().flatten().enumerate() {
                *v = r.fixed(at + 8 + 4 * i)?;
            }
            inv(&m)
        }
        _ => match tag(b"wtpt") {
            Some(at) => bradford(D50, r.xyz(at)?),
            None => bradford(D50, D50),
        },
    };
    let [red, green, blue] = [red, green, blue].map(|c| apply(&undo, c));
    let white = [0, 1, 2].map(|i| red[i] + green[i] + blue[i]);
    let colorimetry = Colorimetry::new(xy(red), xy(green), xy(blue), xy(white));
    if !colorimetry.is_real() {
        return Err("the profile's primaries are not a real gamut".into());
    }
    let trc = [r.curve(need(b"rTRC")?)?, r.curve(need(b"gTRC")?)?, r.curve(need(b"bTRC")?)?];
    let vcgt = match tag(b"vcgt") {
        Some(at) => Some(r.vcgt(at)?),
        None => None,
    };
    Ok(Profile { colorimetry, trc, vcgt })
}

/// Reads the display profile at `path`.
pub fn load(path: &str) -> Result<Profile, String> {
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    parse(&data).map_err(|e| format!("{path}: {e}"))
}

impl Profile {
    /// The gamma table (`size` entries per ramp, red then green then
    /// blue) that turns gamma-2.2 codes into this display's codes.
    pub fn lut(&self, size: usize) -> Vec<u16> {
        let last = (size.max(2) - 1) as f64;
        (0..3)
            .flat_map(|c| {
                (0..size).map(move |i| {
                    let v = i as f64 / last;
                    let mut d = self.trc[c].inverse(v.powf(2.2));
                    if let Some(cal) = &self.vcgt {
                        d = cal[c].eval(d);
                    }
                    (d.clamp(0.0, 1.0) * 65535.0).round() as u16
                })
            })
            .collect()
    }
}

/// A LUT and its size per ramp.
type Sized = (usize, Arc<[u16]>);

/// An output's profile and its LUT for the last gamma size asked.
#[derive(Default)]
struct OutputIcc(Mutex<Option<(Profile, Option<Sized>)>>);

/// Sets `output`'s profile (`None`: none).
pub fn set(output: &Output, profile: Option<Profile>) {
    output.user_data().insert_if_missing_threadsafe(OutputIcc::default);
    if let Some(o) = output.user_data().get::<OutputIcc>() {
        *o.0.lock().unwrap_or_else(|e| e.into_inner()) = profile.map(|p| (p, None));
    }
}

/// `output`'s profile curves as a gamma table of `size` entries per
/// ramp, if it has a profile.
pub fn lut(output: &Output, size: usize) -> Option<Arc<[u16]>> {
    let o = output.user_data().get::<OutputIcc>()?;
    let mut held = o.0.lock().unwrap_or_else(|e| e.into_inner());
    let (profile, cached) = held.as_mut()?;
    match cached {
        Some((n, t)) if *n == size => Some(t.clone()),
        _ => {
            let t: Arc<[u16]> = profile.lut(size).into();
            *cached = Some((size, t.clone()));
            Some(t)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Xy, b: (f64, f64), tol: f64) -> bool {
        (a.x - b.0).abs() < tol && (a.y - b.1).abs() < tol
    }

    /// colord's profiles (v4, `chad`, parametric curves), when installed.
    #[test]
    fn colord_profiles() {
        let dir = "/usr/share/color/icc/colord";
        let Ok(srgb) = load(&format!("{dir}/sRGB.icc")) else {
            eprintln!("no colord profiles: skipped");
            return;
        };
        let c = &srgb.colorimetry;
        assert!(close(c.red, (0.64, 0.33), 1e-3), "{:?}", c.red);
        assert!(close(c.green, (0.30, 0.60), 1e-3), "{:?}", c.green);
        assert!(close(c.blue, (0.15, 0.06), 1e-3), "{:?}", c.blue);
        assert!(close(c.white, (0.3127, 0.3290), 1e-3), "{:?}", c.white);
        // The LUT is the sRGB encoding of gamma-2.2 light.
        let lut = srgb.lut(256);
        let srgb_encode = |l: f64| if l <= 0.0031308 { 12.92 * l } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        for i in [0usize, 10, 64, 128, 200, 255] {
            let want = srgb_encode((i as f64 / 255.0).powf(2.2)) * 65535.0;
            assert!((f64::from(lut[i]) - want).abs() < 40.0, "{i}: {} vs {want}", lut[i]);
        }
        assert_eq!(&lut[..256], &lut[256..512]);
        if let Ok(adobe) = load(&format!("{dir}/AdobeRGB1998.icc")) {
            assert!(close(adobe.colorimetry.green, (0.21, 0.71), 1e-3), "{:?}", adobe.colorimetry.green);
        }
    }

    /// A v2 profile as calibration tools write it: D50-adapted colorants,
    /// the media white in `wtpt`, gamma curves, a `vcgt` table.
    fn v2(gamma: u16, vcgt: Option<&[u16]>) -> Vec<u8> {
        // sRGB's colorants adapted to D50 (Bradford), as in sRGB profiles.
        let rxyz = [0.4361, 0.2225, 0.0139];
        let gxyz = [0.3851, 0.7169, 0.0971];
        let bxyz = [0.1431, 0.0606, 0.7141];
        let wtpt = [0.9505, 1.0, 1.0891];
        let fixed = |v: f64| ((v * 65536.0).round() as i32).to_be_bytes();
        let xyz_tag = |v: [f64; 3]| {
            let mut t = b"XYZ \0\0\0\0".to_vec();
            for c in v {
                t.extend(fixed(c));
            }
            t
        };
        let mut curv = b"curv\0\0\0\0".to_vec();
        curv.extend(1u32.to_be_bytes());
        curv.extend(gamma.to_be_bytes());
        curv.extend([0, 0]);
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"rXYZ", xyz_tag(rxyz)),
            (b"gXYZ", xyz_tag(gxyz)),
            (b"bXYZ", xyz_tag(bxyz)),
            (b"wtpt", xyz_tag(wtpt)),
            (b"rTRC", curv.clone()),
            (b"gTRC", curv.clone()),
            (b"bTRC", curv),
        ];
        if let Some(t) = vcgt {
            let mut v = b"vcgt\0\0\0\0".to_vec();
            v.extend(0u32.to_be_bytes());
            v.extend(1u16.to_be_bytes());
            v.extend((t.len() as u16).to_be_bytes());
            v.extend(2u16.to_be_bytes());
            for x in t {
                v.extend(x.to_be_bytes());
            }
            tags.push((b"vcgt", v));
        }
        let mut out = vec![0u8; 128];
        out[8] = 2;
        out[12..16].copy_from_slice(b"mntr");
        out[16..20].copy_from_slice(b"RGB ");
        out[20..24].copy_from_slice(b"XYZ ");
        out[36..40].copy_from_slice(b"acsp");
        out.extend((tags.len() as u32).to_be_bytes());
        let mut at = 128 + 4 + 12 * tags.len();
        let mut body = Vec::new();
        for (sig, data) in &tags {
            out.extend(*sig);
            out.extend((at as u32).to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            body.extend(data);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            at = 128 + 4 + 12 * tags.len() + body.len();
        }
        out.extend(body);
        let n = out.len() as u32;
        out[0..4].copy_from_slice(&n.to_be_bytes());
        out
    }

    #[test]
    fn v2_gamma_and_vcgt() {
        // Gamma 2.2 (u8Fixed8 563/256 = 2.199): about the identity.
        let p = parse(&v2(563, None)).unwrap();
        assert!(close(p.colorimetry.red, (0.64, 0.33), 2e-3), "{:?}", p.colorimetry.red);
        assert!(close(p.colorimetry.white, (0.3127, 0.3290), 1e-3), "{:?}", p.colorimetry.white);
        let lut = p.lut(1024);
        for i in (0..1024).step_by(97) {
            let want = i as f64 / 1023.0 * 65535.0;
            assert!((f64::from(lut[i]) - want).abs() < 60.0, "{i}: {}", lut[i]);
        }
        // Gamma 1.8: codes rise as (v^2.2)^(1/1.8).
        let p = parse(&v2(461, None)).unwrap();
        let lut = p.lut(3);
        let g = 461.0 / 256.0;
        assert!((f64::from(lut[1]) - 0.5f64.powf(2.2 / g) * 65535.0).abs() < 2.0, "{}", lut[1]);
        // A vcgt that halves every code.
        let p = parse(&v2(563, Some(&[0, 32768]))).unwrap();
        let lut = p.lut(2);
        assert_eq!((lut[0], lut[1]), (0, 32768));
        // Not a profile.
        assert!(parse(b"not a profile").is_err());
    }
}
