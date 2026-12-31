//! Colour management.
//!
//! KWin 6.8's colour maths (`src/core/colorspace.cpp`, `colorpipeline.cpp`,
//! `opengl/colormanagement.glsl`) ported to f64 for the CPU and to a
//! texture shader for the GPU. Every element of a frame is converted from
//! its surface's description to the output's, before blending, as KWin
//! does with `PreferAccuracy` (§2.2). Unlike KWin, the black-point offsets
//! are applied to un-premultiplied colour (§2.5, C4).
//!
//! [`ColorState::manage`] wraps a frame's elements in [`Managed`]: a
//! conversion that is the identity (C5) leaves the element untouched,
//! scan-out included; any other conversion overrides the texture shader
//! for that element's draws and converts solid fills on the CPU. A
//! cursor's pixels are also converted on the CPU, once per cursor image,
//! so it stays on the cursor plane ([`cursor_copy`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::memory::MemoryBuffer;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, WaylandSurfaceTexture,
};
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{
    GlesError, GlesFrame, GlesRenderer, GlesTexProgram, Uniform, UniformName, UniformType,
    UniformValue,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Resource, Weak};
use smithay::utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{Cacheable, with_states};

use crate::render::CaelumElement;

// ---------------------------------------------------------------- matrices

pub type Mat3 = [[f64; 3]; 3];

const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

pub(crate) fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut r = [[0.0; 3]; 3];
    for (i, row) in r.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    r
}

pub(crate) fn apply(m: &Mat3, v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

pub(crate) fn inv(m: &Mat3) -> Mat3 {
    let [[a, b, c], [d, e, f], [g, h, i]] = *m;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    [
        [
            (e * i - f * h) / det,
            (c * h - b * i) / det,
            (b * f - c * e) / det,
        ],
        [
            (f * g - d * i) / det,
            (a * i - c * g) / det,
            (c * d - a * f) / det,
        ],
        [
            (d * h - e * g) / det,
            (b * g - a * h) / det,
            (a * e - b * d) / det,
        ],
    ]
}

fn scaled(m: &Mat3, k: f64) -> Mat3 {
    m.map(|row| row.map(|v| v * k))
}

fn diag(d: [f64; 3]) -> Mat3 {
    [[d[0], 0.0, 0.0], [0.0, d[1], 0.0], [0.0, 0.0, d[2]]]
}

/// Column-major f32, as GLES 2 wants it (`transpose` must be false).
fn gl_mat(m: &Mat3) -> [f32; 9] {
    [
        m[0][0], m[1][0], m[2][0], m[0][1], m[1][1], m[2][1], m[0][2], m[1][2], m[2][2],
    ]
    .map(|v| v as f32)
}

// ------------------------------------------------------------ colorimetry

/// CIE 1931 chromaticity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Xy {
    pub x: f64,
    pub y: f64,
}

impl Xy {
    pub const fn new(x: f64, y: f64) -> Xy {
        Xy { x, y }
    }

    /// XYZ with Y = 1.
    fn xyz(self) -> [f64; 3] {
        if self.y == 0.0 {
            return [0.0; 3];
        }
        [self.x / self.y, 1.0, (1.0 - self.x - self.y) / self.y]
    }
}

/// Primaries and white point, with the matrices to and from CIE XYZ
/// (KWin's `Colorimetry`).
#[derive(Clone, Copy, Debug)]
pub struct Colorimetry {
    pub red: Xy,
    pub green: Xy,
    pub blue: Xy,
    pub white: Xy,
    to_xyz: Mat3,
    from_xyz: Mat3,
}

/// Twice the area of a triangle.
fn area2(a: Xy, b: Xy, c: Xy) -> f64 {
    (a.x * (b.y - c.y) + b.x * (c.y - a.y) + c.x * (a.y - b.y)).abs()
}

impl Colorimetry {
    pub fn new(red: Xy, green: Xy, blue: Xy, white: Xy) -> Colorimetry {
        let [r, g, b] = [red.xyz(), green.xyz(), blue.xyz()];
        let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        let s = apply(&inv(&m), white.xyz());
        let to_xyz = mul(&m, &diag(s));
        Colorimetry {
            red,
            green,
            blue,
            white,
            to_xyz,
            from_xyz: inv(&to_xyz),
        }
    }

    /// CIE 1931 XYZ itself (KWin builds it from XYZ primaries).
    fn cie_xyz() -> Colorimetry {
        Colorimetry {
            red: Xy::new(1.0, 0.0),
            green: Xy::new(0.0, 1.0),
            blue: Xy::new(0.0, 0.0),
            white: Xy::new(1.0 / 3.0, 1.0 / 3.0),
            to_xyz: IDENTITY,
            from_xyz: IDENTITY,
        }
    }

    pub fn bt709() -> Colorimetry {
        Named::Srgb.colorimetry()
    }

    /// No gamut at all (unusable primaries; `is_valid` is false).
    pub fn degenerate() -> Colorimetry {
        let o = Xy::new(0.0, 0.0);
        Colorimetry {
            red: o,
            green: o,
            blue: o,
            white: o,
            to_xyz: IDENTITY,
            from_xyz: IDENTITY,
        }
    }

    /// The same primaries at the protocol's resolution (10⁻⁶).
    pub fn same(&self, other: &Colorimetry) -> bool {
        let q = |v: f64| (v * 1e6).round() as i64;
        let k = |c: &Colorimetry| [c.red, c.green, c.blue, c.white].map(|p| (q(p.x), q(p.y)));
        k(self) == k(other)
    }

    /// KWin's `Colorimetry::isValid`: a usable gamut with the white point
    /// inside it.
    pub fn is_valid(&self) -> bool {
        let area = area2(self.red, self.green, self.blue);
        if area < 0.04 {
            return false;
        }
        let parts = area2(self.white, self.green, self.blue)
            + area2(self.red, self.white, self.blue)
            + area2(self.red, self.green, self.white);
        (parts - area).abs() <= 0.002
    }

    /// KWin's `Colorimetry::isReal`: valid and inside the unit square.
    pub fn is_real(&self) -> bool {
        self.is_valid()
            && [self.red, self.green, self.blue, self.white]
                .iter()
                .all(|p| (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y))
    }
}

/// The protocol's named primaries, with KWin's values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Named {
    Srgb,
    PalM,
    Pal,
    Ntsc,
    GenericFilm,
    Bt2020,
    CieXyz,
    DciP3,
    DisplayP3,
    AdobeRgb,
}

impl Named {
    pub const ALL: [Named; 10] = [
        Named::Srgb,
        Named::PalM,
        Named::Pal,
        Named::Ntsc,
        Named::GenericFilm,
        Named::Bt2020,
        Named::CieXyz,
        Named::DciP3,
        Named::DisplayP3,
        Named::AdobeRgb,
    ];

    pub fn colorimetry(self) -> Colorimetry {
        let c = |r: (f64, f64), g: (f64, f64), b: (f64, f64), w: (f64, f64)| {
            Colorimetry::new(
                Xy::new(r.0, r.1),
                Xy::new(g.0, g.1),
                Xy::new(b.0, b.1),
                Xy::new(w.0, w.1),
            )
        };
        const D65: (f64, f64) = (0.3127, 0.3290);
        match self {
            Named::Srgb => c((0.64, 0.33), (0.30, 0.60), (0.15, 0.06), D65),
            Named::PalM => c((0.67, 0.33), (0.21, 0.71), (0.14, 0.08), (0.310, 0.316)),
            Named::Pal => c((0.640, 0.330), (0.290, 0.600), (0.150, 0.060), D65),
            Named::Ntsc => c((0.630, 0.340), (0.310, 0.595), (0.155, 0.070), D65),
            Named::GenericFilm => c(
                (0.681, 0.319),
                (0.243, 0.692),
                (0.145, 0.049),
                (0.310, 0.316),
            ),
            Named::Bt2020 => c((0.708, 0.292), (0.170, 0.797), (0.131, 0.046), D65),
            Named::CieXyz => Colorimetry::cie_xyz(),
            Named::DciP3 => c(
                (0.680, 0.320),
                (0.265, 0.690),
                (0.150, 0.060),
                (0.314, 0.351),
            ),
            Named::DisplayP3 => c((0.680, 0.320), (0.265, 0.690), (0.150, 0.060), D65),
            Named::AdobeRgb => c((0.6400, 0.3300), (0.2100, 0.7100), (0.1500, 0.0600), D65),
        }
    }

    /// The name of `c`, if it has one.
    pub fn of(c: &Colorimetry) -> Option<Named> {
        Named::ALL.into_iter().find(|n| n.colorimetry().same(c))
    }
}

/// Bradford chromatic adaptation from one white to another.
fn adaptation(from: Xy, to: Xy) -> Mat3 {
    const BRADFORD: Mat3 = [
        [0.8951, 0.2664, -0.1614],
        [-0.7502, 1.7135, 0.0367],
        [0.0389, -0.0685, 1.0296],
    ];
    if from == to {
        return IDENTITY;
    }
    let s = apply(&BRADFORD, from.xyz());
    let d = apply(&BRADFORD, to.xyz());
    mul(
        &inv(&BRADFORD),
        &mul(&diag([d[0] / s[0], d[1] / s[1], d[2] / s[2]]), &BRADFORD),
    )
}

// ------------------------------------------------------ transfer functions

/// Transfer function kinds; the values are the shader's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TfKind {
    /// The piecewise sRGB curve (the protocol's `compound_power_2_4`).
    Srgb = 0,
    Linear = 1,
    Pq = 2,
    Gamma22 = 3,
    Bt1886 = 4,
    Hlg = 5,
}

/// A transfer function with its luminance range in cd/m².
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tf {
    pub kind: TfKind,
    pub min: f64,
    pub max: f64,
}

impl Tf {
    /// With KWin's default luminances.
    pub fn named(kind: TfKind) -> Tf {
        let (min, max) = match kind {
            TfKind::Srgb | TfKind::Gamma22 | TfKind::Linear => (0.2, 80.0),
            TfKind::Bt1886 => (0.01, 100.0),
            TfKind::Pq => (0.005, 10_000.0),
            TfKind::Hlg => (0.005, 1000.0),
        };
        Tf { kind, min, max }
    }

    pub fn default_reference(kind: TfKind) -> f64 {
        match kind {
            TfKind::Pq | TfKind::Hlg => 203.0,
            TfKind::Srgb | TfKind::Gamma22 | TfKind::Linear => 80.0,
            TfKind::Bt1886 => 100.0,
        }
    }

    fn bt1886_a(&self) -> f64 {
        (self.max.powf(1.0 / 2.4) - self.min.powf(1.0 / 2.4)).powf(2.4)
    }

    fn bt1886_b(&self) -> f64 {
        let black = self.min.powf(1.0 / 2.4);
        black / (self.max.powf(1.0 / 2.4) - black)
    }

    fn hlg_beta(&self) -> f64 {
        let gamma = 1.2 + 0.42 * (self.max / 1000.0).log10();
        (3.0 * (self.min / self.max).powf(1.0 / gamma)).sqrt()
    }

    /// The shader's two parameters (KWin's `setColorspaceUniforms`).
    fn params(&self) -> [f64; 2] {
        match self.kind {
            TfKind::Bt1886 => [self.bt1886_b(), self.bt1886_a()],
            TfKind::Hlg => [self.hlg_beta(), self.max],
            _ => [self.min, self.max - self.min],
        }
    }

    /// Encoded values to nits (the shader's `encodingToNits`).
    fn decode(&self, c: [f64; 3]) -> [f64; 3] {
        let [off, scale] = self.params();
        match self.kind {
            TfKind::Srgb => c.map(|v| {
                let l = if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                };
                l * scale + off
            }),
            TfKind::Linear => c.map(|v| v * scale + off),
            TfKind::Pq => c.map(|v| pq_to_linear(v) * scale + off),
            TfKind::Gamma22 => c.map(|v| v.max(0.0).powf(2.2) * scale + off),
            TfKind::Bt1886 => c.map(|v| scale * (v + off).max(0.0).powf(2.4)),
            TfKind::Hlg => hlg_to_nits(c, off, scale),
        }
    }

    /// Nits to encoded values (the shader's `nitsToEncoding`).
    fn encode(&self, n: [f64; 3]) -> [f64; 3] {
        let [off, scale] = self.params();
        match self.kind {
            TfKind::Srgb => n.map(|v| {
                let l = (v - off) / scale;
                if l <= 0.003_130_8 {
                    l * 12.92
                } else {
                    l.powf(5.0 / 12.0) * 1.055 - 0.055
                }
            }),
            TfKind::Linear => n.map(|v| (v - off) / scale),
            TfKind::Pq => n.map(|v| linear_to_pq((v - off) / scale)),
            TfKind::Gamma22 => n.map(|v| ((v - off) / scale).max(0.0).powf(1.0 / 2.2)),
            TfKind::Bt1886 => n.map(|v| (v / scale).max(0.0).powf(1.0 / 2.4) - off),
            TfKind::Hlg => nits_to_hlg(n, off, scale),
        }
    }

    /// Whether the curve is `f(e)·scale + offset` for one `f`, so that two
    /// of the same kind differ only by an affine map of nits.
    fn scale_offset(&self) -> bool {
        matches!(
            self.kind,
            TfKind::Srgb | TfKind::Gamma22 | TfKind::Linear | TfKind::Pq
        )
    }
}

const PQ_M1: f64 = 0.159_301_757_812_5;
const PQ_M2: f64 = 78.843_75;
const PQ_C1: f64 = 0.835_937_5;
const PQ_C2: f64 = 18.851_562_5;
const PQ_C3: f64 = 18.687_5;

fn pq_to_linear(pq: f64) -> f64 {
    let p = pq.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1)
}

fn linear_to_pq(l: f64) -> f64 {
    let p = l.clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p)).powf(PQ_M2)
}

const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 0.284_668_92;
const HLG_C: f64 = 0.559_910_73;
const BT2020_Y: [f64; 3] = [0.2627, 0.6780, 0.0593];

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn hlg_to_nits(c: [f64; 3], beta: f64, max: f64) -> [f64; 3] {
    let nits = c.map(|v| {
        let x = ((1.0 - beta) * v + beta).max(0.0);
        let l = if x <= 0.5 {
            x * x / 3.0
        } else {
            ((x - HLG_C) / HLG_A).exp() + HLG_B
        };
        max * if x <= 0.5 { l } else { l / 12.0 }
    });
    let y = dot(BT2020_Y, nits);
    let gamma = 1.2 + 0.42 * (max / 1000.0).log10();
    let alpha = 1.0 / max.powf(gamma - 1.0);
    let f = alpha * y.max(0.0).powf(gamma - 1.0);
    nits.map(|v| f * v)
}

fn nits_to_hlg(n: [f64; 3], beta: f64, max: f64) -> [f64; 3] {
    let y = dot(BT2020_Y, n);
    let gamma = 1.2 + 0.42 * (max / 1000.0).log10();
    let alpha = 1.0 / max.powf(gamma - 1.0);
    let ootf = (y / alpha).max(0.0001).powf((1.0 - gamma) / gamma);
    let f = ootf / alpha;
    n.map(|v| {
        let e = (v * f / max).clamp(0.0, 1.0);
        let h = if e <= 1.0 / 12.0 {
            (3.0 * e).sqrt()
        } else {
            HLG_A * (12.0 * e - HLG_B).ln() + HLG_C
        };
        (h - beta) / (1.0 - beta)
    })
}

// ------------------------------------------------------------- descriptions

/// An image description (KWin's `ColorDescription`, RGB only).
#[derive(Clone, Copy, Debug)]
pub struct Description {
    pub container: Colorimetry,
    pub mastering: Colorimetry,
    /// What BT.709 content is stretched to under the perceptual intent.
    pub sdr: Colorimetry,
    pub tf: Tf,
    pub reference: f64,
    pub min_lum: f64,
    pub max_avg: Option<f64>,
    pub max_hdr: Option<f64>,
}

impl Description {
    /// A container and transfer function with KWin's defaults for the rest.
    pub fn simple(container: Colorimetry, tf: Tf) -> Description {
        Description {
            container,
            mastering: container,
            sdr: Colorimetry::bt709(),
            tf,
            reference: Tf::default_reference(tf.kind),
            min_lum: tf.min,
            max_avg: Some(tf.max),
            max_hdr: Some(tf.max),
        }
    }

    /// What a surface without a description is: BT.709 with gamma 2.2.
    pub fn srgb() -> Description {
        Description::simple(Colorimetry::bt709(), Tf::named(TfKind::Gamma22))
    }

    /// KWin's description of an SDR output with these native primaries
    /// (`DrmOutput::createColorDescription`, EDID profile, no HDR or WCG,
    /// gamut wideness 0); BT.709 for the sRGB profile.
    pub fn sdr_output(native: Colorimetry) -> Description {
        Description {
            container: native,
            mastering: native,
            sdr: Colorimetry::bt709(),
            tf: Tf {
                kind: TfKind::Gamma22,
                min: 0.01,
                max: 200.0,
            },
            reference: 200.0,
            min_lum: 0.01,
            max_avg: Some(200.0),
            max_hdr: Some(200.0),
        }
    }

    /// This output description at software brightness `b` (0 to 1): the
    /// reference luminance goes to `5 + (max − 5)·b` nits, the rest stays
    /// (KWin's `effectiveReferenceLuminance`, `createColorDescription`).
    pub fn at_brightness(self, b: f64) -> Description {
        let max = self.max_avg.unwrap_or(self.tf.max);
        Description {
            reference: 5.0 + (max - 5.0) * b.clamp(0.0, 1.0),
            ..self
        }
    }

    /// KWin's `applyNightLight` (`drm_output.cpp`): this output
    /// description with its white point moved to that of the sRGB channel
    /// `factors` (each kept above 0.0001, as KWin's) and dimmed to the
    /// brightest such white that clips no channel. Also the description
    /// the frame is encoded in: this one at the dimmed reference.
    pub fn night_light(&self, factors: [f64; 3]) -> (Description, Description) {
        let srgb = Colorimetry::bt709();
        let c = &self.container;
        let to_c = mul(
            &c.from_xyz,
            &mul(&adaptation(srgb.white, c.white), &srgb.to_xyz),
        );
        let adapted = apply(&to_c, factors).map(|v| v.max(0.0001));
        let w = apply(&c.to_xyz, adapted);
        let sum = w[0] + w[1] + w[2];
        let white = Xy::new(w[0] / sum, w[1] / sum);
        let y = w[1];
        let m = &self.mastering;
        let night = Description {
            container: Colorimetry::new(c.red, c.green, c.blue, white),
            mastering: Colorimetry::new(m.red, m.green, m.blue, white),
            reference: self.reference * y,
            max_avg: self.max_avg.map(|v| v * y),
            max_hdr: self.max_hdr.map(|v| v * y),
            ..*self
        };
        let encoding = Description {
            reference: night.reference,
            ..*self
        };
        (night, encoding)
    }
}

/// An immutable description with its protocol id (never recycled, C6).
#[derive(Debug)]
pub struct Record {
    pub id: u64,
    pub desc: Description,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Record {
    pub fn new(desc: Description) -> Arc<Record> {
        Arc::new(Record {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            desc,
        })
    }
}

/// Rendering intents (KWin's; the protocol's `absolute` is `Relative`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Intent {
    #[default]
    Perceptual,
    Relative,
    RelativeBpc,
    AbsoluteNoAdaptation,
}

// --------------------------------------------------------------- conversion

/// Everything one conversion needs, from source encoding to destination
/// encoding, applied to un-premultiplied colour.
#[derive(Clone, Debug)]
pub struct Params {
    matrix: Mat3,
    offset: [f64; 3],
    src: Tf,
    dst: Tf,
    max_in: f64,
    max_out: f64,
    dst_reference: f64,
    to_lms: Mat3,
    from_lms: Mat3,
}

/// XYZ to the LMS of ICtCp (KWin's `s_xyzToDolbyLMS`).
const XYZ_TO_LMS: Mat3 = [
    [0.3593, 0.6976, -0.0359],
    [-0.1921, 1.1005, 0.0754],
    [0.0071, 0.0748, 0.8433],
];

impl Params {
    /// KWin's `ColorDescription::toOther` plus the tone-mapping decision of
    /// `GLShader::setColorspaceUniforms`.
    pub fn new(s: &Description, d: &Description, intent: Intent) -> Params {
        let (before_scale, before_off, after_scale, after_off) = match intent {
            Intent::Perceptual | Intent::RelativeBpc => (
                1.0 / (s.reference - s.min_lum),
                -s.min_lum.max(s.tf.min),
                d.reference - d.min_lum,
                d.min_lum.max(d.tf.min),
            ),
            Intent::Relative | Intent::AbsoluteNoAdaptation => {
                (d.reference / s.reference, 0.0, 1.0, 0.0)
            }
        };
        let m = match intent {
            Intent::Perceptual => {
                let src = if s.container.same(&Colorimetry::bt709()) {
                    &d.sdr
                } else {
                    &s.container
                };
                mul(
                    &d.container.from_xyz,
                    &mul(&adaptation(src.white, d.container.white), &src.to_xyz),
                )
            }
            Intent::Relative | Intent::RelativeBpc => mul(
                &d.container.from_xyz,
                &mul(
                    &adaptation(s.container.white, d.container.white),
                    &s.container.to_xyz,
                ),
            ),
            Intent::AbsoluteNoAdaptation => mul(&d.container.from_xyz, &s.container.to_xyz),
        };
        let k = after_scale * before_scale;
        let matrix = scaled(&m, k);
        let shift = apply(&m, [before_off; 3]);
        let offset = shift.map(|v| v * k + after_off);

        let max_lum = s.max_hdr.unwrap_or(s.reference);
        let white = apply(
            &s.container.from_xyz,
            s.mastering.white.xyz().map(|v| v * max_lum),
        );
        let white = apply(&matrix, white);
        let max_white = (0..3)
            .map(|i| white[i] + offset[i])
            .fold(f64::MIN, f64::max);
        let max_output = d.max_hdr.unwrap_or(d.reference);
        let tonemap = max_white > max_output * 1.001 && intent == Intent::Perceptual;
        Params {
            matrix,
            offset,
            src: s.tf,
            dst: d.tf,
            max_in: max_white,
            max_out: if tonemap { max_output } else { max_white },
            dst_reference: d.reference,
            to_lms: mul(&XYZ_TO_LMS, &d.container.to_xyz),
            from_lms: mul(&d.container.from_xyz, &inv(&XYZ_TO_LMS)),
        }
    }

    /// `s` to `d` through `mid` as one conversion: KWin composites into
    /// `mid` with `intent`, and its output pipeline then takes the frame
    /// from `mid` to `d` (absolute colorimetric, no adaptation: night
    /// light). That second step is diagonal and positive in linear light
    /// and both share a power transfer function, so it commutes with
    /// clamping and with blending in encoded values: one pass gives KWin's
    /// two. A first step that tone-maps keeps its curve, now after the
    /// second step's scaling.
    pub fn through(s: &Description, mid: &Description, d: &Description, intent: Intent) -> Params {
        let first = Params::new(s, mid, intent);
        let second = Params::new(mid, d, Intent::AbsoluteNoAdaptation);
        let matrix = mul(&second.matrix, &first.matrix);
        let shifted = apply(&second.matrix, first.offset);
        let offset = [0, 1, 2].map(|i| shifted[i] + second.offset[i]);
        let top = apply(&second.matrix, [first.max_in; 3]);
        let max_in = (0..3)
            .map(|i| top[i] + second.offset[i])
            .fold(f64::MIN, f64::max);
        let tonemap = first.max_in >= first.max_out * 1.01;
        Params {
            matrix,
            offset,
            src: first.src,
            dst: second.dst,
            max_in,
            max_out: if tonemap {
                max_in * first.max_out / first.max_in
            } else {
                max_in
            },
            dst_reference: second.dst_reference,
            to_lms: second.to_lms,
            from_lms: second.from_lms,
        }
    }

    /// The destination's luminance weights (the Y row of its RGB-to-XYZ
    /// matrix, KWin's `primaryBrightness`), recovered from `to_lms`.
    pub fn luma(&self) -> [f64; 3] {
        mul(&inv(&XYZ_TO_LMS), &self.to_lms)[1]
    }

    /// Whether every pixel maps to itself (C5).
    pub fn is_identity(&self) -> bool {
        const EPS: f64 = 1e-6;
        let near = |a: f64, b: f64| (a - b).abs() <= EPS * b.abs().max(1.0);
        if self.src.kind != self.dst.kind || self.max_in > self.max_out * 1.01 {
            return false;
        }
        if self.src.scale_offset() {
            // dec(e) = f(e)·s1 + o1, enc(n) = f⁻¹((n − o2)/s2): the
            // conversion is f⁻¹(M' f(e) + t') with these M', t'.
            let [o1, s1] = self.src.params();
            let [o2, s2] = self.dst.params();
            let m = scaled(&self.matrix, s1 / s2);
            let t = apply(&self.matrix, [o1; 3]);
            let unclipped = (self.max_in - o2) / s2 >= 1.0 - EPS;
            unclipped
                && (0..3).all(|i| {
                    (0..3).all(|j| near(m[i][j], IDENTITY[i][j]))
                        && near((t[i] + self.offset[i] - o2) / s2 + 1.0, 1.0)
                })
        } else {
            self.src == self.dst
                && (0..3).all(|i| {
                    (0..3).all(|j| near(self.matrix[i][j], IDENTITY[i][j]))
                        && near(self.offset[i] + 1.0, 1.0)
                })
        }
    }

    /// Converts un-premultiplied encoded RGB (the shader's arithmetic).
    pub fn convert(&self, rgb: [f64; 3]) -> [f64; 3] {
        let n = self.src.decode(rgb);
        let n = apply(&self.matrix, n);
        let n = [0, 1, 2].map(|i| n[i] + self.offset[i]);
        self.dst.encode(self.tonemap(n))
    }

    /// Converts a premultiplied colour.
    pub fn convert_color(&self, c: Color32F) -> Color32F {
        let a = c.a() as f64;
        if a <= 0.0 {
            return c;
        }
        let rgb = [c.r(), c.g(), c.b()].map(|v| v as f64 / a);
        let [r, g, b] = self.convert(rgb).map(|v| (v * a) as f32);
        Color32F::new(r, g, b, c.a())
    }

    /// The shader's `doTonemapping`.
    fn tonemap(&self, n: [f64; 3]) -> [f64; 3] {
        if self.max_in < self.max_out * 1.01 {
            return n.map(|v| v.clamp(0.0, self.max_in));
        }
        let lms = apply(&self.to_lms, n).map(|v| linear_to_pq(v / 10_000.0));
        let ictcp = apply(&TO_ICTCP, lms);
        let lum = pq_to_linear(ictcp[0]) * 10_000.0;
        let rel = (lum / self.dst_reference).max(0.0);
        let input = self.max_in / self.dst_reference;
        let output = self.max_out / self.dst_reference;
        let v = (output * (1.0 + input) - input) / (input * input);
        let rel = rel * (1.0 + rel * v) / (1.0 + rel);
        let ictcp = [
            linear_to_pq(rel * self.dst_reference / 10_000.0),
            ictcp[1],
            ictcp[2],
        ];
        let lms = apply(&FROM_ICTCP, ictcp).map(pq_to_linear);
        apply(&self.from_lms, lms).map(|v| (v * 10_000.0).clamp(0.0, self.max_out))
    }

    fn uniforms(&self) -> Vec<Uniform<'static>> {
        let mat = |m: &Mat3| UniformValue::Matrix3x3 {
            matrices: vec![gl_mat(m)],
            transpose: false,
        };
        let [sx, sy] = self.src.params().map(|v| v as f32);
        let [dx, dy] = self.dst.params().map(|v| v as f32);
        let [ox, oy, oz] = self.offset.map(|v| v as f32);
        vec![
            Uniform::new("cm_matrix", mat(&self.matrix)),
            Uniform::new("cm_offset", (ox, oy, oz)),
            Uniform::new("cm_src_tf", self.src.kind as i32),
            Uniform::new("cm_src_params", (sx, sy)),
            Uniform::new("cm_dst_tf", self.dst.kind as i32),
            Uniform::new("cm_dst_params", (dx, dy)),
            Uniform::new("cm_max_in", self.max_in as f32),
            Uniform::new("cm_max_out", self.max_out as f32),
            Uniform::new("cm_dst_ref", self.dst_reference as f32),
            Uniform::new("cm_to_lms", mat(&self.to_lms)),
            Uniform::new("cm_from_lms", mat(&self.from_lms)),
        ]
    }
}

/// PQ-encoded LMS to ICtCp, row-major (KWin's `toICtCp`, transposed from
/// GLSL's column-major constructor).
const TO_ICTCP: Mat3 = [
    [0.5, 0.5, 0.0],
    [1.613_769_531_25, -3.323_486_328_125, 1.709_716_796_875],
    [4.378_173_828_125, -4.245_605_468_75, -0.132_568_359_375],
];

const FROM_ICTCP: Mat3 = [
    [1.0, 0.008_609_037_037_93, 0.111_029_625_003_03],
    [1.0, -0.008_609_037_037_93, -0.111_029_625_003_03],
    [1.0, 0.560_031_335_710_68, -0.320_627_174_987_32],
];

/// The texture shader: Smithay's template with the conversion between
/// sampling and alpha.
pub(crate) const SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform mat3 cm_matrix;
uniform vec3 cm_offset;
uniform int cm_src_tf;
uniform vec2 cm_src_params;
uniform int cm_dst_tf;
uniform vec2 cm_dst_params;
uniform float cm_max_in;
uniform float cm_max_out;
uniform float cm_dst_ref;
uniform mat3 cm_to_lms;
uniform mat3 cm_from_lms;

vec3 pq_to_linear(vec3 pq) {
    vec3 p = pow(clamp(pq, 0.0, 1.0), vec3(1.0 / 78.84375));
    return pow(max(p - 0.8359375, 0.0) / (18.8515625 - 18.6875 * p), vec3(1.0 / 0.1593017578125));
}

vec3 linear_to_pq(vec3 l) {
    vec3 p = pow(clamp(l, 0.0, 1.0), vec3(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), vec3(78.84375));
}

vec3 hlg_to_nits(vec3 c, float beta, float maxl) {
    vec3 x = max((1.0 - beta) * c + beta, 0.0);
    vec3 lo = x * x / 3.0;
    vec3 hi = (exp((x - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
    vec3 nits = maxl * mix(hi, lo, step(x, vec3(0.5)));
    float y = dot(vec3(0.2627, 0.6780, 0.0593), nits);
    float g = 1.2 + 0.42 * log(maxl / 1000.0) / log(10.0);
    return nits * (pow(maxl, 1.0 - g) * pow(max(y, 0.0), g - 1.0));
}

vec3 nits_to_hlg(vec3 n, float beta, float maxl) {
    float y = dot(vec3(0.2627, 0.6780, 0.0593), n);
    float g = 1.2 + 0.42 * log(maxl / 1000.0) / log(10.0);
    float a = pow(maxl, 1.0 - g);
    float f = pow(max(y / a, 0.0001), (1.0 - g) / g) / a;
    vec3 e = clamp(n * (f / maxl), 0.0, 1.0);
    vec3 lo = sqrt(3.0 * e);
    vec3 hi = 0.17883277 * log(max(12.0 * e - 0.28466892, 1e-6)) + 0.55991073;
    return (mix(hi, lo, step(e, vec3(1.0 / 12.0))) - beta) / (1.0 - beta);
}

vec3 decode(vec3 c, int tf, vec2 p) {
    if (tf == 0) {
        vec3 lo = c / 12.92;
        vec3 hi = pow(max((c + 0.055) / 1.055, 0.0), vec3(2.4));
        return mix(hi, lo, step(c, vec3(0.04045))) * p.y + p.x;
    } else if (tf == 1) {
        return c * p.y + p.x;
    } else if (tf == 2) {
        return pq_to_linear(c) * p.y + p.x;
    } else if (tf == 3) {
        return pow(max(c, 0.0), vec3(2.2)) * p.y + p.x;
    } else if (tf == 4) {
        return p.y * pow(max(c + p.x, 0.0), vec3(2.4));
    }
    return hlg_to_nits(c, p.x, p.y);
}

vec3 encode(vec3 n, int tf, vec2 p) {
    if (tf == 0) {
        vec3 l = (n - p.x) / p.y;
        vec3 lo = l * 12.92;
        vec3 hi = pow(max(l, 0.0), vec3(5.0 / 12.0)) * 1.055 - 0.055;
        return mix(hi, lo, step(l, vec3(0.0031308)));
    } else if (tf == 1) {
        return (n - p.x) / p.y;
    } else if (tf == 2) {
        return linear_to_pq((n - p.x) / p.y);
    } else if (tf == 3) {
        return pow(max((n - p.x) / p.y, 0.0), vec3(1.0 / 2.2));
    } else if (tf == 4) {
        return pow(max(n / p.y, 0.0), vec3(1.0 / 2.4)) - p.x;
    }
    return nits_to_hlg(n, p.x, p.y);
}

vec3 tonemap(vec3 c) {
    if (cm_max_in < cm_max_out * 1.01) {
        return clamp(c, 0.0, cm_max_in);
    }
    vec3 lms = linear_to_pq((cm_to_lms * c) / 10000.0);
    vec3 ictcp = mat3(0.5, 1.613769531250, 4.378173828125,
                      0.5, -3.323486328125, -4.245605468750,
                      0.0, 1.709716796875, -0.132568359375) * lms;
    float lum = pq_to_linear(vec3(ictcp.x)).x * 10000.0;
    float rel = max(lum / cm_dst_ref, 0.0);
    float inr = cm_max_in / cm_dst_ref;
    float outr = cm_max_out / cm_dst_ref;
    float v = (outr * (1.0 + inr) - inr) / (inr * inr);
    rel = rel * (1.0 + rel * v) / (1.0 + rel);
    ictcp.x = linear_to_pq(vec3(rel * cm_dst_ref / 10000.0)).x;
    vec3 back = pq_to_linear(mat3(1.0, 1.0, 1.0,
                                  0.00860903703793, -0.00860903703793, 0.56003133571068,
                                  0.11102962500303, -0.11102962500303, -0.32062717498732) * ictcp);
    return clamp((cm_from_lms * back) * 10000.0, 0.0, cm_max_out);
}

void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color.a = 1.0;
#endif
    vec3 rgb = color.a > 0.0 ? color.rgb / color.a : vec3(0.0);
    vec3 nits = cm_matrix * decode(rgb, cm_src_tf, cm_src_params) + cm_offset;
    rgb = encode(tonemap(nits), cm_dst_tf, cm_dst_params);
    color = vec4(rgb * color.a, color.a) * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

pub fn compile(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, GlesError> {
    renderer.compile_custom_texture_shader(SHADER, &uniform_names())
}

/// The conversion's uniforms (`Params::uniforms`), for programs that
/// splice [`SHADER`] into their own (`wm::fx`, `wm::thumb`).
pub(crate) fn uniform_names() -> [UniformName<'static>; 11] {
    [
        ("cm_matrix", UniformType::Matrix3x3),
        ("cm_offset", UniformType::_3f),
        ("cm_src_tf", UniformType::_1i),
        ("cm_src_params", UniformType::_2f),
        ("cm_dst_tf", UniformType::_1i),
        ("cm_dst_params", UniformType::_2f),
        ("cm_max_in", UniformType::_1f),
        ("cm_max_out", UniformType::_1f),
        ("cm_dst_ref", UniformType::_1f),
        ("cm_to_lms", UniformType::Matrix3x3),
        ("cm_from_lms", UniformType::Matrix3x3),
    ]
    .map(|(n, t)| UniformName::new(n, t))
}

/// A conversion ready to draw with.
#[derive(Debug)]
pub struct Conversion {
    pub params: Params,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
}

impl Conversion {
    pub fn program(&self) -> &GlesTexProgram {
        &self.program
    }

    pub fn uniforms(&self) -> &[Uniform<'static>] {
        &self.uniforms
    }
}

// ---------------------------------------------------------- the element

/// A frame element with the conversion its pixels need (`None`: the
/// identity).
pub struct Managed {
    inner: CaelumElement<GlesRenderer>,
    conv: Option<Rc<Conversion>>,
    /// A converted cursor's pixels, converted ([`cursor_copy`]).
    cursor: Option<MemoryBuffer>,
}

impl Managed {
    /// An element already in the target's encoding (a blurred background,
    /// `protocols/blur.rs`): drawn without conversion.
    pub fn output_space(inner: CaelumElement<GlesRenderer>) -> Managed {
        Managed {
            inner,
            conv: None,
            cursor: None,
        }
    }

    /// The element before conversion.
    pub fn inner(&self) -> &CaelumElement<GlesRenderer> {
        &self.inner
    }
}

impl Element for Managed {
    fn id(&self) -> &Id {
        self.inner.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }
    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(scale)
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for Managed {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        match &self.conv {
            None => self.inner.draw(frame, src, dst, damage, opaque_regions),
            Some(c) => draw_element(c, &self.inner, frame, src, dst, damage, opaque_regions),
        }
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        // A converted buffer cannot be scanned out as it is (C5); a cursor
        // offers its converted copy, which the cursor plane takes.
        match (&self.conv, &self.cursor) {
            (None, _) => self.inner.underlying_storage(renderer),
            (Some(_), Some(copy)) => Some(UnderlyingStorage::Memory(copy)),
            (Some(_), None) => None,
        }
    }
}

/// `e` drawn converted by `c`. A rescaled element (the overview, zoom) is
/// drawn at `dst`, already scaled.
fn draw_element(
    c: &Conversion,
    e: &CaelumElement<GlesRenderer>,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, BufferCoords>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    match e {
        CaelumElement::Solid(s) => frame.draw_solid(dst, damage, c.params.convert_color(s.color())),
        CaelumElement::ScaledSolid(r) => {
            frame.draw_solid(dst, damage, c.params.convert_color(r.element().color()))
        }
        CaelumElement::Surface(s) => surface(c, e, s, frame, src, dst, damage, opaque_regions),
        CaelumElement::ScaledSurface(r) => {
            surface(c, e, r.element(), frame, src, dst, damage, opaque_regions)
        }
        // Surfaces clipped to rounded corners, zoomed or not.
        CaelumElement::Rounded(r) => rounded(c, e, r, frame, src, dst, damage, opaque_regions),
        CaelumElement::ScaledRounded(r) => {
            rounded(c, e, r.element(), frame, src, dst, damage, opaque_regions)
        }
        // Effects and thumbnails splice the conversion into their own
        // programs.
        CaelumElement::Fx(f) => {
            crate::wm::fx::draw_converted(f, c, frame, src, dst, damage, opaque_regions)
        }
        CaelumElement::Thumb(t) => {
            crate::wm::thumb::draw_converted(t, c, frame, src, dst, damage, opaque_regions)
        }
        // Rescaled once more (zoom, overscan): what it holds, at `dst`.
        CaelumElement::Zoomed(z) => {
            draw_element(c, &z.element().0, frame, src, dst, damage, opaque_regions)
        }
        CaelumElement::Overscan(o) => {
            draw_element(c, &o.element().0, frame, src, dst, damage, opaque_regions)
        }
        // Textures.
        _ => with_program(c, e, frame, src, dst, damage, opaque_regions),
    }
}

/// `e` drawn with the conversion program for its textures.
fn with_program(
    c: &Conversion,
    e: &CaelumElement<GlesRenderer>,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, BufferCoords>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    frame.override_default_tex_program(c.program.clone(), c.uniforms.clone());
    let r = e.draw(frame, src, dst, damage, opaque_regions);
    frame.clear_tex_program_override();
    r
}

/// A surface (`s`, possibly scaled: `e` draws it): a single-pixel buffer
/// is a solid fill, anything else a texture.
#[allow(clippy::too_many_arguments)]
fn surface(
    c: &Conversion,
    e: &CaelumElement<GlesRenderer>,
    s: &WaylandSurfaceRenderElement<GlesRenderer>,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, BufferCoords>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    match s.texture() {
        WaylandSurfaceTexture::SolidColor(col) => {
            frame.draw_solid(dst, damage, c.params.convert_color(*col * s.alpha()))
        }
        WaylandSurfaceTexture::Texture(_) => {
            with_program(c, e, frame, src, dst, damage, opaque_regions)
        }
    }
}

/// A surface clipped to rounded corners (`r`, possibly scaled: `e` draws
/// it): a single-pixel buffer's fill is converted on the CPU, once (M16),
/// a texture through the program.
#[allow(clippy::too_many_arguments)]
fn rounded(
    c: &Conversion,
    e: &CaelumElement<GlesRenderer>,
    r: &crate::wm::corners::Rounded<GlesRenderer>,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, BufferCoords>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    match r.solid_color() {
        Some(col) => r.draw_solid(frame, dst, damage, c.params.convert_color(col)),
        None => with_program(c, e, frame, src, dst, damage, opaque_regions),
    }
}

// -------------------------------------------------------------- the state

/// A surface's description and intent (double-buffered with its commit).
#[derive(Clone, Debug, Default)]
pub struct SurfaceColor {
    pub record: Option<Arc<Record>>,
    pub intent: Intent,
}

impl Cacheable for SurfaceColor {
    fn commit(&mut self, _: &smithay::reexports::wayland_server::DisplayHandle) -> Self {
        self.clone()
    }
    fn merge_into(self, into: &mut Self, _: &smithay::reexports::wayland_server::DisplayHandle) {
        *into = self;
    }
}

/// One output's colour: its EDID primaries and current description.
#[derive(Debug)]
pub struct OutputColor {
    pub output: Output,
    pub native: Option<Colorimetry>,
    /// What clients are told the output shows (with night light, its
    /// adapted white), and what frames are composited in.
    pub record: Arc<Record>,
    /// The profile's own description at the output's brightness, before
    /// night light.
    pub base: Description,
    /// With night light: what the frame is encoded in, `base` at the
    /// dimmed reference ([`Description::night_light`]).
    pub encoding: Option<Description>,
    /// Software brightness, 0 to 1 (`external_brightness.rs`).
    pub brightness: f64,
}

impl OutputColor {
    fn apply_night(&mut self, factors: Option<[f64; 3]>) {
        match factors {
            Some(f) => {
                let (night, encoding) = self.base.night_light(f);
                self.record = Record::new(night);
                self.encoding = Some(encoding);
            }
            None => {
                self.record = Record::new(self.base);
                self.encoding = None;
            }
        }
    }

    /// The conversion of `src` with `intent` onto this output.
    fn params(&self, src: &Description, intent: Intent) -> Params {
        match &self.encoding {
            Some(enc) => Params::through(src, &self.record.desc, enc, intent),
            None => Params::new(src, &self.record.desc, intent),
        }
    }
}

#[derive(Default)]
struct Cache {
    /// `None` after a failed compile: everything is drawn unconverted.
    program: Option<Option<GlesTexProgram>>,
    conversions: HashMap<(u64, Intent, u64), Option<Rc<Conversion>>>,
    /// Converted cursor images, by element and conversion: the entry holds
    /// the conversion, so its address is not reused while it is a key.
    cursors: HashMap<(Id, usize), CursorCopy>,
}

/// A cursor image converted by `conv` at the element's `commit`.
struct CursorCopy {
    _conv: Rc<Conversion>,
    commit: CommitCounter,
    buf: MemoryBuffer,
}

/// A cursor's pixels converted on the CPU, for the cursor plane, which
/// takes no shader: without it a converted cursor is drawn into every
/// frame. KWin keeps its hardware cursor the same way, rendering the
/// cursor image colour-managed into the cursor buffer
/// (`CursorLayer`/`OutputLayer` with the output's colour description).
/// Converted again only when the image changes (a new element or commit),
/// so a moving cursor costs a lookup a frame. `None` for anything but an
/// 8-bit ARGB or XRGB memory or shm image: that element is drawn converted.
fn cursor_copy(
    cache: &mut Cache,
    renderer: &mut GlesRenderer,
    e: &CaelumElement<GlesRenderer>,
    conv: &Rc<Conversion>,
) -> Option<MemoryBuffer> {
    let key = (e.id().clone(), Rc::as_ptr(conv) as usize);
    let commit = e.current_commit();
    if let Some(c) = cache.cursors.get(&key)
        && c.commit == commit
    {
        return Some(c.buf.clone());
    }
    let p = &conv.params;
    let buf = match e.underlying_storage(renderer)? {
        UnderlyingStorage::Memory(m) => convert_argb(p, m, m.format(), m.stride(), m.size()),
        UnderlyingStorage::Wayland(b) => {
            smithay::wayland::shm::with_buffer_contents(b, |ptr, len, data| {
                let format = smithay::wayland::shm::shm_format_to_fourcc(data.format)?;
                let offset = usize::try_from(data.offset).ok()?;
                // SAFETY: Smithay maps the pool for `len` bytes for the
                // duration of this closure.
                let pool = unsafe { std::slice::from_raw_parts(ptr, len) };
                let size = (data.width, data.height).into();
                convert_argb(p, pool.get(offset..)?, format, data.stride, size)
            })
            .ok()
            .flatten()
        }
    }?;
    if cache.cursors.len() >= 128 {
        cache.cursors.clear();
    }
    let copy = CursorCopy {
        _conv: conv.clone(),
        commit,
        buf: buf.clone(),
    };
    cache.cursors.insert(key, copy);
    Some(buf)
}

/// `px`, premultiplied 8-bit ARGB or XRGB with `stride` bytes a row,
/// converted as the shader converts (un-premultiply, convert, clamp,
/// premultiply) into packed premultiplied ARGB8888. Each distinct pixel is
/// converted once.
fn convert_argb(
    p: &Params,
    px: &[u8],
    format: Fourcc,
    stride: i32,
    size: Size<i32, BufferCoords>,
) -> Option<MemoryBuffer> {
    let opaque = match format {
        Fourcc::Argb8888 => false,
        Fourcc::Xrgb8888 => true,
        _ => return None,
    };
    let w = usize::try_from(size.w).ok().filter(|w| *w > 0)?;
    let h = usize::try_from(size.h).ok().filter(|h| *h > 0)?;
    let stride = usize::try_from(stride).ok().filter(|s| *s >= w * 4)?;
    if px.len() < stride * (h - 1) + w * 4 {
        return None;
    }
    let mut out = vec![0u8; w * h * 4];
    let mut seen: HashMap<[u8; 4], [u8; 4]> = HashMap::new();
    for y in 0..h {
        let row = &px[y * stride..][..w * 4];
        for (x, q) in row.chunks_exact(4).enumerate() {
            let q = [q[0], q[1], q[2], if opaque { 255 } else { q[3] }];
            let c = *seen.entry(q).or_insert_with(|| convert_pixel(p, q));
            out[(y * w + x) * 4..][..4].copy_from_slice(&c);
        }
    }
    Some(MemoryBuffer::from_slice(&out, Fourcc::Argb8888, size))
}

/// One premultiplied ARGB8888 pixel (bytes B, G, R, A) through the shader's
/// arithmetic; transparent stays transparent, as the shader leaves it.
fn convert_pixel(p: &Params, [b, g, r, a]: [u8; 4]) -> [u8; 4] {
    if a == 0 {
        return [0; 4];
    }
    let alpha = a as f64 / 255.0;
    let rgb = [r, g, b].map(|v| v as f64 / 255.0 / alpha);
    let [r, g, b] = p
        .convert(rgb)
        .map(|v| (v.clamp(0.0, 1.0) * alpha * 255.0).round() as u8);
    [b, g, r, a]
}

/// Colour state: output descriptions, described surfaces, conversions.
pub struct ColorState {
    pub srgb: Arc<Record>,
    pub outputs: Vec<OutputColor>,
    /// Night light's sRGB channel factors, on every output.
    night: Option<[f64; 3]>,
    /// Surfaces that have (had) a colour-management object.
    pub surfaces: RefCell<Vec<(Weak<WlSurface>, Id)>>,
    cache: RefCell<Cache>,
}

impl Default for ColorState {
    fn default() -> Self {
        ColorState {
            srgb: Record::new(Description::srgb()),
            outputs: Vec::new(),
            night: None,
            surfaces: RefCell::new(Vec::new()),
            cache: RefCell::new(Cache::default()),
        }
    }
}

impl ColorState {
    pub fn output(&self, output: &Output) -> Option<&OutputColor> {
        self.outputs.iter().find(|o| &o.output == output)
    }

    /// The description `output` shows (sRGB until it has one).
    pub fn output_record(&self, output: &Output) -> Arc<Record> {
        self.output(output)
            .map_or_else(|| self.srgb.clone(), |o| o.record.clone())
    }

    /// Whether `output` shows sRGB: its frames are then drawn as captures
    /// are (every element converted to the same description), so a
    /// capture may take them as they are.
    pub fn output_is_srgb(&self, output: &Output) -> bool {
        let dst = self.output_record(output);
        Params::new(&self.srgb.desc, &dst.desc, Intent::Perceptual).is_identity()
    }

    /// Whether sRGB content on `output` is converted (its profile is not
    /// sRGB, or night light or software brightness is on). Such an output
    /// renders 10 bits per channel, as KWin does with `PreferAccuracy`.
    pub fn converts_srgb(&self, output: &Output) -> bool {
        match self.output(output) {
            Some(o) => !o.params(&self.srgb.desc, Intent::Perceptual).is_identity(),
            None => false,
        }
    }

    /// Sets `output`'s description for the primaries of its profile
    /// (`None`: sRGB) and its native (EDID) primaries; returns whether the
    /// description changed.
    pub fn set_output(&mut self, output: &Output, native: Option<Colorimetry>, profile: Option<Colorimetry>) -> bool {
        let container = profile.unwrap_or_else(Colorimetry::bt709);
        let base = Description::sdr_output(container);
        let night = self.night;
        match self.outputs.iter_mut().find(|o| &o.output == output) {
            Some(o) => {
                o.native = native;
                if o.base.container.same(&container) {
                    return false;
                }
                o.base = base.at_brightness(o.brightness);
                o.apply_night(night);
                true
            }
            None => {
                let mut o = OutputColor {
                    output: output.clone(),
                    native,
                    record: Record::new(base),
                    base,
                    encoding: None,
                    brightness: 1.0,
                };
                o.apply_night(night);
                self.outputs.push(o);
                true
            }
        }
    }

    /// Sets `output`'s software brightness (0 to 1); returns whether its
    /// description changed.
    pub fn set_brightness(&mut self, output: &Output, b: f64) -> bool {
        let night = self.night;
        let Some(o) = self.outputs.iter_mut().find(|o| &o.output == output) else {
            return false;
        };
        let b = b.clamp(0.0, 1.0);
        if o.brightness == b {
            return false;
        }
        o.brightness = b;
        o.base = Description::sdr_output(o.base.container).at_brightness(b);
        o.apply_night(night);
        true
    }

    /// Sets night light's sRGB channel factors (`None`, or all 1: off)
    /// on every output; returns the outputs whose description changed.
    pub fn set_night(&mut self, factors: Option<[f64; 3]>) -> Vec<Output> {
        let factors = factors.filter(|f| *f != [1.0; 3]);
        if factors == self.night {
            return Vec::new();
        }
        self.night = factors;
        self.outputs
            .iter_mut()
            .map(|o| {
                o.apply_night(factors);
                o.output.clone()
            })
            .collect()
    }

    pub fn remove_output(&mut self, output: &Output) {
        self.outputs.retain(|o| &o.output != output);
    }

    fn conversion(
        &self,
        cache: &mut Cache,
        renderer: &mut GlesRenderer,
        src: &Record,
        intent: Intent,
        dst: &Record,
        encoding: Option<&Description>,
    ) -> Option<Rc<Conversion>> {
        // A record's encoding never changes (night light makes new ones).
        let key = (src.id, intent, dst.id);
        if let Some(c) = cache.conversions.get(&key) {
            return c.clone();
        }
        // Descriptions are immutable and their ids never come back, so stale
        // entries only cost memory: drop them all now and then.
        if cache.conversions.len() >= 256 {
            cache.conversions.clear();
        }
        let params = match encoding {
            Some(enc) => Params::through(&src.desc, &dst.desc, enc, intent),
            None => Params::new(&src.desc, &dst.desc, intent),
        };
        let conv = if params.is_identity() {
            None
        } else {
            let program = cache
                .program
                .get_or_insert_with(|| match compile(renderer) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        tracing::warn!("colour shader: {e}; colours stay unconverted");
                        None
                    }
                })
                .clone();
            program.map(|program| {
                Rc::new(Conversion {
                    uniforms: params.uniforms(),
                    params,
                    program,
                })
            })
        };
        cache.conversions.insert(key, conv.clone());
        conv
    }

    /// The descriptions of described surfaces, by element id.
    fn described(&self) -> HashMap<Id, (Arc<Record>, Intent)> {
        let mut out = HashMap::new();
        self.surfaces.borrow_mut().retain(|(weak, id)| {
            let Ok(surface) = weak.upgrade() else {
                return false;
            };
            let c = with_states(&surface, |s| {
                s.cached_state.get::<SurfaceColor>().current().clone()
            });
            if let Some(r) = c.record {
                out.insert(id.clone(), (r, c.intent));
            }
            true
        });
        out
    }

    /// Wraps a frame's elements for `target` (`None`: sRGB, for captures).
    pub fn manage(
        &self,
        renderer: &mut GlesRenderer,
        target: Option<&Output>,
        elements: Vec<CaelumElement<GlesRenderer>>,
    ) -> Vec<Managed> {
        let dst = target.map_or_else(|| self.srgb.clone(), |o| self.output_record(o));
        let enc = target.and_then(|o| self.output(o)).and_then(|o| o.encoding);
        let described = self.described();
        let mut cache = self.cache.borrow_mut();
        elements
            .into_iter()
            .map(|e| {
                let conv = match described.get(e.id()) {
                    Some((src, intent)) => {
                        self.conversion(&mut cache, renderer, src, *intent, &dst, enc.as_ref())
                    }
                    None => self.conversion(
                        &mut cache,
                        renderer,
                        &self.srgb,
                        Intent::Perceptual,
                        &dst,
                        enc.as_ref(),
                    ),
                };
                let cursor = match &conv {
                    Some(c) if e.kind() == Kind::Cursor => cursor_copy(&mut cache, renderer, &e, c),
                    _ => None,
                };
                Managed {
                    inner: e,
                    conv,
                    cursor,
                }
            })
            .collect()
    }

    /// The clear colour (sRGB, opaque) converted for `target`.
    pub fn clear_color(&self, target: Option<&Output>, c: Color32F) -> Color32F {
        let srgb = &self.srgb.desc;
        let params = match target.and_then(|o| self.output(o)) {
            Some(o) => o.params(srgb, Intent::Perceptual),
            None => Params::new(srgb, srgb, Intent::Perceptual),
        };
        if params.is_identity() {
            c
        } else {
            params.convert_color(c)
        }
    }

    /// Notes that `surface` may carry a description from now on; false
    /// if it was already noted.
    pub fn track(&self, surface: &WlSurface) -> bool {
        let id = Id::from_wayland_resource(surface);
        let mut s = self.surfaces.borrow_mut();
        if s.iter().any(|(_, i)| *i == id) {
            return false;
        }
        s.push((surface.downgrade(), id));
        true
    }
}

/// The colorimetry in an EDID's chromaticity bytes (25–34), if KWin would
/// accept it (`Colorimetry::isReal`).
pub fn edid_colorimetry(raw: [u16; 8]) -> Option<Colorimetry> {
    let p = |i: usize| Xy::new(raw[i] as f64 / 1024.0, raw[i + 1] as f64 / 1024.0);
    let c = Colorimetry::new(p(0), p(2), p(4), p(6));
    c.is_real().then_some(c)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// DP-3's EDID chromaticity.
    fn dp3() -> Colorimetry {
        edid_colorimetry([664, 348, 314, 652, 153, 51, 321, 337]).unwrap()
    }

    fn codes(v: [f64; 3]) -> [f64; 3] {
        v.map(|x| x * 255.0)
    }

    fn close(a: [f64; 3], b: [f64; 3], tol: f64) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() <= tol)
    }

    /// Night light at 4500 K on an sRGB output against an independent
    /// computation of KWin 6.8's maths (Bradford adaptation to the white
    /// of the channel factors, dimmed by its luminance; black offsets
    /// left out, hence 3 codes): white goes to the factors, and pure
    /// green picks up red, which a gamma ramp cannot give.
    #[test]
    fn night_light_is_kwins_adaptation() {
        let base = Description::sdr_output(Colorimetry::bt709());
        let (night, enc) = base.night_light([1.0, 0.733_518_985, 0.510_838_036]);
        let srgb = Description::srgb();
        let p = Params::through(&srgb, &night, &enc, Intent::Perceptual);
        let at = |c: [f64; 3]| codes(p.convert(c));
        for (c, want) in [
            ([1.0; 3], [255.0, 221.49, 187.91]),
            ([0.0, 1.0, 0.0], [100.97, 221.8, 0.0]),
            ([0.0, 0.0, 1.0], [38.13, 20.88, 192.33]),
            ([0.5; 3], [127.5, 110.75, 93.95]),
        ] {
            assert!(close(at(c), want, 3.0), "{c:?}: {:?}", at(c));
        }
        // One pass is KWin's two: compositing into the night description,
        // then its output pipeline to the encoding.
        let first = Params::new(&srgb, &night, Intent::Perceptual);
        let second = Params::new(&night, &enc, Intent::AbsoluteNoAdaptation);
        for c in [[0.2, 0.7, 0.4], [1.0, 0.5, 0.0], [0.05, 0.05, 0.05], [0.0; 3]] {
            let two = second.convert(first.convert(c));
            assert!(close(p.convert(c), two, 1e-9), "{c:?}");
        }
        // The second step is diagonal.
        for i in 0..3 {
            for j in 0..3 {
                assert!(i == j || second.matrix[i][j].abs() < 1e-12);
            }
        }
    }

    /// Off (6500 K: all factors 1) leaves every output as it was, and a
    /// change makes a new record (conversions are cached by record).
    #[test]
    fn night_light_off_is_the_profile() {
        let mut c = ColorState::default();
        let out = Output::new(
            "T-1".into(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "t".into(),
                model: "t".into(),
            },
        );
        c.set_output(&out, None, None);
        let id = c.output_record(&out).id;
        assert!(c.set_night(Some([1.0; 3])).is_empty());
        assert!(c.output_is_srgb(&out));
        assert_eq!(c.set_night(Some([1.0, 0.9, 0.8])), vec![out.clone()]);
        assert!(!c.output_is_srgb(&out) && c.output_record(&out).id != id);
        assert_eq!(c.set_night(None), vec![out.clone()]);
        assert!(c.output_is_srgb(&out));
    }

    #[test]
    fn srgb_on_dp3_matches_kwin() {
        // KWin 6.8.4's values for DP-3.
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        assert!(!p.is_identity());
        for (input, kwin) in [
            ([1.0, 0.0, 0.0], [253.85, 0.0, 34.15]),
            ([0.0, 1.0, 0.0], [42.13, 253.23, 68.24]),
            ([0.0, 0.0, 1.0], [0.0, 44.2, 247.08]),
            ([1.0, 1.0, 0.0], [255.0, 252.53, 74.65]),
        ] {
            let out = codes(p.convert(input));
            assert!(
                close(out, kwin, 0.05),
                "{input:?}: {out:?} against {kwin:?}"
            );
        }
    }

    #[test]
    fn greys_are_fixed() {
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        for g in [0.0, 0.02, 0.2, 0.5, 0.73, 1.0] {
            assert!(close(p.convert([g; 3]), [g; 3], 1e-6), "{g}");
        }
    }

    #[test]
    fn srgb_profile_is_the_identity() {
        let out = Description::sdr_output(Colorimetry::bt709());
        assert!(Params::new(&Description::srgb(), &out, Intent::Perceptual).is_identity());
        let edid = Description::sdr_output(dp3());
        assert!(Params::new(&edid, &edid, Intent::Perceptual).is_identity());
        assert!(Params::new(&edid, &edid, Intent::Relative).is_identity());
    }

    #[test]
    fn alpha_is_handled_before_the_offsets() {
        // C4: a translucent dark grey keeps its value (KWin crushes it).
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        let c = p.convert_color(Color32F::new(0.05 * 0.5, 0.05 * 0.5, 0.05 * 0.5, 0.5));
        assert!((c.r() as f64 - 0.025).abs() < 1e-6, "{c:?}");
    }

    #[test]
    fn hdr_on_sdr_is_tone_mapped() {
        // PQ content mastered to 10000 cd/m² on DP-3 (200 cd/m²): KWin's
        // modified Reinhard curve puts the peak at the output's peak and
        // reference white (203) at (1 + v)/2 of the output's reference,
        // v = (out·(1 + in) − in)/in² with in, out relative to it.
        let pq = Description::simple(Named::Bt2020.colorimetry(), Tf::named(TfKind::Pq));
        let p = Params::new(&pq, &Description::sdr_output(dp3()), Intent::Perceptual);
        let peak = p.convert([1.0; 3]);
        assert!(close(peak, [1.0; 3], 1e-3), "{peak:?}");
        let e = linear_to_pq((203.0 - 0.005) / 10_000.0);
        let white = p.convert([e; 3]);
        let input = p.max_in / 200.0;
        let v = 1.0 / (input * input); // out = 1: the output peak is its reference
        let want = (((1.0 + v) / 2.0 * 200.0 - 0.01) / 199.99).powf(1.0 / 2.2);
        assert!(close(white, [want; 3], 2e-3), "{white:?} against {want}");
    }

    /// A GLES renderer on the first render node that gives one (never a
    /// primary node), with the GBM device it lives on.
    pub(crate) fn gl() -> Option<(
        GlesRenderer,
        smithay::backend::allocator::gbm::GbmDevice<smithay::utils::DeviceFd>,
    )> {
        use smithay::backend::allocator::gbm::GbmDevice;
        use smithay::backend::egl::{EGLContext, EGLDisplay};
        use std::os::fd::OwnedFd;
        for n in 128..136 {
            let path = format!("/dev/dri/renderD{n}");
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
            else {
                continue;
            };
            let fd = smithay::utils::DeviceFd::from(OwnedFd::from(file));
            let Ok(gbm) = GbmDevice::new(fd) else {
                continue;
            };
            // SAFETY: the GBM device outlives the display (returned together).
            let Ok(display) = (unsafe { EGLDisplay::new(gbm.clone()) }) else {
                continue;
            };
            let Ok(context) = EGLContext::new(&display) else {
                continue;
            };
            // SAFETY: the context is fresh and current on no other thread.
            if let Ok(r) = unsafe { GlesRenderer::new(context) } {
                return Some((r, gbm));
            }
        }
        None
    }

    /// Renders `elements` (after `manage` for `output`) into a w×1 ABGR
    /// buffer and reads it back.
    fn draw(
        r: &mut GlesRenderer,
        color: &ColorState,
        output: Option<&Output>,
        elements: Vec<CaelumElement<GlesRenderer>>,
        w: i32,
    ) -> Vec<u8> {
        let elements = color.manage(r, output, elements);
        let clear = color.clear_color(output, Color32F::new(0.0, 0.0, 0.0, 1.0));
        draw_managed(r, elements, w, clear)
    }

    fn draw_managed(
        r: &mut GlesRenderer,
        elements: Vec<Managed>,
        w: i32,
        clear: Color32F,
    ) -> Vec<u8> {
        draw_managed_rows(r, elements, (w, 1), clear)
    }

    /// [`draw_managed`] into w×h, rows top to bottom.
    fn draw_managed_rows(
        r: &mut GlesRenderer,
        elements: Vec<Managed>,
        (w, h): (i32, i32),
        clear: Color32F,
    ) -> Vec<u8> {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::damage::OutputDamageTracker;
        use smithay::backend::renderer::{Bind, ExportMem, Offscreen};
        let size = smithay::utils::Size::<i32, BufferCoords>::from((w, h));
        let mut tex: smithay::backend::renderer::gles::GlesTexture =
            r.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut fb = r.bind(&mut tex).unwrap();
        let mut tracker = OutputDamageTracker::new((w, h), 1.0, Transform::Normal);
        tracker
            .render_output(r, &mut fb, 0, &elements, clear)
            .unwrap();
        let mapping = r
            .copy_framebuffer(&fb, Rectangle::from_size(size), Fourcc::Abgr8888)
            .unwrap();
        drop(fb);
        r.map_texture(&mapping).unwrap().to_vec()
    }

    #[test]
    fn shader_matches_the_cpu() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::output::{PhysicalProperties, Subpixel};
        let Some((mut r, _gbm)) = gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut color = ColorState::default();
        color.set_output(&output, Some(dp3()), Some(dp3()));
        // Premultiplied RGBA bytes: red, green, blue, yellow, grey, a
        // translucent dark grey (C4), skin, translucent orange.
        let px: [[u8; 4]; 8] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [128, 128, 128, 255],
            [6, 6, 6, 128],
            [222, 171, 140, 255],
            [100, 50, 0, 128],
        ];
        let w = px.len() as i32;
        let bytes: Vec<u8> = px.iter().flatten().copied().collect();
        let buf = MemoryRenderBuffer::from_slice(
            &bytes,
            Fourcc::Abgr8888,
            (w, 1),
            1,
            Transform::Normal,
            None,
        );
        let mem = MemoryRenderBufferRenderElement::from_buffer(
            &mut r,
            (0.0, 0.0),
            &buf,
            None,
            None,
            None,
            Kind::Unspecified,
        )
        .unwrap();
        let out = draw(
            &mut r,
            &color,
            Some(&output),
            vec![CaelumElement::Memory(mem)],
            w,
        );
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        for (i, q) in px.iter().enumerate() {
            let a = q[3] as f64 / 255.0;
            let rgb = [q[0], q[1], q[2]].map(|v| v as f64 / 255.0 / a);
            // Drawn over opaque black: the premultiplied result is the colour.
            let want = p.convert(rgb).map(|v| v * a * 255.0);
            let got = &out[i * 4..i * 4 + 3];
            for c in 0..3 {
                assert!(
                    (got[c] as f64 - want[c]).abs() <= 1.0,
                    "pixel {i} {q:?}: got {got:?}, want {want:?}"
                );
            }
        }
        // Without a description the output is sRGB: nothing changes.
        let plain = ColorState::default();
        let mem = MemoryRenderBufferRenderElement::from_buffer(
            &mut r,
            (0.0, 0.0),
            &buf,
            None,
            None,
            None,
            Kind::Unspecified,
        )
        .unwrap();
        let out = draw(
            &mut r,
            &plain,
            Some(&output),
            vec![CaelumElement::Memory(mem)],
            w,
        );
        for (i, q) in px.iter().enumerate() {
            assert_eq!(&out[i * 4..i * 4 + 3], &q[..3], "pixel {i}");
        }
        // Every transfer function the shader decodes, through the same
        // conversions `manage` would pick for described surfaces.
        let dst = Record::new(Description::sdr_output(dp3()));
        for (prim, kind) in [
            (Named::DisplayP3, TfKind::Gamma22),
            (Named::Srgb, TfKind::Srgb),
            (Named::Srgb, TfKind::Linear),
            (Named::Srgb, TfKind::Bt1886),
            (Named::Bt2020, TfKind::Pq),
            (Named::Bt2020, TfKind::Hlg),
        ] {
            let src = Record::new(Description::simple(prim.colorimetry(), Tf::named(kind)));
            let conv = {
                let mut cache = color.cache.borrow_mut();
                color.conversion(&mut cache, &mut r, &src, Intent::Perceptual, &dst, None)
            };
            let params = conv.as_ref().unwrap().params.clone();
            let mem = MemoryRenderBufferRenderElement::from_buffer(
                &mut r,
                (0.0, 0.0),
                &buf,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .unwrap();
            let managed = Managed {
                inner: CaelumElement::Memory(mem),
                conv,
                cursor: None,
            };
            let out = draw_managed(&mut r, vec![managed], w, Color32F::new(0.0, 0.0, 0.0, 1.0));
            for (i, q) in px.iter().enumerate() {
                let a = q[3] as f64 / 255.0;
                let rgb = [q[0], q[1], q[2]].map(|v| v as f64 / 255.0 / a);
                let want = params.convert(rgb).map(|v| v * a * 255.0);
                let got = &out[i * 4..i * 4 + 3];
                for c in 0..3 {
                    assert!(
                        (got[c] as f64 - want[c]).abs() <= 1.5,
                        "{prim:?} {kind:?} pixel {i} {q:?}: got {got:?}, want {want:?}"
                    );
                }
            }
        }
        // Solid fills are converted on the CPU.
        let solid = SolidColorRenderElement::new(
            Id::new(),
            Rectangle::from_size((1, 1).into()),
            CommitCounter::default(),
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        let out = draw(
            &mut r,
            &color,
            Some(&output),
            vec![CaelumElement::Solid(solid)],
            1,
        );
        let want = p.convert([1.0, 0.0, 0.0]).map(|v| v * 255.0);
        for c in 0..3 {
            assert!(
                (out[c] as f64 - want[c]).abs() <= 1.0,
                "solid: {out:?} {want:?}"
            );
        }
        // So are solid fills the overview and zoom scale.
        let solid = SolidColorRenderElement::new(
            Id::new(),
            Rectangle::from_size((1, 1).into()),
            CommitCounter::default(),
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        let scaled = smithay::backend::renderer::element::utils::RescaleRenderElement::from_element(
            solid,
            (0, 0).into(),
            2.0,
        );
        let out = draw(
            &mut r,
            &color,
            Some(&output),
            vec![CaelumElement::ScaledSolid(scaled)],
            1,
        );
        for c in 0..3 {
            assert!(
                (out[c] as f64 - want[c]).abs() <= 1.0,
                "scaled solid: {out:?} {want:?}"
            );
        }
        // And a rescaled fill zoomed (a thumbnail's title bar under zoom):
        // nested, scaled twice, still converted.
        let solid = |at: i32| {
            SolidColorRenderElement::new(
                Id::new(),
                Rectangle::new((at, at).into(), (4, 4).into()),
                CommitCounter::default(),
                Color32F::new(1.0, 0.0, 0.0, 1.0),
                Kind::Unspecified,
            )
        };
        let twice = |at: i32| {
            let thumb =
                crate::wm::render::rescale(CaelumElement::Solid(solid(at)), (at, at).into(), 0.5);
            crate::wm::render::rescale(thumb, (0, 0).into(), 3.0)
        };
        let zoomed = twice(4);
        assert!(matches!(zoomed, CaelumElement::Zoomed(_)));
        assert_eq!(
            zoomed.geometry(1.0.into()),
            Rectangle::new((12, 12).into(), (6, 6).into())
        );
        let out = draw(&mut r, &color, Some(&output), vec![twice(0)], 1);
        for c in 0..3 {
            assert!(
                (out[c] as f64 - want[c]).abs() <= 1.0,
                "zoomed scaled solid: {out:?} {want:?}"
            );
        }
        // And on an output with overscan, where every element is boxed and
        // scaled about the centre (`overscan::apply`).
        let boxed = crate::overscan::Boxed(Box::new(twice(0)));
        let overscan = CaelumElement::Overscan(
            smithay::backend::renderer::element::utils::RescaleRenderElement::from_element(
                boxed,
                (0, 0).into(),
                crate::overscan::factor(20),
            ),
        );
        let out = draw(&mut r, &color, Some(&output), vec![overscan], 1);
        for c in 0..3 {
            assert!(
                (out[c] as f64 - want[c]).abs() <= 1.0,
                "overscan zoomed scaled solid: {out:?} {want:?}"
            );
        }
        // A converted buffer offers no storage, so no plane (the primary
        // plane of a tearing frame included) can scan it out unconverted.
        let mem = |r: &mut GlesRenderer| {
            MemoryRenderBufferRenderElement::from_buffer(
                r,
                (0.0, 0.0),
                &buf,
                None,
                None,
                None,
                Kind::Unspecified,
            )
            .unwrap()
        };
        let e = CaelumElement::Memory(mem(&mut r));
        let managed = color.manage(&mut r, Some(&output), vec![e]);
        assert!(managed[0].underlying_storage(&mut r).is_none());
        let e = CaelumElement::Memory(mem(&mut r));
        let managed = plain.manage(&mut r, Some(&output), vec![e]);
        assert!(managed[0].underlying_storage(&mut r).is_some());
    }

    /// The CPU copy of a cursor: the shader's arithmetic on every pixel,
    /// padding skipped, XRGB made opaque, transparent left transparent,
    /// and nothing for a format or size it cannot read.
    #[test]
    fn cursor_pixels_follow_the_shader_arithmetic() {
        use smithay::backend::allocator::Fourcc;
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        // Two rows of two BGRA pixels, 4 bytes of padding a row.
        let px: [u8; 24] = [
            0, 0, 255, 255, 6, 6, 6, 128, 9, 9, 9, 9, //
            0, 0, 0, 0, 140, 171, 222, 255, 7, 7, 7, 7,
        ];
        let size = (2, 2).into();
        let out = convert_argb(&p, &px, Fourcc::Argb8888, 12, size).unwrap();
        assert_eq!(
            (out.format(), out.size(), out.stride()),
            (Fourcc::Argb8888, size, 8)
        );
        for (i, q) in [
            [0, 0, 255, 255],
            [6, 6, 6, 128],
            [0, 0, 0, 0],
            [140, 171, 222, 255],
        ]
        .into_iter()
        .enumerate()
        {
            let got = &out[i * 4..i * 4 + 4];
            assert_eq!(got, convert_pixel(&p, q), "pixel {i}");
            assert_eq!(got[3], q[3], "alpha {i}");
            if q[3] > 0 {
                let a = q[3] as f64 / 255.0;
                let want = p.convert([q[2], q[1], q[0]].map(|v| v as f64 / 255.0 / a));
                let want = [want[2], want[1], want[0]].map(|v| v.clamp(0.0, 1.0) * a * 255.0);
                assert!(
                    (0..3).all(|c| (got[c] as f64 - want[c]).abs() <= 0.5),
                    "pixel {i}"
                );
            }
        }
        assert_eq!(&out[8..12], [0; 4], "transparent stays transparent");
        let x = convert_argb(&p, &px, Fourcc::Xrgb8888, 12, size).unwrap();
        assert_eq!(x[11], 255, "XRGB is opaque");
        assert!(convert_argb(&p, &px, Fourcc::Abgr2101010, 12, size).is_none());
        assert!(convert_argb(&p, &px[..19], Fourcc::Argb8888, 12, size).is_none());
        assert!(convert_argb(&p, &px, Fourcc::Argb8888, 4, size).is_none());
    }

    /// A cursor on a converting output keeps a scan-out storage: its
    /// pixels converted, in the cursor plane's format, as the shader draws
    /// them (within a code); converted once while the image is the same;
    /// on an sRGB output the image itself.
    #[test]
    fn converted_cursors_keep_the_cursor_plane() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::output::{PhysicalProperties, Subpixel};
        let Some((mut r, _gbm)) = gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut color = ColorState::default();
        color.set_output(&output, Some(dp3()), Some(dp3()));
        let plain = ColorState::default();
        // Premultiplied BGRA, as XCursor images are: red, a translucent
        // grey edge, transparent, skin, white, black.
        let px: [[u8; 4]; 6] = [
            [0, 0, 255, 255],
            [60, 60, 60, 128],
            [0, 0, 0, 0],
            [140, 171, 222, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
        ];
        let w = px.len() as i32;
        let bytes: Vec<u8> = px.iter().flatten().copied().collect();
        let buf = MemoryRenderBuffer::from_slice(
            &bytes,
            Fourcc::Argb8888,
            (w, 1),
            1,
            Transform::Normal,
            None,
        );
        let cursor = |r: &mut GlesRenderer| {
            CaelumElement::Memory(
                MemoryRenderBufferRenderElement::from_buffer(
                    r,
                    (0.0, 0.0),
                    &buf,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                )
                .unwrap(),
            )
        };
        let e = cursor(&mut r);
        let managed = color.manage(&mut r, Some(&output), vec![e]);
        let m = &managed[0];
        assert!(m.conv.is_some(), "DP-3's profile converts sRGB");
        assert_eq!(m.kind(), Kind::Cursor);
        assert_eq!(m.geometry(1.0.into()), m.inner().geometry(1.0.into()));
        assert_eq!(
            (m.src(), m.transform()),
            (m.inner().src(), Transform::Normal)
        );
        let Some(UnderlyingStorage::Memory(copy)) = m.underlying_storage(&mut r) else {
            panic!("a converted cursor offers its copy");
        };
        assert_eq!(
            (copy.format(), copy.size()),
            (Fourcc::Argb8888, (w, 1).into())
        );
        let copy = copy.clone();
        // The shader's draw over transparent black is the premultiplied
        // result (RGBA bytes); the copy holds BGRA.
        let drawn = draw_managed(&mut r, managed, w, Color32F::new(0.0, 0.0, 0.0, 0.0));
        let mut changed = Vec::new();
        for i in 0..px.len() {
            let (c, d) = (&copy[i * 4..i * 4 + 4], &drawn[i * 4..i * 4 + 4]);
            let c_rgba = [c[2], c[1], c[0], c[3]];
            for k in 0..4 {
                assert!(
                    (c_rgba[k] as i32 - d[k] as i32).abs() <= 1,
                    "pixel {i}: copy {c_rgba:?}, shader {d:?}"
                );
            }
            if c != px[i] {
                changed.push(i);
            }
        }
        // Red and skin change on DP-3's wider gamut; its white point keeps
        // greys, white and black.
        assert_eq!(changed, [0, 3], "pixels the conversion changes");
        // The same image again: the same copy, not converted again.
        let e = cursor(&mut r);
        let again = color.manage(&mut r, Some(&output), vec![e]);
        let Some(UnderlyingStorage::Memory(copy2)) = again[0].underlying_storage(&mut r) else {
            panic!("a converted cursor offers its copy");
        };
        assert_eq!(copy2.as_ptr(), copy.as_ptr());
        assert_eq!(color.cache.borrow().cursors.len(), 1);
        // On an sRGB output the cursor is the image itself.
        let e = cursor(&mut r);
        let srgb = plain.manage(&mut r, Some(&output), vec![e]);
        let Some(UnderlyingStorage::Memory(own)) = srgb[0].underlying_storage(&mut r) else {
            panic!("an unconverted cursor offers its image");
        };
        assert_eq!(&own[..], &bytes[..]);
        assert!(plain.cache.borrow().cursors.is_empty());
    }

    /// A 10-bit GBM buffer, as the swapchain of a converting output, keeps
    /// the shader's precision: a conversion's result lands within half a
    /// 10-bit code, which 8 bits cannot hold.
    /// Night light on the GPU: the one-pass conversion the output's
    /// elements and clear colour get draws what the CPU computes, which
    /// `night_light_is_kwins_adaptation` holds to KWin's two passes.
    #[test]
    fn night_light_shader_matches_the_cpu() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::output::{PhysicalProperties, Subpixel};
        let Some((mut r, _gbm)) = gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut color = ColorState::default();
        color.set_output(&output, None, None);
        let factors = crate::night_light::channel_factors(4500);
        assert_eq!(color.set_night(Some(factors)), vec![output.clone()]);
        // White, green, blue, grey, translucent grey, translucent orange.
        let px: [[u8; 4]; 6] = [
            [255, 255, 255, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [128, 128, 128, 255],
            [64, 64, 64, 128],
            [100, 50, 0, 128],
        ];
        let w = px.len() as i32;
        let bytes: Vec<u8> = px.iter().flatten().copied().collect();
        let buf =
            MemoryRenderBuffer::from_slice(&bytes, Fourcc::Abgr8888, (w, 1), 1, Transform::Normal, None);
        let mem = MemoryRenderBufferRenderElement::from_buffer(
            &mut r,
            (0.0, 0.0),
            &buf,
            None,
            None,
            None,
            Kind::Unspecified,
        )
        .unwrap();
        let out = draw(&mut r, &color, Some(&output), vec![CaelumElement::Memory(mem)], w);
        let p = color
            .output(&output)
            .unwrap()
            .params(&Description::srgb(), Intent::Perceptual);
        for (i, q) in px.iter().enumerate() {
            let a = q[3] as f64 / 255.0;
            let rgb = [q[0], q[1], q[2]].map(|v| v as f64 / 255.0 / a);
            let want = p.convert(rgb).map(|v| v * a * 255.0);
            let got = &out[i * 4..i * 4 + 3];
            for c in 0..3 {
                assert!(
                    (got[c] as f64 - want[c]).abs() <= 1.0,
                    "pixel {i} {q:?}: got {got:?}, want {want:?}"
                );
            }
        }
        // KWin's white and green (the CPU test's reference), on the GPU.
        let at = |i: usize| [0, 1, 2].map(|c| out[i * 4 + c] as f64);
        assert!(close(at(0), [255.0, 221.49, 187.91], 3.0), "{:?}", at(0));
        assert!(close(at(1), [100.97, 221.8, 0.0], 3.0), "{:?}", at(1));
    }

    #[test]
    fn ten_bit_swapchain_keeps_precision() {
        use smithay::backend::allocator::dmabuf::AsDmabuf;
        use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags};
        use smithay::backend::allocator::{Allocator, Fourcc};
        use smithay::backend::renderer::damage::OutputDamageTracker;
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::backend::renderer::{Bind, ExportMem};
        let Some((mut r, gbm)) = gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let code = Fourcc::Abgr2101010;
        let modifiers: Vec<_> = r
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .filter(|f| f.code == code)
            .map(|f| f.modifier)
            .collect();
        if modifiers.is_empty() {
            eprintln!("no 10-bit render format: skipped");
            return;
        }
        let mut alloc = GbmAllocator::new(gbm, GbmBufferFlags::RENDERING);
        let bo = alloc.create_buffer(4, 1, code, &modifiers).unwrap();
        let mut dmabuf = bo.export().unwrap();
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        let output = Output::new(
            "TEST-1".into(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut color = ColorState::default();
        color.set_output(&output, Some(dp3()), Some(dp3()));
        let colors = [
            [0.6, 0.4, 0.2],
            [0.2, 0.5, 0.9],
            [0.9, 0.9, 0.1],
            [0.3, 0.3, 0.3],
        ];
        let solids = colors
            .iter()
            .enumerate()
            .map(|(i, c)| {
                CaelumElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    Rectangle::new((i as i32, 0).into(), (1, 1).into()),
                    CommitCounter::default(),
                    Color32F::new(c[0] as f32, c[1] as f32, c[2] as f32, 1.0),
                    Kind::Unspecified,
                ))
            })
            .collect();
        let elements = color.manage(&mut r, Some(&output), solids);
        let size = smithay::utils::Size::<i32, BufferCoords>::from((4, 1));
        let mut fb = r.bind(&mut dmabuf).unwrap();
        let mut tracker = OutputDamageTracker::new((4, 1), 1.0, Transform::Normal);
        tracker
            .render_output(&mut r, &mut fb, 0, &elements, [0.0, 0.0, 0.0, 1.0])
            .unwrap();
        let mapping = r
            .copy_framebuffer(&fb, Rectangle::from_size(size), code)
            .unwrap();
        drop(fb);
        let words: Vec<u32> = r
            .map_texture(&mapping)
            .unwrap()
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let mut finer = false;
        for (i, c) in colors.iter().enumerate() {
            let want = p.convert(*c).map(|v| v * 1023.0);
            // ABGR2101010: R in the low bits.
            let got = [0, 10, 20].map(|s| ((words[i] >> s) & 0x3ff) as f64);
            for k in 0..3 {
                assert!(
                    (got[k] - want[k]).abs() <= 0.6,
                    "pixel {i}: got {got:?}, want {want:?}"
                );
                // Not a multiple of an 8-bit step: the bits are real.
                finer |= ((got[k] / 1023.0 * 255.0).round() * 1023.0 / 255.0 - got[k]).abs() > 1.0;
            }
        }
        assert!(finer, "every value sits on the 8-bit grid");
    }

    #[test]
    fn named_primaries_round_trip() {
        for n in Named::ALL {
            assert_eq!(Named::of(&n.colorimetry()), Some(n));
        }
        assert_eq!(Named::of(&dp3()), None);
    }

    /// An in-process Wayland server with the globals a single-pixel
    /// surface needs, and a client that makes one.
    mod single_pixel {
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use smithay::backend::renderer::utils::on_commit_buffer_handler;
        use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
        use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
        use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
        use smithay::reexports::wayland_server::{Client, Display};
        use smithay::wayland::buffer::BufferHandler;
        use smithay::wayland::compositor::{
            CompositorClientState, CompositorHandler, CompositorState,
        };
        use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
        use smithay::wayland::viewporter::ViewporterState;
        use wayland_client::globals::{GlobalListContents, registry_queue_init};
        use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_surface};
        use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
        use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
        use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

        pub struct Server {
            compositor: CompositorState,
            pub surface: Option<WlSurface>,
        }

        #[derive(Default)]
        struct ServerClient {
            compositor: CompositorClientState,
        }

        impl ClientData for ServerClient {
            fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
        }

        impl CompositorHandler for Server {
            fn compositor_state(&mut self) -> &mut CompositorState {
                &mut self.compositor
            }
            fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
                &client.get_data::<ServerClient>().unwrap().compositor
            }
            fn commit(&mut self, surface: &WlSurface) {
                on_commit_buffer_handler::<Self>(surface);
                self.surface = Some(surface.clone());
            }
        }

        impl BufferHandler for Server {
            fn buffer_destroyed(&mut self, _: &WlBuffer) {}
        }

        smithay::delegate_compositor!(Server);
        smithay::delegate_single_pixel_buffer!(Server);
        smithay::delegate_viewporter!(Server);

        struct Cl;

        impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Cl {
            fn event(
                _: &mut Self,
                _: &wl_registry::WlRegistry,
                _: wl_registry::Event,
                _: &GlobalListContents,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        delegate_noop!(Cl: ignore wl_compositor::WlCompositor);
        delegate_noop!(Cl: ignore wl_surface::WlSurface);
        delegate_noop!(Cl: ignore wl_buffer::WlBuffer);
        delegate_noop!(Cl: ignore WpSinglePixelBufferManagerV1);
        delegate_noop!(Cl: ignore wp_viewporter::WpViewporter);
        delegate_noop!(Cl: ignore wp_viewport::WpViewport);

        /// A connected client whose surface shows one pixel of `rgba`
        /// (premultiplied, full scale `u32::MAX`) stretched to `w`×`h`;
        /// `f` gets the committed surface while the client is connected.
        pub fn with_surface<T>(
            rgba: [u32; 4],
            (w, h): (i32, i32),
            f: impl FnOnce(&WlSurface) -> T,
        ) -> T {
            let mut display = Display::<Server>::new().unwrap();
            let dh = display.handle();
            let mut server = Server {
                compositor: CompositorState::new::<Server>(&dh),
                surface: None,
            };
            SinglePixelBufferState::new::<Server>(&dh);
            ViewporterState::new::<Server>(&dh);
            let (ours, theirs) = UnixStream::pair().unwrap();
            dh.clone()
                .insert_client(ours, Arc::new(ServerClient::default()))
                .unwrap();
            let (done, wait) = mpsc::channel::<()>();
            let client = std::thread::spawn(move || {
                let conn = Connection::from_socket(theirs).unwrap();
                let (globals, mut queue) = registry_queue_init::<Cl>(&conn).unwrap();
                let qh = queue.handle();
                let comp: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).unwrap();
                let pixels: WpSinglePixelBufferManagerV1 = globals.bind(&qh, 1..=1, ()).unwrap();
                let viewporter: wp_viewporter::WpViewporter = globals.bind(&qh, 1..=1, ()).unwrap();
                let surface = comp.create_surface(&qh, ());
                let viewport = viewporter.get_viewport(&surface, &qh, ());
                viewport.set_destination(w, h);
                let [r, g, b, a] = rgba;
                let buffer = pixels.create_u32_rgba_buffer(r, g, b, a, &qh, ());
                surface.attach(Some(&buffer), 0, 0);
                surface.damage_buffer(0, 0, 1, 1);
                surface.commit();
                conn.flush().unwrap();
                // Connected until the server side is done.
                let _ = wait.recv_timeout(Duration::from_secs(30));
                queue.dispatch_pending(&mut Cl).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while server.surface.is_none() {
                display.dispatch_clients(&mut server).unwrap();
                display.flush_clients().unwrap();
                assert!(Instant::now() < deadline, "the client never committed");
                std::thread::sleep(Duration::from_millis(1));
            }
            let surface = server.surface.clone().unwrap();
            let out = f(&surface);
            done.send(()).unwrap();
            client.join().unwrap();
            out
        }
    }

    /// A single-pixel surface clipped to rounded corners (`wm::corners`)
    /// converts on a converting output, zoomed or not, its partly covered
    /// corner pixels included (M16); unconverted, it draws as before.
    #[test]
    fn rounded_single_pixel_surface_is_converted() {
        use crate::wm::corners::{Clip, Part, Rounded};
        use smithay::backend::renderer::element::utils::RescaleRenderElement;
        use smithay::output::{PhysicalProperties, Subpixel};
        let Some((mut r, _gbm)) = gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut color = ColorState::default();
        color.set_output(&output, Some(dp3()), Some(dp3()));
        let plain = ColorState::default();
        let p = Params::new(
            &Description::srgb(),
            &Description::sdr_output(dp3()),
            Intent::Perceptual,
        );
        let (w, h, radius) = (16, 8, 4);
        let geo = Rectangle::<i32, Physical>::from_size((w, h).into());
        let black = Color32F::new(0.0, 0.0, 0.0, 1.0);
        // Opaque sRGB red, which this output shows visibly differently
        // (so an unconverted fill fails the checks below).
        let red = [1.0, 0.0, 0.0];
        let converted = p.convert(red).map(|v| v * 255.0);
        assert!(
            (0..3).any(|c| (converted[c] - red[c] * 255.0).abs() > 4.0),
            "{converted:?}"
        );
        let element = |r: &mut GlesRenderer, s: &WlSurface| {
            let e = with_states(s, |states| {
                WaylandSurfaceRenderElement::from_surface(
                    r,
                    s,
                    states,
                    (0.0, 0.0).into(),
                    1.0,
                    Kind::Unspecified,
                )
            })
            .unwrap()
            .unwrap();
            assert!(matches!(e.texture(), WaylandSurfaceTexture::SolidColor(_)));
            Rounded::new(e, geo, geo, radius, false)
        };
        // The pixels the arcs cross, and their coverage, at scale `k`.
        let partial = |k: i32| {
            let clip = Clip {
                geo,
                frame: geo,
                radius,
                top: false,
            };
            let dst = Rectangle::<i32, Physical>::from_size((w * k, h * k).into());
            let mut px = Vec::new();
            clip.draw::<()>(dst, &[dst], |part| {
                if let Part::Partial(p, c) = part {
                    px.push((p.loc.x, p.loc.y, c as f64));
                }
                Ok(())
            })
            .unwrap();
            assert!(!px.is_empty());
            px
        };
        let at = |out: &[u8], stride: i32, x: i32, y: i32| {
            let i = ((y * stride + x) * 4) as usize;
            [out[i], out[i + 1], out[i + 2]].map(f64::from)
        };
        let check = |out: &[u8], k: i32, want: [f64; 3], what: &str| {
            let stride = w * k;
            let centre = at(out, stride, stride / 2, h * k / 2);
            let corner = at(out, stride, 0, h * k - 1);
            for c in 0..3 {
                assert!(
                    (centre[c] - want[c]).abs() <= 1.0,
                    "{what} centre {centre:?} {want:?}"
                );
                assert_eq!(
                    corner[c], 0.0,
                    "{what}: the cut corner shows the clear colour"
                );
            }
            for (x, y, cov) in partial(k) {
                let got = at(out, stride, x, y);
                for c in 0..3 {
                    let want = want[c] * cov;
                    assert!(
                        (got[c] - want).abs() <= 1.5,
                        "{what} ({x},{y}) {cov}: {got:?} {want}"
                    );
                }
            }
        };
        single_pixel::with_surface([u32::MAX, 0, 0, u32::MAX], (w, h), |s| {
            for k in [1, 2] {
                let e = element(&mut r, s);
                let e = if k == 1 {
                    CaelumElement::Rounded(e)
                } else {
                    CaelumElement::ScaledRounded(RescaleRenderElement::from_element(
                        e,
                        (0, 0).into(),
                        k as f64,
                    ))
                };
                let managed = color.manage(&mut r, Some(&output), vec![e]);
                let clear = color.clear_color(Some(&output), black);
                let out = draw_managed_rows(&mut r, managed, (w * k, h * k), clear);
                check(&out, k, converted, &format!("converted ×{k}"));
                let e = CaelumElement::Rounded(element(&mut r, s));
                if k == 1 {
                    let managed = plain.manage(&mut r, Some(&output), vec![e]);
                    let out = draw_managed_rows(&mut r, managed, (w, h), black);
                    check(&out, 1, red.map(|v| v * 255.0), "unconverted");
                }
            }
        });
    }
}
