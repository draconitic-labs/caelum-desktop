//! Wallpaper packages: the manifest (`wallpaper.toml`), its checks, and
//! the GLSL each pass compiles from.
//!
//! A package is a directory:
//!
//! ```text
//! aurora/
//!   wallpaper.toml     manifest: passes, assets, parameters, rate, scale
//!   common.glsl        optional code shared by every pass
//!   image.glsl         one file per pass (Shadertoy's mainImage)
//!   assets/…           PNG or JPEG images
//! ```

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

pub const MANIFEST: &str = "wallpaper.toml";
/// Channels a pass may bind (`iChannel0..7`). GLES 3.0 guarantees 16
/// fragment texture units; eight leaves room and is twice Shadertoy's.
pub const MAX_CHANNELS: usize = 8;
/// `iTime` wraps below this (seconds): a binary32 below 2^12 is spaced at
/// most 2^-12 s (0.24 ms), far under a 240 Hz frame (Wallpaper.lean
/// `spacing_below_wrap`).
pub const TIME_WRAP_MAX: f64 = 4096.0;
/// The largest pass target side.
pub const MAX_SIDE: u32 = 8192;
/// Names a pass, asset or parameter may not take: the prelude's own.
pub const RESERVED: &[&str] = &[
    "iResolution",
    "iTime",
    "iTimeDelta",
    "iFrame",
    "iFrameRate",
    "iMouse",
    "iDate",
    "iChannelResolution",
    "iSampleRate",
    "cOutput",
    "cPointer",
    "cDesktop",
    "cSun",
    "cWeather",
    "cWind",
    "cAudio",
    "mainImage",
    "main",
    "noise",
    "audio",
];

/// A diagnostic: an error stops the package; a warning does not.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    /// Relative to the package directory (`image.glsl`, `wallpaper.toml`).
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

impl Diagnostic {
    pub fn error(
        file: impl Into<Option<String>>,
        line: Option<u32>,
        message: impl Into<String>,
    ) -> Self {
        Diagnostic {
            severity: Severity::Error,
            file: file.into(),
            line,
            message: message.into(),
        }
    }

    pub fn warning(
        file: impl Into<Option<String>>,
        line: Option<u32>,
        message: impl Into<String>,
    ) -> Self {
        Diagnostic {
            severity: Severity::Warning,
            file: file.into(),
            line,
            message: message.into(),
        }
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }
}

impl fmt::Display for Diagnostic {
    /// `file:line: error: message`, the form editors parse.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sev = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        match (&self.file, self.line) {
            (Some(file), Some(line)) => write!(f, "{file}:{line}: {sev}: {}", self.message),
            (Some(file), None) => write!(f, "{file}: {sev}: {}", self.message),
            _ => write!(f, "{sev}: {}", self.message),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Rgba8,
    Rgba16f,
    Rgba32f,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Filter {
    #[default]
    Linear,
    Nearest,
    /// Trilinear with mipmaps (assets only).
    Mipmap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Wrap {
    #[default]
    Clamp,
    Repeat,
    Mirror,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Blend {
    /// Overwrite (the default).
    #[default]
    None,
    /// `dst + src`: glows, particles.
    Add,
    /// `src·a + dst·(1−a)`.
    Alpha,
    /// `src + dst·(1−a)`, for premultiplied colour.
    Premultiplied,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Primitive {
    #[default]
    Points,
    Lines,
    Triangles,
}

/// What a pass starts from each frame.
#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum Clear {
    /// `"keep"`: draw over the pass's previous frame.
    Keep(String),
    Color([f32; 4]),
}

impl Default for Clear {
    fn default() -> Self {
        Clear::Color([0.0; 4])
    }
}

impl Clear {
    pub fn keeps(&self) -> bool {
        matches!(self, Clear::Keep(_))
    }
}

/// Geometry instead of a full-screen triangle: `vertices × instances`
/// primitives from the pass's vertex shader.
#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draw {
    pub vertex: String,
    #[serde(default)]
    pub primitive: Primitive,
    pub vertices: u32,
    #[serde(default = "one")]
    pub instances: u32,
}

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pass {
    pub name: String,
    pub shader: String,
    /// Relative to the output's pixels (the last pass: the package scale).
    pub scale: Option<f64>,
    /// A fixed size in pixels instead of a scale (simulation grids).
    pub size: Option<[u32; 2]>,
    #[serde(default)]
    pub format: Format,
    /// `iChannel0..`: pass names, asset names, `noise` or `audio`.
    #[serde(default)]
    pub channels: Vec<String>,
    /// How other passes sample this one.
    #[serde(default)]
    pub filter: Filter,
    #[serde(default)]
    pub wrap: Wrap,
    #[serde(default)]
    pub blend: Blend,
    pub clear: Option<Clear>,
    pub draw: Option<Draw>,
    /// Hidden surfaces: a 24-bit depth buffer, cleared each frame, with
    /// `GL_LESS` testing and writes on.
    #[serde(default)]
    pub depth: bool,
    /// Multisampling (2, 4 or 8), resolved before others sample the pass.
    #[serde(default)]
    pub samples: u32,
}

#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub path: String,
    #[serde(default = "mipmap")]
    pub filter: Filter,
    #[serde(default)]
    pub wrap: Wrap,
    /// Rows bottom-up, as Shadertoy uploads them, so `texture(img, uv)`
    /// with `uv = fragCoord / iResolution.xy` shows the image upright.
    #[serde(default = "yes")]
    pub flip: bool,
}

fn mipmap() -> Filter {
    Filter::Mipmap
}

fn yes() -> bool {
    true
}

/// A parameter: a uniform of the same name with a default the config can
/// override (`params = { speed = 0.5 }`).
#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    pub default: toml::Value,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// `float`, `int`, `bool`, `vec2`, `vec3`, `vec4` or `color`; inferred
    /// from the default when absent.
    #[serde(rename = "type")]
    pub ty: Option<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamType {
    Float,
    Int,
    Bool,
    Vec(u8),
    Color,
}

impl ParamType {
    pub fn glsl(self) -> &'static str {
        match self {
            ParamType::Float => "float",
            ParamType::Int => "int",
            ParamType::Bool => "bool",
            ParamType::Vec(2) => "vec2",
            ParamType::Vec(3) | ParamType::Color => "vec3",
            ParamType::Vec(_) => "vec4",
        }
    }
}

/// A parameter's value, ready for `glUniform*`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum Value {
    Float(f32),
    Int(i32),
    Bool(bool),
    Vec(Vec<f32>),
}

impl Param {
    pub fn kind(&self) -> Result<ParamType, String> {
        if let Some(t) = &self.ty {
            return match t.as_str() {
                "float" => Ok(ParamType::Float),
                "int" => Ok(ParamType::Int),
                "bool" => Ok(ParamType::Bool),
                "vec2" => Ok(ParamType::Vec(2)),
                "vec3" => Ok(ParamType::Vec(3)),
                "vec4" => Ok(ParamType::Vec(4)),
                "color" => Ok(ParamType::Color),
                other => Err(format!("unknown parameter type `{other}`")),
            };
        }
        match &self.default {
            toml::Value::Float(_) => Ok(ParamType::Float),
            toml::Value::Integer(_) => Ok(ParamType::Int),
            toml::Value::Boolean(_) => Ok(ParamType::Bool),
            toml::Value::Array(a) if (2..=4).contains(&a.len()) => {
                Ok(ParamType::Vec(a.len() as u8))
            }
            toml::Value::String(s) if s.starts_with('#') => Ok(ParamType::Color),
            _ => Err(
                "a default must be a number, a bool, an array of 2-4 numbers or \"#rrggbb\"".into(),
            ),
        }
    }

    /// `v` (the default, or an override) as this parameter's type,
    /// clamped to `min..max`.
    pub fn value(&self, v: &toml::Value) -> Result<Value, String> {
        let clamp = |x: f64| {
            let x = self.min.map_or(x, |m| x.max(m));
            self.max.map_or(x, |m| x.min(m))
        };
        let num = |v: &toml::Value| match v {
            toml::Value::Float(f) => Some(*f),
            toml::Value::Integer(i) => Some(*i as f64),
            _ => None,
        };
        match self.kind()? {
            ParamType::Float => num(v)
                .map(|x| Value::Float(clamp(x) as f32))
                .ok_or_else(|| "expected a number".into()),
            ParamType::Int => num(v)
                .map(|x| Value::Int(clamp(x).round() as i32))
                .ok_or_else(|| "expected an integer".into()),
            ParamType::Bool => v
                .as_bool()
                .map(Value::Bool)
                .ok_or_else(|| "expected true or false".into()),
            ParamType::Vec(n) => {
                let a = v.as_array().ok_or("expected an array")?;
                if a.len() != n as usize {
                    return Err(format!("expected {n} numbers"));
                }
                a.iter()
                    .map(|x| {
                        num(x)
                            .map(|x| clamp(x) as f32)
                            .ok_or_else(|| "expected numbers".to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Vec)
            }
            ParamType::Color => {
                let s = v.as_str().ok_or("expected \"#rrggbb\"")?;
                parse_color(s)
                    .map(|c| Value::Vec(c.to_vec()))
                    .ok_or_else(|| format!("`{s}` is not #rrggbb"))
            }
        }
    }
}

/// `#rrggbb` as three values in 0..1 (as written: sRGB-encoded).
pub fn parse_color(s: &str) -> Option<[f32; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let c = |i: usize| {
        u8::from_str_radix(&h[i..i + 2], 16)
            .ok()
            .map(|v| f32::from(v) / 255.0)
    };
    Some([c(0)?, c(2)?, c(4)?])
}

#[derive(Clone, Debug, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    /// Frames per second while shown. The engine snaps it to a whole
    /// number of the output's refresh periods (even pacing). Packages
    /// that read no time input render only when an input changes.
    #[serde(default = "default_fps")]
    pub fps: f64,
    /// Render scale of the last pass relative to the output's pixels; the
    /// compositor scales the frame to the output with its bilinear sampler.
    #[serde(default = "default_scale")]
    pub scale: f64,
    /// Seconds after which the animation repeats exactly; `iTime` wraps at
    /// the largest multiple of it below 4096 s, so the wrap is seamless.
    #[serde(default)]
    pub period: f64,
    /// GPU milliseconds per frame at 1920×1080 the author wants to stay
    /// under: `check` says when it is over. Nothing is refused for its cost.
    pub budget_ms: Option<f64>,
    /// Adds ±½ LSB of noise to the shown frame so 8-bit gradients do not
    /// band.
    #[serde(default = "yes")]
    pub dither: bool,
    pub common: Option<String>,
    #[serde(default)]
    pub pass: Vec<Pass>,
    #[serde(default)]
    pub assets: BTreeMap<String, Asset>,
    #[serde(default)]
    pub params: BTreeMap<String, Param>,
}

fn default_fps() -> f64 {
    30.0
}

fn default_scale() -> f64 {
    1.0
}

/// What a channel of a pass reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Pass `i` as rendered earlier in this frame.
    Pass(usize),
    /// Pass `i` as it was at the end of the previous frame (itself, or a
    /// later pass).
    Previous(usize),
    Asset(String),
    Noise,
    Audio,
}

/// A shader's file name and its text.
pub type ShaderFile = (String, String);

/// A package read from disk: the manifest, the sources, and what each
/// channel resolves to. Building it reports every problem it can find
/// without a GPU.
#[derive(Clone, Debug)]
pub struct Package {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub common: Option<ShaderFile>,
    /// Per pass: the fragment shader and the vertex shader.
    pub sources: Vec<(ShaderFile, Option<ShaderFile>)>,
    pub channels: Vec<Vec<Source>>,
    /// Passes read as a previous frame (need two textures).
    pub feedback: Vec<bool>,
    /// Parameter values after the defaults and the config's overrides.
    pub values: BTreeMap<String, (ParamType, Value)>,
}

fn is_ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.starts_with("gl_")
        && !s.contains("__")
}

/// GLSL ES 3.00 keywords and reserved words a name may not take.
const KEYWORDS: &[&str] = &[
    "attribute",
    "const",
    "uniform",
    "varying",
    "layout",
    "centroid",
    "flat",
    "smooth",
    "break",
    "continue",
    "do",
    "for",
    "while",
    "switch",
    "case",
    "default",
    "if",
    "else",
    "in",
    "out",
    "inout",
    "float",
    "int",
    "void",
    "bool",
    "true",
    "false",
    "invariant",
    "discard",
    "return",
    "mat2",
    "mat3",
    "mat4",
    "vec2",
    "vec3",
    "vec4",
    "ivec2",
    "ivec3",
    "ivec4",
    "bvec2",
    "bvec3",
    "bvec4",
    "uint",
    "uvec2",
    "uvec3",
    "uvec4",
    "lowp",
    "mediump",
    "highp",
    "precision",
    "sampler2D",
    "sampler3D",
    "samplerCube",
    "struct",
    "texture",
    "input",
    "output",
    "sample",
    "filter",
    "active",
    "common",
    "partition",
];

impl Package {
    /// Reads `dir` (or the directory of a `wallpaper.toml` path) with the
    /// config's parameter overrides. `Err` carries every error found;
    /// warnings come back in the `Ok` value's list too.
    pub fn load(
        path: &Path,
        overrides: &BTreeMap<String, toml::Value>,
    ) -> Result<(Package, Vec<Diagnostic>), Vec<Diagnostic>> {
        let dir = if path.file_name().is_some_and(|n| n == MANIFEST) {
            path.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            path.to_path_buf()
        };
        let mpath = dir.join(MANIFEST);
        let text = std::fs::read_to_string(&mpath).map_err(|e| {
            vec![Diagnostic::error(
                Some(MANIFEST.to_owned()),
                None,
                format!("{}: {e}", mpath.display()),
            )]
        })?;
        let manifest: Manifest = toml::from_str(&text).map_err(|e| {
            let line = e
                .span()
                .map(|s| text[..s.start.min(text.len())].lines().count().max(1) as u32);
            vec![Diagnostic::error(
                Some(MANIFEST.to_owned()),
                line,
                e.message().to_owned(),
            )]
        })?;
        let mut d = Vec::new();
        let pkg = Package::from_manifest(dir, manifest, overrides, &mut d);
        if d.iter().any(Diagnostic::is_error) {
            return Err(d);
        }
        Ok((pkg.expect("no errors means a package"), d))
    }

    fn from_manifest(
        dir: PathBuf,
        m: Manifest,
        overrides: &BTreeMap<String, toml::Value>,
        d: &mut Vec<Diagnostic>,
    ) -> Option<Package> {
        let man = || Some(MANIFEST.to_owned());
        if m.name.trim().is_empty() {
            d.push(Diagnostic::error(man(), None, "`name` is empty"));
        }
        if !(0.0..=240.0).contains(&m.fps) || !m.fps.is_finite() {
            d.push(Diagnostic::error(
                man(),
                None,
                format!("`fps` = {} is outside 0..240", m.fps),
            ));
        }
        if !(m.scale > 0.0 && m.scale <= 2.0) {
            d.push(Diagnostic::error(
                man(),
                None,
                format!("`scale` = {} is outside (0, 2]", m.scale),
            ));
        }
        if !(m.period >= 0.0 && m.period.is_finite()) {
            d.push(Diagnostic::error(
                man(),
                None,
                "`period` must be 0 (none) or a positive number of seconds",
            ));
        }
        if m.budget_ms.is_some_and(|b| !(b > 0.0 && b.is_finite())) {
            d.push(Diagnostic::error(
                man(),
                None,
                "`budget_ms` must be positive",
            ));
        }
        if m.pass.is_empty() {
            d.push(Diagnostic::error(
                man(),
                None,
                "no `[[pass]]`: a package needs at least one",
            ));
            return None;
        }
        // Names: unique identifiers across passes, assets and parameters.
        let mut names: BTreeMap<String, &str> = BTreeMap::new();
        let mut name_ok = |name: &str, what: &'static str, d: &mut Vec<Diagnostic>| {
            if !is_ident(name) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("{what} name `{name}` is not a GLSL identifier"),
                ));
            } else if RESERVED.contains(&name) || KEYWORDS.contains(&name) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("{what} name `{name}` is reserved"),
                ));
            } else if let Some(prev) = names.insert(name.to_owned(), what) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("`{name}` names a {prev} and a {what}"),
                ));
            }
        };
        for p in &m.pass {
            name_ok(&p.name, "pass", d);
        }
        for a in m.assets.keys() {
            name_ok(a, "asset", d);
        }
        for p in m.params.keys() {
            name_ok(p, "parameter", d);
        }
        // Sources.
        let read = |file: &str, d: &mut Vec<Diagnostic>| -> Option<(String, String)> {
            match std::fs::read_to_string(dir.join(file)) {
                Ok(s) => Some((file.to_owned(), s)),
                Err(e) => {
                    d.push(Diagnostic::error(man(), None, format!("{file}: {e}")));
                    None
                }
            }
        };
        let common = m.common.as_deref().and_then(|f| read(f, d));
        if let Some((f, s)) = &common {
            lint_source(f, s, false, false, d);
        }
        let last = m.pass.len() - 1;
        let mut sources = Vec::new();
        for (i, p) in m.pass.iter().enumerate() {
            let frag = read(&p.shader, d);
            if let Some((f, s)) = &frag {
                lint_source(f, s, true, false, d);
            }
            let vert = p.draw.as_ref().and_then(|dr| {
                let v = read(&dr.vertex, d);
                if let Some((f, s)) = &v {
                    lint_source(f, s, false, true, d);
                }
                if dr.vertices == 0 || dr.instances == 0 {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!(
                            "pass `{}`: `vertices` and `instances` must be at least 1",
                            p.name
                        ),
                    ));
                }
                if u64::from(dr.vertices) * u64::from(dr.instances) > 16 << 20 {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!("pass `{}`: more than 16 M vertices a frame", p.name),
                    ));
                }
                v
            });
            if let Some(s) = p.scale
                && !(s > 0.0 && s <= 2.0)
            {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: `scale` = {s} is outside (0, 2]", p.name),
                ));
            }
            if let Some([w, h]) = p.size {
                if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!("pass `{}`: `size` must be 1..{MAX_SIDE}", p.name),
                    ));
                }
                if i == last {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        "the last pass is the shown frame: it takes the output's size, not `size`",
                    ));
                }
            }
            if i == last && p.scale.is_some() {
                d.push(Diagnostic::warning(
                    man(),
                    None,
                    "the last pass's `scale` is ignored: set the package's `scale`",
                ));
            }
            if p.filter == Filter::Mipmap {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: `mipmap` is for assets", p.name),
                ));
            }
            if p.channels.len() > MAX_CHANNELS {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: at most {MAX_CHANNELS} channels", p.name),
                ));
            }
            if let Some(Clear::Keep(k)) = &p.clear
                && k != "keep"
            {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: `clear` is \"keep\" or [r, g, b, a]", p.name),
                ));
            }
            if !matches!(p.samples, 0 | 1 | 2 | 4 | 8) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: `samples` is 2, 4 or 8", p.name),
                ));
            }
            if p.samples > 1 && p.clear.as_ref().is_some_and(Clear::keeps) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("pass `{}`: `samples` cannot `keep` the previous frame", p.name),
                ));
            }
            if i == last && (p.depth || p.samples > 1) {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    "the shown pass has no `depth` or `samples`; draw in a pass before it and read that",
                ));
            }
            sources.push((frag, vert));
        }
        // Channels.
        let index: BTreeMap<&str, usize> = m
            .pass
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.as_str(), i))
            .collect();
        let mut feedback = vec![false; m.pass.len()];
        let mut channels = Vec::new();
        for (i, p) in m.pass.iter().enumerate() {
            let mut ch = Vec::new();
            for c in &p.channels {
                let src = if let Some(&j) = index.get(c.as_str()) {
                    if j == last {
                        d.push(Diagnostic::error(
                            man(),
                            None,
                            format!("pass `{}` reads `{c}`, the shown pass; add a pass before it and read that", p.name),
                        ));
                        continue;
                    }
                    if j >= i {
                        feedback[j] = true;
                        Source::Previous(j)
                    } else {
                        Source::Pass(j)
                    }
                } else if m.assets.contains_key(c) {
                    Source::Asset(c.clone())
                } else if c == "noise" {
                    Source::Noise
                } else if c == "audio" {
                    Source::Audio
                } else {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!(
                            "pass `{}`: channel `{c}` is not a pass, an asset, `noise` or `audio`",
                            p.name
                        ),
                    ));
                    continue;
                };
                ch.push(src);
            }
            channels.push(ch);
        }
        for (i, p) in m.pass.iter().enumerate() {
            if p.clear.as_ref().is_some_and(Clear::keeps) && i == last {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    "the shown pass cannot `keep` its previous frame; keep in a pass before it",
                ));
            }
        }
        // Assets.
        for (name, a) in &m.assets {
            let p = dir.join(&a.path);
            if !p.is_file() {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("asset `{name}`: {} not found", a.path),
                ));
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("asset `{name}`: only PNG and JPEG images"),
                ));
            }
        }
        // Parameters.
        let mut values = BTreeMap::new();
        for (name, p) in &m.params {
            let kind = match p.kind() {
                Ok(k) => k,
                Err(e) => {
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!("parameter `{name}`: {e}"),
                    ));
                    continue;
                }
            };
            if let (Some(lo), Some(hi)) = (p.min, p.max)
                && lo > hi
            {
                d.push(Diagnostic::error(
                    man(),
                    None,
                    format!("parameter `{name}`: min > max"),
                ));
            }
            let v = overrides.get(name).unwrap_or(&p.default);
            match p.value(v) {
                Ok(v) => {
                    values.insert(name.clone(), (kind, v));
                }
                Err(e) => {
                    let whose = if overrides.contains_key(name) {
                        "override"
                    } else {
                        "default"
                    };
                    d.push(Diagnostic::error(
                        man(),
                        None,
                        format!("parameter `{name}` {whose}: {e}"),
                    ));
                }
            }
        }
        for k in overrides.keys() {
            if !m.params.contains_key(k) {
                d.push(Diagnostic::warning(
                    None,
                    None,
                    format!("the config sets `{k}`, which the package does not declare"),
                ));
            }
        }
        if sources.iter().any(|(f, _)| f.is_none()) {
            return None;
        }
        let sources = sources
            .into_iter()
            .map(|(f, v)| (f.expect("checked above"), v))
            .collect();
        Some(Package {
            dir,
            manifest: m,
            common,
            sources,
            channels,
            feedback,
            values,
        })
    }

    /// Whether some pass reads its own or a later pass's previous frame.
    pub fn has_feedback(&self) -> bool {
        self.feedback.iter().any(|&f| f)
            || self
                .manifest
                .pass
                .iter()
                .any(|p| p.clear.as_ref().is_some_and(Clear::keeps))
    }

    /// The period `iTime` wraps at.
    pub fn time_wrap(&self) -> f64 {
        time_wrap(self.manifest.period)
    }
}

/// The largest multiple of `period` not above [`TIME_WRAP_MAX`]; the max
/// itself when the period is unknown (0) or longer.
pub fn time_wrap(period: f64) -> f64 {
    if period <= 0.0 || period >= TIME_WRAP_MAX {
        return if period <= 0.0 { TIME_WRAP_MAX } else { period };
    }
    period * (TIME_WRAP_MAX / period).floor()
}

/// Checks a source for what the prelude already provides or forbids.
fn lint_source(file: &str, src: &str, fragment: bool, vertex: bool, d: &mut Vec<Diagnostic>) {
    let mut has_main_image = false;
    for (n, line) in src.lines().enumerate() {
        let ln = Some(n as u32 + 1);
        let t = line.trim_start();
        let code = t.split("//").next().unwrap_or("");
        if t.starts_with("#version") {
            d.push(Diagnostic::error(
                Some(file.into()),
                ln,
                "remove `#version`: the engine adds `#version 300 es` and the prelude",
            ));
        }
        if code.contains("mainImage") {
            has_main_image = true;
        }
        if code.contains("gl_FragColor") {
            d.push(Diagnostic::error(
                Some(file.into()),
                ln,
                "`gl_FragColor` is GLSL ES 1.0: write `fragColor` in mainImage",
            ));
        }
        if code.contains("texture2D(") {
            d.push(Diagnostic::error(
                Some(file.into()),
                ln,
                "`texture2D` is GLSL ES 1.0: use `texture`",
            ));
        }
        if fragment && !vertex && code.contains("void main(") {
            d.push(Diagnostic::error(Some(file.into()), ln, "define `void mainImage(out vec4 fragColor, in vec2 fragCoord)`, not `main`: the engine supplies main"));
        }
        if code.contains("precision ") && code.contains(';') {
            d.push(Diagnostic::warning(
                Some(file.into()),
                ln,
                "the prelude sets highp precision already",
            ));
        }
        let uni = code.trim_start();
        if uni.starts_with("uniform ") {
            for r in RESERVED {
                if uni.contains(&format!(" {r};")) || uni.contains(&format!(" {r}[")) {
                    d.push(Diagnostic::error(
                        Some(file.into()),
                        ln,
                        format!("`{r}` is declared by the prelude; remove this line"),
                    ));
                }
            }
        }
    }
    if fragment && !vertex && !has_main_image {
        d.push(Diagnostic::error(Some(file.into()), None, "no `mainImage`: a pass defines `void mainImage(out vec4 fragColor, in vec2 fragCoord)`"));
    }
    if vertex && !src.contains("void main(") {
        d.push(Diagnostic::error(
            Some(file.into()),
            None,
            "a vertex shader defines `void main()` and writes `gl_Position`",
        ));
    }
}

/// Where a package named `name` lives: a path as given, else the first of
/// that name in [`search_dirs`].
pub fn resolve(name: &str) -> Option<PathBuf> {
    let p = caelum_config::paths::expand_tilde(Path::new(name));
    if p.join(MANIFEST).is_file() || p.file_name().is_some_and(|n| n == MANIFEST) && p.is_file() {
        return Some(p);
    }
    search_dirs()
        .into_iter()
        .map(|d| d.join(name))
        .find(|d| d.join(MANIFEST).is_file())
}

/// The directories packages are looked up in, user's first.
pub fn search_dirs() -> Vec<PathBuf> {
    let data = caelum_config::paths::data_home();
    let mut v = vec![
        data.join("caelum/wallpapers"),
        data.join("diorama/wallpapers"),
    ];
    let dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    v.extend(
        dirs.split(':')
            .filter(|s| !s.is_empty())
            .map(|d| PathBuf::from(d).join("caelum/wallpapers")),
    );
    v
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= u64::from(*b);
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
}

/// Changes whenever a file of the package (or of a folder in it) changes:
/// names, sizes and modification times.
pub fn fingerprint(dir: &Path) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut walk = vec![dir.to_path_buf()];
    let mut depth = 0;
    while !walk.is_empty() && depth < 3 {
        let mut next = Vec::new();
        for d in walk {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            let mut es: Vec<_> = rd.flatten().collect();
            es.sort_by_key(|e| e.file_name());
            for e in es {
                let Ok(m) = e.metadata() else { continue };
                fnv(&mut h, e.file_name().as_encoded_bytes());
                if m.is_dir() {
                    next.push(e.path());
                } else {
                    fnv(&mut h, &m.len().to_le_bytes());
                    let t = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    fnv(&mut h, &t.to_le_bytes());
                }
            }
        }
        walk = next;
        depth += 1;
    }
    h
}

/// The record of a package version that hung or faulted the GPU in the
/// live engine; the engine will not run that version again.
fn fault_file(dir: &Path) -> PathBuf {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    fnv(&mut h, dir.as_os_str().as_encoded_bytes());
    caelum_config::paths::state_dir().join(format!("wallpaper/faults/{h:016x}.json"))
}

pub fn record_fault(dir: &Path, message: &str) {
    let f = fault_file(dir);
    if let Some(p) = f.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let v = serde_json::json!({
        "package": dir,
        "fingerprint": format!("{:016x}", fingerprint(dir)),
        "message": message,
        "unix": crate::inputs::unix_now() as i64,
    });
    let _ = std::fs::write(f, v.to_string());
}

/// The user asked for the package again: it gets another try.
pub fn forget_fault(dir: &Path) {
    let _ = std::fs::remove_file(fault_file(dir));
}

/// The fault this exact version of the package caused, if any. It keeps a
/// wallpaper that took the GPU down from starting by itself at every login.
pub fn recorded_fault(dir: &Path) -> Option<String> {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fault_file(dir)).ok()?).ok()?;
    (v["fingerprint"].as_str()? == format!("{:016x}", fingerprint(dir)))
        .then(|| v["message"].as_str().unwrap_or("").to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (f, s) in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("caelum-wp-test-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    const IMG: &str =
        "void mainImage(out vec4 fragColor, in vec2 fragCoord) { fragColor = vec4(1.0); }\n";

    #[test]
    fn minimal_package_loads() {
        let d = scratch("min");
        write(
            &d,
            &[
                (
                    MANIFEST,
                    "name = \"t\"\n[[pass]]\nname = \"img\"\nshader = \"i.glsl\"\n",
                ),
                ("i.glsl", IMG),
            ],
        );
        let (p, w) = Package::load(&d, &BTreeMap::new()).unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(p.manifest.fps, 30.0);
        assert!(!p.has_feedback());
    }

    #[test]
    fn channels_resolve_feedback_and_order() {
        let d = scratch("chan");
        write(
            &d,
            &[
                (
                    MANIFEST,
                    "name = \"t\"\n[[pass]]\nname = \"sim\"\nshader = \"s.glsl\"\nchannels = [\"sim\", \"noise\"]\n\
                     [[pass]]\nname = \"img\"\nshader = \"i.glsl\"\nchannels = [\"sim\"]\n",
                ),
                ("s.glsl", IMG),
                ("i.glsl", IMG),
            ],
        );
        let (p, _) = Package::load(&d, &BTreeMap::new()).unwrap();
        assert_eq!(p.channels[0], vec![Source::Previous(0), Source::Noise]);
        assert_eq!(p.channels[1], vec![Source::Pass(0)]);
        assert_eq!(p.feedback, vec![true, false]);
    }

    #[test]
    fn errors_name_the_file_and_line() {
        let d = scratch("err");
        write(
            &d,
            &[
                (
                    MANIFEST,
                    "name = \"t\"\n[[pass]]\nname = \"img\"\nshader = \"i.glsl\"\nchannels = [\"img\", \"nope\"]\n",
                ),
                (
                    "i.glsl",
                    "#version 300 es\nvoid main() { gl_FragColor = texture2D(x, y); }\n",
                ),
            ],
        );
        let e = Package::load(&d, &BTreeMap::new()).unwrap_err();
        let text: Vec<String> = e.iter().map(|d| d.to_string()).collect();
        assert!(
            text.iter()
                .any(|t| t.starts_with("i.glsl:1: error: remove `#version`")),
            "{text:?}"
        );
        assert!(
            text.iter()
                .any(|t| t.starts_with("i.glsl:2: error: `gl_FragColor`")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t.contains("the shown pass")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t.contains("`nope` is not a pass")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|t| t.contains("no `mainImage`")),
            "{text:?}"
        );
    }

    #[test]
    fn depth_and_samples_are_checked() {
        let d = scratch("depth");
        let try_ = |geo: &str, img: &str| {
            let toml = format!(
                "name = \"t\"\n[[pass]]\nname = \"geo\"\nshader = \"i.glsl\"\n{geo}\n\
                 [[pass]]\nname = \"img\"\nshader = \"i.glsl\"\n{img}\n"
            );
            write(&d, &[(MANIFEST, toml.as_str()), ("i.glsl", IMG)]);
            Package::load(&d, &BTreeMap::new())
        };
        let (p, _) = try_("depth = true\nsamples = 4", "").unwrap();
        assert!(p.manifest.pass[0].depth && p.manifest.pass[0].samples == 4);
        assert!(!p.manifest.pass[1].depth && p.manifest.pass[1].samples == 0);
        for (geo, img, want) in [
            ("samples = 3", "", "`samples` is 2, 4 or 8"),
            ("samples = 4\nclear = \"keep\"", "", "cannot `keep`"),
            ("", "depth = true", "the shown pass has no `depth`"),
        ] {
            let e = try_(geo, img).unwrap_err();
            assert!(e.iter().any(|x| x.to_string().contains(want)), "{e:?}");
        }
    }

    #[test]
    fn manifest_syntax_error_has_a_line() {
        let d = scratch("syn");
        write(&d, &[(MANIFEST, "name = \"t\"\nfps = \n")]);
        let e = Package::load(&d, &BTreeMap::new()).unwrap_err();
        assert_eq!(e[0].file.as_deref(), Some(MANIFEST));
        assert_eq!(e[0].line, Some(2));
    }

    #[test]
    fn params_infer_clamp_and_override() {
        let d = scratch("par");
        write(
            &d,
            &[
                (
                    MANIFEST,
                    "name = \"t\"\n[[pass]]\nname = \"img\"\nshader = \"i.glsl\"\n\
                     [params.speed]\ndefault = 1.0\nmin = 0.0\nmax = 2.0\n\
                     [params.tint]\ndefault = \"#ff8000\"\n\
                     [params.count]\ndefault = 3\n",
                ),
                ("i.glsl", IMG),
            ],
        );
        let mut o = BTreeMap::new();
        o.insert("speed".to_owned(), toml::Value::Float(9.0));
        let (p, _) = Package::load(&d, &o).unwrap();
        assert_eq!(p.values["speed"], (ParamType::Float, Value::Float(2.0)));
        assert_eq!(p.values["count"], (ParamType::Int, Value::Int(3)));
        match &p.values["tint"].1 {
            Value::Vec(v) => assert!(
                (v[0] - 1.0).abs() < 1e-6 && (v[1] - 128.0 / 255.0).abs() < 1e-6 && v[2] == 0.0
            ),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn reserved_and_duplicate_names_are_refused() {
        let d = scratch("names");
        write(
            &d,
            &[
                (
                    MANIFEST,
                    "name = \"t\"\n[[pass]]\nname = \"iTime\"\nshader = \"i.glsl\"\n[[pass]]\nname = \"a\"\nshader = \"i.glsl\"\n[params.a]\ndefault = 1.0\n",
                ),
                ("i.glsl", IMG),
            ],
        );
        let e = Package::load(&d, &BTreeMap::new()).unwrap_err();
        assert!(
            e.iter().any(|d| d.message.contains("`iTime` is reserved")),
            "{e:?}"
        );
        assert!(
            e.iter()
                .any(|d| d.message.contains("names a pass and a parameter")),
            "{e:?}"
        );
    }

    #[test]
    fn time_wrap_is_a_multiple_of_the_period() {
        assert_eq!(time_wrap(0.0), 4096.0);
        assert_eq!(time_wrap(120.0), 4080.0);
        assert_eq!(time_wrap(10_000.0), 10_000.0);
        let w = time_wrap(7.3);
        assert!(w <= 4096.0 && (w / 7.3 - (w / 7.3).round()).abs() < 1e-9);
    }
}
