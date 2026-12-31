//! The dark base map without a key: OpenFreeMap's vector tiles drawn here
//! in Dark Matter's colours.
//!
//! The original widget's dark map is CARTO's `dark_all` raster, asked for
//! without a key; since September 2026 CARTO answers every such request
//! with an "API KEY REQUIRED" watermark, for vector tiles too ("one
//! parameter, on every tile, style, glyph and sprite URL under
//! basemaps.cartocdn.com. Raster and vector alike"). OpenFreeMap's public
//! instance needs no key, no registration and has no request limit
//! (commercial use allowed); its tiles use the OpenMapTiles schema, and its
//! `dark` style is Dark Matter for that schema: the same colours, widths
//! and label rules this module transcribes. Attribution: "OpenFreeMap © OpenMapTiles Data from OpenStreetMap".
//!
//! Zoom: a vector tile at zoom `z` covers what a 256-pixel raster tile
//! covers at `z + 1` (vector styles count zoom in 512-pixel tiles), so the
//! raster tile `(z, x, y)` the map asks for is one quadrant of vector tile
//! `(z - 1, x / 2, y / 2)`, styled at zoom `z - 1`, as MapLibre would show
//! it. Fills and lines are drawn into the tile image off the UI thread;
//! labels are kept as points and placed at paint time in screen space
//! ([`place`]), so they are never cut at tile edges and never overlap.

use serde_json::Value as Json;
use wisp::Point;
use wisp::color::Color;
use wisp::image::Image;
use wisp::render::path::{LineCap, stroke_polylines};
use wisp::render::raster::{Paint, Scratch, Target};

/// OpenFreeMap's TileJSON; its `tiles` template names the weekly build.
pub const TILEJSON: &str = "https://tiles.openfreemap.org/planet";

/// The tile URL template from the TileJSON (`…/{z}/{x}/{y}.pbf`).
pub fn template(tilejson: &[u8]) -> Option<String> {
    let v: Json = serde_json::from_slice(tilejson).ok()?;
    let t = v["tiles"].get(0)?.as_str()?;
    (t.starts_with("https://") && t.contains("{z}") && t.contains("{x}") && t.contains("{y}"))
        .then(|| t.to_owned())
}

/// The vector tile holding raster tile `(z, x, y)`, and the quadrant.
pub fn parent(z: u8, x: u32, y: u32) -> ((u8, u32, u32), (u32, u32)) {
    ((z.saturating_sub(1), x / 2, y / 2), (x % 2, y % 2))
}

// ---------------------------------------------------------------- decoding

/// A protobuf field's payload.
enum Wire<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed(u64),
}

struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Pb { b, i: 0 }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.b.get(self.i)?;
            self.i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(v);
            }
        }
        None
    }

    /// The next field, or `None` at the end (or on malformed input).
    fn field(&mut self) -> Option<(u32, Wire<'a>)> {
        if self.i >= self.b.len() {
            return None;
        }
        let key = self.varint()?;
        let wire = match key & 7 {
            0 => Wire::Varint(self.varint()?),
            1 => {
                let s = self.b.get(self.i..self.i + 8)?;
                self.i += 8;
                Wire::Fixed(u64::from_le_bytes(s.try_into().ok()?))
            }
            2 => {
                let n = usize::try_from(self.varint()?).ok()?;
                let s = self.b.get(self.i..self.i.checked_add(n)?)?;
                self.i += n;
                Wire::Bytes(s)
            }
            5 => {
                let s = self.b.get(self.i..self.i + 4)?;
                self.i += 4;
                Wire::Fixed(u64::from(u32::from_le_bytes(s.try_into().ok()?)))
            }
            _ => return None,
        };
        Some(((key >> 3) as u32, wire))
    }
}

fn packed(b: &[u8]) -> Vec<u32> {
    let mut p = Pb::new(b);
    let mut out = Vec::new();
    while let Some(v) = p.varint() {
        out.push(v as u32);
    }
    out
}

/// A property value.
#[derive(Clone, Debug, PartialEq)]
pub enum Val<'a> {
    Str(&'a str),
    Num(f64),
    Bool(bool),
}

impl Val<'_> {
    fn num(&self) -> Option<f64> {
        match self {
            Val::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn value(b: &[u8]) -> Option<Val<'_>> {
    let mut p = Pb::new(b);
    let (f, w) = p.field()?;
    Some(match (f, w) {
        (1, Wire::Bytes(s)) => Val::Str(std::str::from_utf8(s).ok()?),
        (2, Wire::Fixed(v)) => Val::Num(f64::from(f32::from_bits(v as u32))),
        (3, Wire::Fixed(v)) => Val::Num(f64::from_bits(v)),
        (4 | 5, Wire::Varint(v)) => Val::Num(v as i64 as f64),
        (6, Wire::Varint(v)) => Val::Num(((v >> 1) as i64 ^ -((v & 1) as i64)) as f64),
        (7, Wire::Varint(v)) => Val::Bool(v != 0),
        _ => return None,
    })
}

/// One MVT layer.
pub struct Layer<'a> {
    pub name: &'a str,
    pub extent: f32,
    keys: Vec<&'a str>,
    values: Vec<Val<'a>>,
    features: Vec<&'a [u8]>,
}

/// One feature: its type (1 point, 2 line, 3 polygon), tags and geometry.
pub struct Feature<'l, 'a> {
    layer: &'l Layer<'a>,
    pub kind: u32,
    tags: Vec<u32>,
    geometry: Vec<u32>,
}

impl<'a> Layer<'a> {
    fn parse(b: &'a [u8]) -> Option<Layer<'a>> {
        let mut l = Layer {
            name: "",
            extent: 4096.0,
            keys: Vec::new(),
            values: Vec::new(),
            features: Vec::new(),
        };
        let mut p = Pb::new(b);
        while let Some((f, w)) = p.field() {
            match (f, w) {
                (1, Wire::Bytes(s)) => l.name = std::str::from_utf8(s).ok()?,
                (2, Wire::Bytes(s)) => l.features.push(s),
                (3, Wire::Bytes(s)) => l.keys.push(std::str::from_utf8(s).ok()?),
                (4, Wire::Bytes(s)) => l.values.push(value(s).unwrap_or(Val::Bool(false))),
                (5, Wire::Varint(v)) if v > 0 => l.extent = v as f32,
                _ => {}
            }
        }
        Some(l)
    }

    pub fn features(&self) -> impl Iterator<Item = Feature<'_, 'a>> {
        self.features.iter().map(move |b| {
            let mut f = Feature {
                layer: self,
                kind: 0,
                tags: Vec::new(),
                geometry: Vec::new(),
            };
            let mut p = Pb::new(b);
            while let Some((n, w)) = p.field() {
                match (n, w) {
                    (2, Wire::Bytes(s)) => f.tags = packed(s),
                    (3, Wire::Varint(v)) => f.kind = v as u32,
                    (4, Wire::Bytes(s)) => f.geometry = packed(s),
                    _ => {}
                }
            }
            f
        })
    }
}

/// The layers of a vector tile (gzip-wrapped or not).
pub fn layers(tile: &[u8]) -> Vec<Layer<'_>> {
    let mut out = Vec::new();
    let mut p = Pb::new(tile);
    while let Some((f, w)) = p.field() {
        if let (3, Wire::Bytes(s)) = (f, w)
            && let Some(l) = Layer::parse(s)
        {
            out.push(l);
        }
    }
    out
}

/// A tile's bytes as protobuf: gzip is undone if the server stored it so.
pub fn unwrap(bytes: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(bytes), &mut out).ok()?;
        Some(out.into())
    } else {
        Some(bytes.into())
    }
}

impl<'a> Feature<'_, 'a> {
    pub fn get(&self, key: &str) -> Option<&Val<'a>> {
        self.tags.chunks_exact(2).find_map(|kv| {
            (self.layer.keys.get(kv[0] as usize) == Some(&key))
                .then(|| self.layer.values.get(kv[1] as usize))
                .flatten()
        })
    }

    fn is(&self, key: &str, v: &str) -> bool {
        self.get(key).and_then(Val::str) == Some(v)
    }

    fn num(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Val::num)
    }

    /// The geometry's parts in tile units: rings, lines or points.
    pub fn parts(&self) -> Vec<Vec<Point>> {
        let mut parts: Vec<Vec<Point>> = Vec::new();
        let (mut x, mut y) = (0i32, 0i32);
        let mut i = 0;
        let g = &self.geometry;
        let zz = |v: u32| ((v >> 1) as i32) ^ -((v & 1) as i32);
        while i < g.len() {
            let (cmd, count) = (g[i] & 7, (g[i] >> 3) as usize);
            i += 1;
            match cmd {
                1 | 2 => {
                    for _ in 0..count {
                        let (Some(&dx), Some(&dy)) = (g.get(i), g.get(i + 1)) else {
                            return parts;
                        };
                        i += 2;
                        x = x.wrapping_add(zz(dx));
                        y = y.wrapping_add(zz(dy));
                        if cmd == 1 || parts.is_empty() {
                            parts.push(Vec::new());
                        }
                        if let Some(p) = parts.last_mut() {
                            p.push(Point::new(x as f32, y as f32));
                        }
                    }
                }
                7 => {}
                _ => return parts,
            }
        }
        parts
    }
}

// ---------------------------------------------------------------- style

/// A zoom function: stops and the exponential base (1 is linear), as the
/// style's `interpolate` expressions.
fn interp(z: f32, base: f32, stops: &[(f32, f32)]) -> f32 {
    let (first, last) = (stops[0], stops[stops.len() - 1]);
    if z <= first.0 {
        return first.1;
    }
    if z >= last.0 {
        return last.1;
    }
    let i = stops.windows(2).position(|w| z < w[1].0).unwrap_or(0);
    let ((z0, v0), (z1, v1)) = (stops[i], stops[i + 1]);
    let t = if (base - 1.0).abs() < 1e-6 {
        (z - z0) / (z1 - z0)
    } else {
        (base.powf(z - z0) - 1.0) / (base.powf(z1 - z0) - 1.0)
    };
    v0 + (v1 - v0) * t
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::rgb(r, g, b)
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::rgba(r, g, b, (a * 255.0).round() as u8)
}

/// Grey from a `hsl(0,0%,L%)` lightness.
fn grey(l: f32) -> u8 {
    (l * 2.55).round() as u8
}

pub const BACKGROUND: (u8, u8, u8) = (12, 12, 12);

/// Label text colour and halo (`place_*`).
pub const LABEL: (u8, u8, u8) = (101, 101, 101);

/// `highway_name_motorway`'s `text-color` (`hsl(0,0%,37%)`), no halo.
pub const MOTORWAY_REF: Color = Color::rgb(94, 94, 94);

/// A line label's text colour, and its halo (width, colour) if it has
/// one: road names `rgba(80,78,78,1)` with a 1-pixel black halo; lake
/// names black at 70 % (their halo has no width).
pub fn line_label_colors(kind: LineKind) -> (Color, Option<(f32, Color)>) {
    match kind {
        LineKind::Water => (rgba(0, 0, 0, 0.7), None),
        LineKind::Road => (rgb(80, 78, 78), Some((1.0, rgb(0, 0, 0)))),
        LineKind::Motorway => (MOTORWAY_REF, None),
    }
}

// ---------------------------------------------------------------- drawing

/// A label to place at paint time.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    /// Position in world pixels at the raster zoom of the tile.
    pub x: f64,
    pub y: f64,
    /// Upper-cased, as the style's `text-transform`.
    pub text: String,
    /// Logical pixels.
    pub size: f32,
    pub halo: f32,
    /// Placement order: lower first (the style's later layers win).
    pub priority: u32,
    /// Town and city dots below style zoom 9.
    pub dot: bool,
    /// `text-anchor: left` (the text starts at the point) or centred.
    pub left: bool,
    /// `text-offset`, in ems.
    pub offset: (f32, f32),
}

/// A drawn tile: the fills and lines, and the labels inside it.
pub struct Tile {
    pub image: Image,
    pub labels: Labels,
}

/// A raster tile's labels: place points in it, and the named lines of its
/// vector tile that pass through it (laid out on the UI thread, where the
/// fonts are: [`anchors`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Labels {
    pub points: Vec<Label>,
    pub lines: Vec<LineText>,
}

/// Which `symbol-placement: line` layer a line label belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    /// `highway_name_motorway`: the `ref`, upright, at the line's anchors.
    Motorway,
    /// `highway_name_other`: the name along the road.
    Road,
    /// `water_name`: a lake's name along its centre line.
    Water,
}

impl LineKind {
    /// `text-size`.
    pub fn size(self) -> f32 {
        match self {
            LineKind::Water => 12.0,
            _ => 10.0,
        }
    }
    /// `symbol-spacing`.
    pub fn spacing(self) -> f32 {
        match self {
            LineKind::Water => 500.0,
            _ => 350.0,
        }
    }
    /// `text-max-angle` (30° for road names, else the default 45°), in
    /// radians.
    pub fn max_angle(self) -> f32 {
        match self {
            LineKind::Road => 30f32.to_radians(),
            _ => 45f32.to_radians(),
        }
    }
    /// Placement order: the style's symbol layers from the top, after the
    /// place labels (priorities below 10 000).
    pub fn priority(self) -> u32 {
        match self {
            LineKind::Motorway => 20_000,
            LineKind::Road => 30_000,
            LineKind::Water => 40_000,
        }
    }
}

/// A named line of a vector tile, clipped to the tile (MapLibre's
/// `clipLine`), in pixels from the vector tile's top-left corner at the
/// raster zoom (the tile is 512 of them wide).
#[derive(Clone, Debug, PartialEq)]
pub struct LineText {
    pub line: Vec<Point>,
    pub text: String,
    pub kind: LineKind,
    /// The line enters from outside the tile (its first point is on the
    /// edge): MapLibre then starts the anchors half a spacing in.
    pub continued: bool,
}

struct Pen<'t> {
    t: Target<'t>,
    s: Scratch,
    /// tile units → device pixels
    k: f32,
    ox: f32,
    oy: f32,
    scale: f32,
    lines: Vec<Vec<Point>>,
    strokes: Vec<Vec<Point>>,
}

impl Pen<'_> {
    fn device(&self, parts: Vec<Vec<Point>>) -> Vec<Vec<Point>> {
        parts
            .into_iter()
            .map(|p| {
                p.into_iter()
                    .map(|q| Point::new(q.x * self.k - self.ox, q.y * self.k - self.oy))
                    .collect()
            })
            .collect()
    }

    fn fill(&mut self, f: &Feature, color: Color) {
        let polys = self.device(f.parts());
        self.t.fill_polys(&polys, &Paint::Solid(color), &mut self.s);
    }

    /// A polygon's rings as closed one-device-pixel lines.
    fn outline(&mut self, f: &Feature, color: Color) {
        let rings = self.device(f.parts());
        self.strokes.clear();
        stroke_polylines(&rings, 1.0, true, LineCap::Butt, &mut self.strokes);
        self.t
            .fill_polys(&self.strokes, &Paint::Solid(color), &mut self.s);
    }

    /// A line `width` logical pixels wide; `dash` in multiples of the width.
    fn line(
        &mut self,
        f: &Feature,
        color: Color,
        width: f32,
        cap: LineCap,
        dash: Option<(f32, f32)>,
    ) {
        if width <= 0.0 || color.a == 0 {
            return;
        }
        let w = width * self.scale;
        let mut lines = self.device(f.parts());
        if let Some((on, off)) = dash {
            lines = dashes(&lines, on * w, off * w);
        }
        self.lines = lines;
        self.strokes.clear();
        stroke_polylines(&self.lines, w.max(0.5), false, cap, &mut self.strokes);
        // Hairlines fade instead of thinning below half a pixel.
        let color = if w < 0.5 {
            Color {
                a: (f32::from(color.a) * w / 0.5) as u8,
                ..color
            }
        } else {
            color
        };
        self.t
            .fill_polys(&self.strokes, &Paint::Solid(color), &mut self.s);
    }
}

/// Splits polylines into dashes `on` long with `off` gaps (device pixels).
pub fn dashes(lines: &[Vec<Point>], on: f32, off: f32) -> Vec<Vec<Point>> {
    let mut out = Vec::new();
    if on <= 0.0 {
        return out;
    }
    for line in lines {
        let (mut drawing, mut left) = (true, on);
        let mut cur = vec![];
        for w in line.windows(2) {
            let (mut a, b) = (w[0], w[1]);
            let mut seg = ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt();
            if drawing && cur.is_empty() {
                cur.push(a);
            }
            while seg > left {
                let t = left / seg;
                let m = Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
                if drawing {
                    cur.push(m);
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.push(m);
                }
                seg -= left;
                a = m;
                drawing = !drawing;
                left = if drawing { on } else { off };
            }
            left -= seg;
            if drawing {
                cur.push(b);
            } else {
                cur.clear();
            }
        }
        if drawing && cur.len() > 1 {
            out.push(cur);
        }
    }
    out
}

/// Draws raster tile `(z, x, y)` from its parent vector tile `pbf`
/// ([`parent`]), `256 · scale` pixels square.
pub fn render(pbf: &[u8], z: u8, x: u32, y: u32, scale: f32) -> Option<Tile> {
    let raw = unwrap(pbf)?;
    let source = layers(&raw);
    // VersaTiles' Shortbread tiles are drawn as the same style, through
    // OpenMapTiles' layer and tag names.
    let transcoded: Vec<u8>;
    let layers = if is_shortbread(&source) {
        transcoded = shortbread(&source);
        self::layers(&transcoded)
    } else {
        source
    };
    if layers.is_empty() {
        return None;
    }
    let zs = f32::from(z.saturating_sub(1));
    let (_, (qx, qy)) = parent(z, x, y);
    let size = (256.0 * scale).round() as i32;
    let mut px = vec![0u32; (size * size) as usize];
    let mut labels = Vec::new();
    let mut lines = Vec::new();
    {
        let mut pen = Pen {
            t: Target::new(&mut px, size, size, size as usize),
            s: Scratch::default(),
            k: 0.0,
            ox: qx as f32 * size as f32,
            oy: qy as f32 * size as f32,
            scale,
            lines: Vec::new(),
            strokes: Vec::new(),
        };
        let (r, g, b) = BACKGROUND;
        pen.t.clear(rgb(r, g, b));
        // A transcoded tile may hold a layer name more than once.
        let layer = |name: &'static str| layers.iter().filter(move |l| l.name == name);
        let poly = |f: &Feature| f.kind == 3;
        let line = |f: &Feature| f.kind == 2;
        let each = |pen: &mut Pen, name: &'static str, draw: &mut dyn FnMut(&mut Pen, &Feature)| {
            for l in layer(name) {
                pen.k = 2.0 * size as f32 / l.extent;
                for f in l.features() {
                    draw(pen, &f);
                }
            }
        };
        let water = rgb(27, 27, 29);
        each(&mut pen, "water", &mut |p, f| {
            if poly(f) && !f.is("brunnel", "tunnel") {
                p.fill(f, water);
            }
        });
        each(&mut pen, "landcover", &mut |p, f| {
            if !poly(f) {
                return;
            }
            if zs < 8.0 && f.is("subclass", "ice_shelf") {
                p.fill(f, rgba(12, 12, 12, 0.7));
            } else if zs < 8.0 && f.is("subclass", "glacier") {
                p.fill(f, rgba(5, 5, 5, interp(zs, 1.0, &[(0.0, 1.0), (8.0, 0.5)])));
            }
        });
        each(&mut pen, "landuse", &mut |p, f| {
            if poly(f) && zs < 9.0 && f.is("class", "residential") {
                p.fill(f, rgba(13, 12, 12, 0.4));
            }
        });
        each(&mut pen, "landcover", &mut |p, f| {
            if poly(f) && zs >= 10.0 && f.is("class", "wood") {
                let a = interp(zs, 0.3, &[(8.0, 0.0), (10.0, 0.8), (13.0, 0.4)]);
                p.fill(f, rgba(32, 32, 32, a));
            }
        });
        each(&mut pen, "landuse", &mut |p, f| {
            if poly(f) && f.is("class", "park") {
                p.fill(f, rgb(32, 32, 32));
            }
        });
        each(&mut pen, "waterway", &mut |p, f| {
            if line(f) {
                p.line(f, water, 1.0, LineCap::Butt, None);
            }
        });
        each(&mut pen, "building", &mut |p, f| {
            if zs >= 12.0 && poly(f) {
                p.fill(f, rgb(10, 10, 10));
                // `fill-outline-color`: one device pixel.
                p.outline(f, water);
            }
        });
        each(&mut pen, "aeroway", &mut |p, f| {
            if zs >= 12.0 && line(f) && f.is("class", "taxiway") {
                p.line(
                    f,
                    rgb(0x18, 0x18, 0x18),
                    interp(zs, 1.55, &[(13.0, 1.8), (20.0, 20.0)]),
                    LineCap::Round,
                    None,
                );
            }
        });
        each(&mut pen, "aeroway", &mut |p, f| {
            if zs >= 11.0 && line(f) && f.is("class", "runway") {
                p.line(
                    f,
                    rgba(60, 60, 60, 0.8),
                    interp(zs, 1.5, &[(11.0, 5.0), (17.0, 55.0)]),
                    LineCap::Round,
                    None,
                );
            }
        });
        each(&mut pen, "aeroway", &mut |p, f| {
            let class = f.get("class").and_then(Val::str);
            if zs >= 4.0 && poly(f) && matches!(class, Some("runway" | "taxiway")) {
                p.fill(f, rgb(0, 0, 0));
            }
        });
        each(&mut pen, "aeroway", &mut |p, f| {
            if zs >= 11.0 && line(f) && f.is("class", "runway") {
                p.line(
                    f,
                    rgb(0, 0, 0),
                    interp(zs, 1.5, &[(11.0, 4.0), (17.0, 50.0)]),
                    LineCap::Round,
                    None,
                );
            }
        });
        let class = |f: &Feature| f.get("class").and_then(Val::str).map(str::to_owned);
        let major = |c: &str| matches!(c, "primary" | "secondary" | "tertiary" | "trunk");
        // Piers in the background colour, over water.
        each(&mut pen, "transportation", &mut |p, f| {
            if !f.is("class", "pier") {
                return;
            }
            if poly(f) {
                p.fill(f, rgb(12, 12, 12));
            } else if line(f) {
                let w = interp(zs, 1.2, &[(15.0, 1.0), (17.0, 4.0)]);
                p.line(f, rgb(12, 12, 12), w, LineCap::Round, None);
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if !line(f) {
                return;
            }
            match class(f).as_deref() {
                Some("path") => p.line(
                    f,
                    rgba(27, 27, 29, 0.9),
                    interp(zs, 1.2, &[(13.0, 1.0), (20.0, 10.0)]),
                    LineCap::Round,
                    Some((1.5, 1.5)),
                ),
                Some("minor" | "service" | "track") if zs >= 8.0 => p.line(
                    f,
                    rgba(24, 24, 24, 0.9),
                    interp(zs, 1.55, &[(13.0, 1.8), (20.0, 20.0)]),
                    LineCap::Round,
                    None,
                ),
                _ => {}
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if line(f) && zs >= 11.0 && class(f).is_some_and(|c| major(&c)) {
                p.line(
                    f,
                    rgba(60, 60, 60, 0.8),
                    interp(zs, 1.3, &[(10.0, 3.0), (20.0, 23.0)]),
                    LineCap::Butt,
                    None,
                );
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if line(f) && zs >= 11.0 && class(f).is_some_and(|c| major(&c)) {
                p.line(
                    f,
                    rgb(grey(7.0), grey(7.0), grey(7.0)),
                    interp(zs, 1.3, &[(10.0, 2.0), (20.0, 20.0)]),
                    LineCap::Round,
                    None,
                );
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if line(f) && (6.0..11.0).contains(&zs) && class(f).is_some_and(|c| major(&c)) {
                p.line(
                    f,
                    rgb(42, 42, 42),
                    interp(zs, 1.0, &[(6.0, 0.0), (8.0, 2.0)]),
                    LineCap::Round,
                    None,
                );
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if line(f) && zs >= 6.0 && f.is("class", "motorway") {
                let w = interp(zs, 1.4, &[(5.8, 0.0), (6.0, 3.0), (20.0, 40.0)]);
                p.line(f, rgba(60, 60, 60, 0.8), w, LineCap::Butt, None);
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if line(f) && f.is("class", "motorway") {
                let w = interp(zs, 1.4, &[(4.0, 2.0), (6.0, 1.3), (20.0, 30.0)]);
                if zs >= 6.0 {
                    p.line(f, rgb(0, 0, 0), w, LineCap::Round, None);
                } else {
                    p.line(f, rgb(24, 24, 24), w, LineCap::Round, None);
                }
            }
        });
        // Railways from style zoom 13 (`railway`, `railway_dashline`);
        // transit and service tracks start at 16, past the map's zooms.
        let main_rail =
            |f: &Feature| line(f) && f.is("class", "rail") && f.get("service").is_none();
        each(&mut pen, "transportation", &mut |p, f| {
            if zs >= 13.0 && main_rail(f) {
                let w = interp(zs, 1.3, &[(16.0, 3.0), (20.0, 7.0)]);
                p.line(f, rgb(35, 35, 35), w, LineCap::Butt, None);
            }
        });
        each(&mut pen, "transportation", &mut |p, f| {
            if zs >= 13.0 && main_rail(f) {
                let w = interp(zs, 1.3, &[(16.0, 2.0), (20.0, 6.0)]);
                p.line(f, rgb(12, 12, 12), w, LineCap::Butt, Some((3.0, 3.0)));
            }
        });
        each(&mut pen, "boundary", &mut |p, f| {
            if line(f) && f.num("admin_level") == Some(4.0) {
                let w = interp(zs, 1.3, &[(3.0, 1.0), (22.0, 15.0)]);
                p.line(
                    f,
                    rgb(grey(21.0), grey(21.0), grey(21.0)),
                    w,
                    LineCap::Round,
                    Some((2.0, 2.0)),
                );
            }
        });
        each(&mut pen, "boundary", &mut |p, f| {
            let disputed = zs < 5.0 && f.get("claimed_by").is_some();
            if line(f) && f.num("admin_level") == Some(2.0) && !disputed {
                let w = interp(zs, 1.1, &[(3.0, 1.0), (22.0, 20.0)]);
                p.line(
                    f,
                    rgb(grey(23.0), grey(23.0), grey(23.0)),
                    w,
                    LineCap::Round,
                    None,
                );
            }
        });
        // Line labels: the vector tile's named lines that cross this
        // quadrant, whole (anchors are measured from the line's start).
        let quadrant = [
            qx as f32 * 256.0,
            qy as f32 * 256.0,
            qx as f32 * 256.0 + 256.0,
            qy as f32 * 256.0 + 256.0,
        ];
        for (l, kinds) in layer("transportation_name")
            .map(|l| (l, true))
            .chain(layer("water_name").map(|l| (l, false)))
        {
            let k = 512.0 / l.extent;
            for f in l.features().filter(|f| line(f)) {
                let Some((kind, text)) = line_text(&f, kinds) else {
                    continue;
                };
                for part in f.parts() {
                    let part: Vec<Point> =
                        part.iter().map(|p| Point::new(p.x * k, p.y * k)).collect();
                    for clipped in clip_line(&part, 512.0) {
                        if clipped.len() < 2 || !crosses(&clipped, quadrant) {
                            continue;
                        }
                        let first = clipped[0];
                        let continued = first.x == 0.0
                            || first.x == 512.0
                            || first.y == 0.0
                            || first.y == 512.0;
                        lines.push(LineText {
                            line: clipped,
                            text: text.clone(),
                            kind,
                            continued,
                        });
                    }
                }
            }
        }
        // Labels: places whose point lies in this quadrant (the tile's
        // buffer repeats its neighbours' points; they label themselves).
        for l in layer("place") {
            let k = 2.0 * 256.0 / f64::from(l.extent);
            let (wx0, wy0) = (f64::from(x) * 256.0, f64::from(y) * 256.0);
            for f in l.features() {
                let Some(pt) = f.parts().first().and_then(|p| p.first().copied()) else {
                    continue;
                };
                let (lx, ly) = (
                    f64::from(pt.x) * k - f64::from(qx) * 256.0,
                    f64::from(pt.y) * k - f64::from(qy) * 256.0,
                );
                if f.kind != 1 || !(0.0..256.0).contains(&lx) || !(0.0..256.0).contains(&ly) {
                    continue;
                }
                if let Some(mut label) = place_label(&f, zs) {
                    label.x = wx0 + lx;
                    label.y = wy0 + ly;
                    labels.push(label);
                }
            }
        }
    }
    Some(Tile {
        image: Image::from_premul(size as u32, size as u32, px),
        labels: Labels {
            points: labels,
            lines,
        },
    })
}

/// The text a `transportation_name` (`roads`) or `water_name` line
/// shows, and its layer.
fn line_text(f: &Feature, roads: bool) -> Option<(LineKind, String)> {
    let s = |k: &str| f.get(k).and_then(Val::str).filter(|s| !s.is_empty());
    let name = || -> Option<String> {
        let latin = s("name:latin");
        match (latin, s("name:nonlatin")) {
            (Some(l), Some(n)) if roads => Some(format!("{l} {n}")),
            // Lakes show the latin name over the other script; only the
            // latin line is drawn.
            (Some(l), Some(_)) => Some(l.to_owned()),
            _ => s("name_en").or_else(|| s("name")).map(str::to_owned),
        }
    };
    if !roads {
        return Some((LineKind::Water, name()?));
    }
    if f.is("class", "motorway") {
        let r = match f.get("ref")? {
            Val::Str(s) => s.to_string(),
            Val::Num(n) => format!("{n}"),
            Val::Bool(b) => b.to_string(),
        };
        return (!r.is_empty()).then_some((LineKind::Motorway, r));
    }
    Some((LineKind::Road, name()?.to_uppercase()))
}

/// Whether a line's bounding box meets the box `[x0, y0, x1, y1]`.
fn crosses(line: &[Point], b: [f32; 4]) -> bool {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in line {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    x0 <= b[2] && b[0] <= x1 && y0 <= b[3] && b[1] <= y1
}

// ---------------------------------------------------------------- Shortbread

/// Shortbread's layers that OpenMapTiles lacks.
fn is_shortbread(layers: &[Layer]) -> bool {
    layers.iter().any(|l| {
        matches!(
            l.name,
            "streets" | "ocean" | "water_polygons" | "street_labels"
        )
    })
}

/// An output layer's tag value.
#[derive(Clone, Debug, PartialEq)]
enum Out {
    Str(String),
    Num(f64),
}

/// One OpenMapTiles-named layer being written.
struct OutLayer {
    name: &'static str,
    extent: u32,
    keys: Vec<&'static str>,
    values: Vec<Out>,
    features: Vec<Vec<u8>>,
}

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn field_bytes(field: u32, b: &[u8], out: &mut Vec<u8>) {
    varint(u64::from(field << 3 | 2), out);
    varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

fn field_packed(field: u32, v: &[u32], out: &mut Vec<u8>) {
    let mut b = Vec::with_capacity(v.len() * 2);
    for &x in v {
        varint(u64::from(x), &mut b);
    }
    field_bytes(field, &b, out);
}

impl OutLayer {
    fn add(&mut self, kind: u32, geometry: &[u32], tags: &[(&'static str, Out)]) {
        let mut ix = Vec::with_capacity(tags.len() * 2);
        for (k, v) in tags {
            let ki = self.keys.iter().position(|x| x == k).unwrap_or_else(|| {
                self.keys.push(*k);
                self.keys.len() - 1
            });
            let vi = self.values.iter().position(|x| x == v).unwrap_or_else(|| {
                self.values.push(v.clone());
                self.values.len() - 1
            });
            ix.extend([ki as u32, vi as u32]);
        }
        let mut f = Vec::new();
        field_packed(2, &ix, &mut f);
        varint(3 << 3, &mut f);
        varint(u64::from(kind), &mut f);
        field_packed(4, geometry, &mut f);
        self.features.push(f);
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let mut l = Vec::new();
        varint(15 << 3, &mut l);
        varint(2, &mut l);
        field_bytes(1, self.name.as_bytes(), &mut l);
        for f in &self.features {
            field_bytes(2, f, &mut l);
        }
        for k in &self.keys {
            field_bytes(3, k.as_bytes(), &mut l);
        }
        for v in &self.values {
            let mut b = Vec::new();
            match v {
                Out::Str(s) => field_bytes(1, s.as_bytes(), &mut b),
                Out::Num(n) => {
                    varint(3 << 3 | 1, &mut b);
                    b.extend_from_slice(&n.to_bits().to_le_bytes());
                }
            }
            field_bytes(4, &b, &mut l);
        }
        varint(5 << 3, &mut l);
        varint(u64::from(self.extent), &mut l);
        field_bytes(3, &l, out);
    }
}

/// A Shortbread 1.1 tile (VersaTiles) re-encoded as the OpenMapTiles
/// layers and tags the dark style reads, geometry unchanged. One style then draws both servers'
/// tiles. Water names stay empty: Shortbread has no lake centre lines.
pub fn shortbread(source: &[Layer]) -> Vec<u8> {
    let mut out: Vec<OutLayer> = Vec::new();
    let s = |v: &str| Out::Str(v.to_owned());
    let n = Out::Num;
    for l in source {
        // Each source layer writes its own output layers, in source order.
        let first = out.len();
        let mut put = |name: &'static str, f: &Feature, tags: Vec<(&'static str, Out)>| {
            let i = match out[first..].iter().position(|o| o.name == name) {
                Some(i) => first + i,
                None => {
                    out.push(OutLayer {
                        name,
                        extent: l.extent as u32,
                        keys: Vec::new(),
                        values: Vec::new(),
                        features: Vec::new(),
                    });
                    out.len() - 1
                }
            };
            out[i].add(f.kind, &f.geometry, &tags);
        };
        for f in l.features() {
            let kind = f.get("kind").and_then(Val::str).unwrap_or("");
            let yes = |k: &str| f.get(k) == Some(&Val::Bool(true));
            let mut names = Vec::new();
            for (from, to) in [("name", "name"), ("name_en", "name_en")] {
                if let Some(v) = f.get(from).and_then(Val::str) {
                    names.push((to, s(v)));
                }
            }
            // OpenMapTiles' `name:latin` is the local name in Latin
            // script, which the style prefers.
            if let Some(v) = f.get("name").and_then(Val::str).filter(|v| latin(v)) {
                names.push(("name:latin", s(v)));
            }
            match l.name {
                "ocean" => put("water", &f, vec![("class", s("ocean"))]),
                "water_polygons" if kind == "glacier" => {
                    put(
                        "landcover",
                        &f,
                        vec![("class", s("ice")), ("subclass", s("glacier"))],
                    );
                }
                "water_polygons" => put("water", &f, vec![("class", s(kind))]),
                "water_lines" => {
                    let mut tags = vec![("class", s(kind))];
                    if yes("tunnel") {
                        tags.push(("brunnel", s("tunnel")));
                    }
                    put("waterway", &f, tags);
                }
                "land" => match kind {
                    "forest" => put("landcover", &f, vec![("class", s("wood"))]),
                    "park" | "residential" => put("landuse", &f, vec![("class", s(kind))]),
                    _ => {}
                },
                "buildings" => put("building", &f, Vec::new()),
                "pier_lines" | "pier_polygons" => {
                    put("transportation", &f, vec![("class", s("pier"))])
                }
                "streets" | "street_polygons" => {
                    let Some(class) = street_class(kind) else {
                        continue;
                    };
                    if matches!(class, "runway" | "taxiway") {
                        put("aeroway", &f, vec![("class", s(class))]);
                        continue;
                    }
                    let mut tags = vec![("class", s(class))];
                    if let Some(v) = f.get("service").and_then(Val::str) {
                        tags.push(("service", s(v)));
                    }
                    if yes("tunnel") {
                        tags.push(("brunnel", s("tunnel")));
                    } else if yes("bridge") {
                        tags.push(("brunnel", s("bridge")));
                    }
                    put("transportation", &f, tags);
                }
                "street_labels" => {
                    let Some(class) = street_class(kind) else {
                        continue;
                    };
                    let mut tags = vec![("class", s(class))];
                    // Several refs come one per line; the first is shown.
                    if let Some(r) = f
                        .get("ref")
                        .and_then(Val::str)
                        .and_then(|r| r.lines().next())
                    {
                        tags.push(("ref", s(r)));
                    }
                    tags.extend(names);
                    put("transportation_name", &f, tags);
                }
                "boundaries" => {
                    let Some(level) = f.num("admin_level") else {
                        continue;
                    };
                    let mut tags = vec![("admin_level", n(level))];
                    if yes("disputed") {
                        tags.push(("claimed_by", s("disputed")));
                    }
                    if yes("maritime") {
                        tags.push(("maritime", n(1.0)));
                    }
                    put("boundary", &f, tags);
                }
                "place_labels" => {
                    let class = match kind {
                        "capital" | "state_capital" | "city" => "city",
                        "town" | "village" | "hamlet" | "suburb" | "neighbourhood"
                        | "isolated_dwelling" => kind,
                        _ => continue,
                    };
                    // OpenMapTiles ranks cities from 1 (largest); Dark Matter
                    // only asks whether the rank is at most 3.
                    let pop = f.num("population").unwrap_or(0.0);
                    let rank = if pop >= 1_000_000.0 || kind == "capital" {
                        2.0
                    } else {
                        6.0
                    };
                    let mut tags = vec![("class", s(class)), ("rank", n(rank))];
                    tags.extend(names);
                    put("place", &f, tags);
                }
                "boundary_labels" => {
                    let level = f.num("admin_level").unwrap_or(0.0);
                    let (class, rank) = if level == 2.0 {
                        // `way_area` is in hectares; 10⁸ ha is a million km².
                        (
                            "country",
                            if f.num("way_area").unwrap_or(0.0) >= 1e8 {
                                1.0
                            } else {
                                3.0
                            },
                        )
                    } else if level == 4.0 {
                        ("state", 1.0)
                    } else {
                        continue;
                    };
                    let mut tags = vec![("class", s(class)), ("rank", n(rank))];
                    if class == "country" {
                        // Dark Matter styles countries with an ISO code;
                        // Shortbread's are all real countries.
                        tags.push(("iso_a2", s("--")));
                    }
                    tags.extend(names);
                    put("place", &f, tags);
                }
                _ => {}
            }
        }
    }
    let mut tile = Vec::new();
    for l in &out {
        l.encode(&mut tile);
    }
    tile
}

/// Whether a name is written in Latin script (with spaces, digits and
/// punctuation).
fn latin(name: &str) -> bool {
    name.chars()
        .all(|c| (c as u32) < 0x250 || (0x1e00..0x1f00).contains(&(c as u32)) || !c.is_alphabetic())
}

/// OpenMapTiles' `class` for a Shortbread street `kind` (links keep their
/// road's class), or `None` for what Dark Matter doesn't draw.
fn street_class(kind: &str) -> Option<&'static str> {
    Some(match kind.trim_end_matches("_link") {
        "motorway" => "motorway",
        "trunk" => "trunk",
        "primary" => "primary",
        "secondary" => "secondary",
        "tertiary" => "tertiary",
        "unclassified" | "residential" | "living_street" | "busway" | "bus_guideway" => "minor",
        "service" => "service",
        "track" => "track",
        "footway" | "steps" | "path" | "cycleway" | "pedestrian" | "bridleway" => "path",
        "rail" | "narrow_gauge" => "rail",
        "tram" | "light_rail" | "subway" | "monorail" | "funicular" => "transit",
        "runway" => "runway",
        "taxiway" => "taxiway",
        _ => return None,
    })
}

// ---------------------------------------------------------------- line labels

/// MapLibre's `clipLine` to the square `[0, e]²`: each segment is cut at
/// the edges in turn (left, top, right, bottom), and pieces that join up
/// stay one line. Cut points lie exactly on the edge.
pub fn clip_line(line: &[Point], e: f32) -> Vec<Vec<Point>> {
    let mut out: Vec<Vec<Point>> = Vec::new();
    for w in line.windows(2) {
        let (mut p0, mut p1) = (w[0], w[1]);
        let cut_x = |a: Point, b: Point, x: f32| {
            Point::new(x, a.y + (b.y - a.y) * ((x - a.x) / (b.x - a.x)))
        };
        let cut_y = |a: Point, b: Point, y: f32| {
            Point::new(a.x + (b.x - a.x) * ((y - a.y) / (b.y - a.y)), y)
        };
        if p0.x < 0.0 && p1.x < 0.0 {
            continue;
        } else if p0.x < 0.0 {
            p0 = cut_x(p0, p1, 0.0);
        } else if p1.x < 0.0 {
            p1 = cut_x(p0, p1, 0.0);
        }
        if p0.y < 0.0 && p1.y < 0.0 {
            continue;
        } else if p0.y < 0.0 {
            p0 = cut_y(p0, p1, 0.0);
        } else if p1.y < 0.0 {
            p1 = cut_y(p0, p1, 0.0);
        }
        if p0.x >= e && p1.x >= e {
            continue;
        } else if p0.x >= e {
            p0 = cut_x(p0, p1, e);
        } else if p1.x >= e {
            p1 = cut_x(p0, p1, e);
        }
        if p0.y >= e && p1.y >= e {
            continue;
        } else if p0.y >= e {
            p0 = cut_y(p0, p1, e);
        } else if p1.y >= e {
            p1 = cut_y(p0, p1, e);
        }
        match out.last_mut() {
            Some(l) if l.last() == Some(&p0) => l.push(p1),
            _ => out.push(vec![p0, p1]),
        }
    }
    out
}

fn dist(a: Point, b: Point) -> f32 {
    ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt()
}

/// `a.angleTo(b)` of `@mapbox/point-geometry`.
fn angle_to(a: Point, b: Point) -> f32 {
    (a.y - b.y).atan2(a.x - b.x)
}

/// A point on a line where a label is centred: its segment and its
/// distance from the line's start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub at: Point,
    pub segment: usize,
    pub distance: f32,
}

/// MapLibre's `getAnchors` for a label `length` pixels long in a tile
/// `extent` pixels wide (`glyph_size` is the text size): anchors every
/// `spacing`, widened so labels stay a quarter spacing apart, starting
/// half a spacing in on a continued line and else just past half the
/// label plus two ems; each inside the tile, with room for the label on
/// the line, and no sharper bend under it than `max_angle` within any
/// stretch of 0.6 ems. A line with none gets one try at its middle.
pub fn anchors(
    line: &[Point],
    spacing: f32,
    max_angle: f32,
    length: f32,
    glyph_size: f32,
    continued: bool,
    extent: f32,
) -> Vec<Anchor> {
    let window = 0.6 * glyph_size;
    let spacing = if spacing - length < spacing / 4.0 {
        length + spacing / 4.0
    } else {
        spacing
    };
    let offset = if continued {
        (spacing / 2.0) % spacing
    } else {
        (length / 2.0 + 2.0 * glyph_size) % spacing
    };
    resample(
        line, offset, spacing, window, max_angle, length, continued, false, extent,
    )
}

#[allow(clippy::too_many_arguments)]
fn resample(
    line: &[Point],
    offset: f32,
    spacing: f32,
    window: f32,
    max_angle: f32,
    length: f32,
    continued: bool,
    middle: bool,
    extent: f32,
) -> Vec<Anchor> {
    let half = length / 2.0;
    let total: f32 = line.windows(2).map(|w| dist(w[0], w[1])).sum();
    let mut distance = 0.0;
    let mut marked = offset - spacing;
    let mut out = Vec::new();
    for (i, w) in line.windows(2).enumerate() {
        let (a, b) = (w[0], w[1]);
        let seg = dist(a, b);
        while marked + spacing < distance + seg {
            marked += spacing;
            let t = (marked - distance) / seg;
            let at = Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            if at.x >= 0.0
                && at.x < extent
                && at.y >= 0.0
                && at.y < extent
                && marked - half >= 0.0
                && marked + half <= total
            {
                let anchor = Anchor {
                    at,
                    segment: i,
                    distance: marked,
                };
                if window == 0.0 || check_max_angle(line, &anchor, length, window, max_angle) {
                    out.push(anchor);
                }
            }
        }
        distance += seg;
    }
    if !middle && out.is_empty() && !continued {
        return resample(
            line,
            distance / 2.0,
            spacing,
            window,
            max_angle,
            length,
            continued,
            true,
            extent,
        );
    }
    out
}

/// MapLibre's `checkMaxAngle`: no stretch of `window` pixels of the line
/// under the label turns by more than `max_angle` in all.
pub fn check_max_angle(
    line: &[Point],
    anchor: &Anchor,
    length: f32,
    window: f32,
    max_angle: f32,
) -> bool {
    if length == 0.0 {
        return true;
    }
    let mut p = anchor.at;
    let mut index = anchor.segment as isize + 1;
    let mut along = 0.0;
    // Back to the first segment the label is on.
    while along > -length / 2.0 {
        index -= 1;
        if index < 0 {
            return false;
        }
        along -= dist(line[index as usize], p);
        p = line[index as usize];
    }
    let mut index = index as usize;
    along += dist(line[index], line[index + 1]);
    index += 1;
    let mut recent: std::collections::VecDeque<(f32, f32)> = std::collections::VecDeque::new();
    let mut total = 0.0;
    // Forward over the label's length, summing the turns.
    while along < length / 2.0 {
        let (prev, current) = (line[index - 1], line[index]);
        let Some(&next) = line.get(index + 1) else {
            return false;
        };
        let delta = angle_to(prev, current) - angle_to(current, next);
        let delta = ((delta + 3.0 * std::f32::consts::PI).rem_euclid(2.0 * std::f32::consts::PI)
            - std::f32::consts::PI)
            .abs();
        recent.push_back((along, delta));
        total += delta;
        while recent.front().is_some_and(|r| along - r.0 > window) {
            total -= recent.pop_front().map_or(0.0, |r| r.1);
        }
        if total > max_angle {
            return false;
        }
        index += 1;
        along += dist(current, next);
    }
    true
}

/// The point `offset` pixels along the line from `anchor` (backwards when
/// negative) and the direction of the segment it lies on (radians, y
/// down), or `None` past either end.
pub fn along(line: &[Point], anchor: &Anchor, offset: f32) -> Option<(Point, f32)> {
    let target = anchor.distance + offset;
    if target < 0.0 {
        return None;
    }
    let mut d = 0.0;
    for w in line.windows(2) {
        let seg = dist(w[0], w[1]);
        if d + seg >= target && seg > 0.0 {
            let t = (target - d) / seg;
            let (a, b) = (w[0], w[1]);
            return Some((
                Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t),
                (b.y - a.y).atan2(b.x - a.x),
            ));
        }
        d += seg;
    }
    None
}

/// The label a `place` feature gets at style zoom `zs`, as the style's
/// `place_*` layers (position filled in by the caller).
fn place_label(f: &Feature, zs: f32) -> Option<Label> {
    let class = f.get("class")?.str()?;
    let rank = f.num("rank").unwrap_or(99.0);
    let iso = f.get("iso_a2").is_some();
    // (priority, size, halo, max zoom); priority follows the style's
    // layer order from the top (placed first).
    let (priority, size, halo, maxz) = match class {
        "country" if rank <= 1.0 && iso => (
            0,
            interp(zs, 1.4, &[(0.0, 10.0), (3.0, 12.0), (4.0, 14.0)]),
            1.4,
            6.0,
        ),
        "country" if rank >= 2.0 && iso => {
            (1, interp(zs, 1.0, &[(0.0, 10.0), (6.0, 12.0)]), 1.4, 8.0)
        }
        "country" if !iso => (2, interp(zs, 1.0, &[(0.0, 9.0), (1.0, 11.0)]), 1.4, 8.0),
        "state" => (3, 10.0, 1.0, 12.0),
        "city" if rank <= 3.0 => (4, 14.0, 1.0, 12.0),
        "city" => (5, 10.0, 1.0, 14.0),
        "town" => (6, 10.0, 1.0, 15.0),
        "village" => (7, 10.0, 1.0, 14.0),
        "suburb" => (8, 10.0, 1.0, 15.0),
        "hamlet" | "isolated_dwelling" | "neighbourhood" => (9, 10.0, 1.0, 14.0),
        _ => return None,
    };
    if zs >= maxz {
        return None;
    }
    let name = f
        .get("name:latin")
        .or_else(|| f.get("name_en"))
        .or_else(|| f.get("name"))
        .and_then(Val::str)?;
    let dotted = matches!(class, "town" | "city");
    let offset = match class {
        "country" | "state" => (0.0, 0.0),
        "suburb" | "hamlet" | "isolated_dwelling" | "neighbourhood" => (0.5, 0.0),
        _ => (0.5, 0.2),
    };
    Some(Label {
        x: 0.0,
        y: 0.0,
        text: name.to_uppercase(),
        size,
        halo,
        priority: priority * 1000 + rank.clamp(0.0, 999.0) as u32,
        dot: dotted && zs < 9.0,
        left: (dotted && zs < 8.0) || class == "village",
        offset,
    })
}

/// A label's text origin (top left) and collision box in screen pixels,
/// for its point at `(px, py)` and a laid-out text `w` × `h` pixels
/// (MapLibre's 2-pixel `text-padding`).
pub fn label_box(l: &Label, px: f32, py: f32, w: f32, h: f32) -> (Point, [f32; 4]) {
    let (ox, oy) = (l.offset.0 * l.size, l.offset.1 * l.size);
    let x = if l.left { px + ox } else { px + ox - w / 2.0 };
    let y = py + oy - h / 2.0;
    let pad = 2.0;
    let mut b = [x - pad, y - pad, x + w + pad, y + h + pad];
    if l.dot {
        b[0] = b[0].min(px - DOT - pad);
    }
    (Point::new(x, y), b)
}

/// The town dot's radius (`circle-11` at `icon-size` 0.4).
pub const DOT: f32 = 2.2;

/// Greedy placement in screen space, as MapLibre's collision index does:
/// labels in priority order, each kept only if all its boxes are free (a
/// label along a line has one per glyph). `items` gives each label's
/// screen boxes; returns the indices kept. Kept labels never overlap, and
/// a label is dropped only for one placed before it.
pub fn place(order: &[usize], items: &[Vec<[f32; 4]>]) -> Vec<usize> {
    let mut taken: Vec<[f32; 4]> = Vec::new();
    let mut kept = Vec::new();
    let apart =
        |b: &[f32; 4], t: &[f32; 4]| b[2] <= t[0] || t[2] <= b[0] || b[3] <= t[1] || t[3] <= b[1];
    for &i in order {
        let boxes = &items[i];
        if boxes.iter().all(|b| taken.iter().all(|t| apart(b, t))) {
            taken.extend_from_slice(boxes);
            kept.push(i);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes a minimal MVT: one layer with the given features
    /// (`(kind, tags, geometry)`), keys and string values.
    fn mvt(
        name: &str,
        keys: &[&str],
        values: &[&str],
        features: &[(u32, Vec<u32>, Vec<u32>)],
    ) -> Vec<u8> {
        fn varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let b = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn bytes(field: u32, b: &[u8], out: &mut Vec<u8>) {
            varint(u64::from(field << 3 | 2), out);
            varint(b.len() as u64, out);
            out.extend_from_slice(b);
        }
        fn packed(field: u32, v: &[u32], out: &mut Vec<u8>) {
            let mut b = Vec::new();
            for &x in v {
                varint(u64::from(x), &mut b);
            }
            bytes(field, &b, out);
        }
        let mut layer = Vec::new();
        varint(15 << 3, &mut layer);
        varint(2, &mut layer);
        bytes(1, name.as_bytes(), &mut layer);
        for (kind, tags, geom) in features {
            let mut f = Vec::new();
            packed(2, tags, &mut f);
            varint(3 << 3, &mut f);
            varint(u64::from(*kind), &mut f);
            packed(4, geom, &mut f);
            bytes(2, &f, &mut layer);
        }
        for k in keys {
            bytes(3, k.as_bytes(), &mut layer);
        }
        for v in values {
            let mut val = Vec::new();
            bytes(1, v.as_bytes(), &mut val);
            bytes(4, &val, &mut layer);
        }
        varint(5 << 3, &mut layer);
        varint(4096, &mut layer);
        let mut tile = Vec::new();
        bytes(3, &layer, &mut tile);
        tile
    }

    fn zz(v: i32) -> u32 {
        ((v << 1) ^ (v >> 31)) as u32
    }

    #[test]
    fn geometry_commands_decode() {
        // A square ring: MoveTo(100,100) LineTo(+200,0)(0,+200)(-200,0) Close.
        let geom = vec![
            9,
            zz(100),
            zz(100),
            26,
            zz(200),
            0,
            0,
            zz(200),
            zz(-200),
            0,
            15,
        ];
        let tile = mvt("water", &["class"], &["lake"], &[(3, vec![0, 0], geom)]);
        let ls = layers(&tile);
        assert_eq!(ls.len(), 1);
        assert_eq!(ls[0].name, "water");
        let f = ls[0].features().next().unwrap();
        assert_eq!(f.kind, 3);
        assert!(f.is("class", "lake"));
        assert_eq!(
            f.parts(),
            vec![vec![
                Point::new(100.0, 100.0),
                Point::new(300.0, 100.0),
                Point::new(300.0, 300.0),
                Point::new(100.0, 300.0)
            ]]
        );
    }

    #[test]
    fn a_water_square_is_drawn_in_its_quadrant() {
        // Covers the top-left quadrant's centre (tile units 512..1536).
        let geom = vec![
            9,
            zz(512),
            zz(512),
            26,
            zz(1024),
            0,
            0,
            zz(1024),
            zz(-1024),
            0,
            15,
        ];
        let tile = mvt("water", &[], &[], &[(3, vec![], geom)]);
        // Raster tile (5, 0, 0) is the top-left quadrant of vector tile (4, 0, 0).
        let t = render(&tile, 5, 0, 0, 1.0).unwrap();
        let px = |x: usize, y: usize| t.image.pixels()[y * 256 + x] & 0xffffff;
        assert_eq!(px(128, 128), 0x1b1b1d, "water");
        assert_eq!(px(10, 10), 0x0c0c0c, "background");
        // The bottom-right quadrant sees none of it.
        let t = render(&tile, 5, 1, 1, 1.0).unwrap();
        assert!(t.image.pixels().iter().all(|p| p & 0xffffff == 0x0c0c0c));
    }

    #[test]
    fn places_become_labels_in_their_quadrant_only() {
        let keys = ["class", "name", "rank"];
        let values = ["city", "Philadelphia"];
        // Point at tile units (1000, 1000): quadrant (0, 0) of the parent.
        let tile = mvt(
            "place",
            &keys,
            &values,
            &[(1, vec![0, 0, 1, 1], vec![9, zz(1000), zz(1000)])],
        );
        let t = render(&tile, 8, 66, 98, 1.0).unwrap();
        assert_eq!(t.labels.points.len(), 1);
        let l = &t.labels.points[0];
        assert_eq!(l.text, "PHILADELPHIA");
        assert_eq!((l.x, l.y), (66.0 * 256.0 + 125.0, 98.0 * 256.0 + 125.0));
        assert!(
            l.dot && l.left,
            "below style zoom 8 a city is a dot with text on its right"
        );
        assert!(
            render(&tile, 8, 67, 98, 1.0)
                .unwrap()
                .labels
                .points
                .is_empty()
        );
    }

    #[test]
    fn zoom_functions_follow_the_style() {
        // Linear.
        assert_eq!(interp(7.0, 1.0, &[(6.0, 0.0), (8.0, 2.0)]), 1.0);
        // Clamped at both ends.
        assert_eq!(interp(3.0, 1.0, &[(6.0, 0.0), (8.0, 2.0)]), 0.0);
        assert_eq!(interp(12.0, 1.0, &[(6.0, 0.0), (8.0, 2.0)]), 2.0);
        // Exponential: (b^(z-z0) - 1) / (b^(z1-z0) - 1).
        let v = interp(11.0, 1.3, &[(10.0, 3.0), (20.0, 23.0)]);
        let t = (1.3f32 - 1.0) / (1.3f32.powi(10) - 1.0);
        assert!((v - (3.0 + 20.0 * t)).abs() < 1e-4);
    }

    #[test]
    fn dashes_alternate() {
        let line = vec![vec![Point::new(0.0, 0.0), Point::new(10.0, 0.0)]];
        let d = dashes(&line, 2.0, 2.0);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], vec![Point::new(0.0, 0.0), Point::new(2.0, 0.0)]);
        assert_eq!(d[1], vec![Point::new(4.0, 0.0), Point::new(6.0, 0.0)]);
        assert_eq!(d[2], vec![Point::new(8.0, 0.0), Point::new(10.0, 0.0)]);
    }

    #[test]
    fn label_boxes_follow_anchor_and_offset() {
        let mut l = Label {
            x: 0.0,
            y: 0.0,
            text: "A".into(),
            size: 10.0,
            halo: 1.0,
            priority: 0,
            dot: false,
            left: false,
            offset: (0.0, 0.0),
        };
        // Centred on the point.
        let (o, b) = label_box(&l, 100.0, 50.0, 40.0, 12.0);
        assert_eq!((o.x, o.y), (80.0, 44.0));
        assert_eq!(b, [78.0, 42.0, 122.0, 58.0]);
        // Left anchor, offset half an em right and 0.2 em down, with a dot.
        l.left = true;
        l.dot = true;
        l.offset = (0.5, 0.2);
        let (o, b) = label_box(&l, 100.0, 50.0, 40.0, 12.0);
        assert_eq!((o.x, o.y), (105.0, 46.0));
        assert_eq!(b[0], 100.0 - DOT - 2.0);
    }

    #[test]
    fn placement_keeps_the_first_of_overlapping_labels() {
        let boxes = [
            [0.0, 0.0, 10.0, 10.0],
            [5.0, 5.0, 15.0, 15.0],
            [20.0, 0.0, 30.0, 10.0],
        ];
        let boxes: Vec<Vec<[f32; 4]>> = boxes.iter().map(|b| vec![*b]).collect();
        assert_eq!(place(&[0, 1, 2], &boxes), vec![0, 2]);
        assert_eq!(place(&[1, 0, 2], &boxes), vec![1, 2]);
        // A label of two glyph boxes: one glyph on a kept label drops it.
        let mut items = boxes.clone();
        items.push(vec![[40.0, 0.0, 50.0, 10.0], [8.0, 8.0, 12.0, 12.0]]);
        assert_eq!(place(&[0, 3], &items), vec![0]);
        assert_eq!(place(&[3, 0, 2], &items), vec![3, 2]);
    }

    fn pts(v: &[(f32, f32)]) -> Vec<Point> {
        v.iter().map(|&(x, y)| Point::new(x, y)).collect()
    }

    #[test]
    fn lines_are_clipped_to_the_tile_as_maplibre_does() {
        // Across the whole tile: cut exactly on both edges.
        assert_eq!(
            clip_line(&pts(&[(-10.0, 100.0), (600.0, 100.0)]), 512.0),
            vec![pts(&[(0.0, 100.0), (512.0, 100.0)])]
        );
        // Out and back in: two pieces; inside points stay one line.
        let l = pts(&[
            (10.0, 10.0),
            (100.0, 10.0),
            (100.0, -50.0),
            (200.0, -50.0),
            (200.0, 20.0),
            (300.0, 20.0),
        ]);
        assert_eq!(
            clip_line(&l, 512.0),
            vec![
                pts(&[(10.0, 10.0), (100.0, 10.0), (100.0, 0.0)]),
                pts(&[(200.0, 0.0), (200.0, 20.0), (300.0, 20.0)])
            ]
        );
        assert!(clip_line(&pts(&[(-5.0, 1.0), (-1.0, 9.0)]), 512.0).is_empty());
    }

    #[test]
    fn anchors_follow_maplibres_spacing_offset_and_fit() {
        let road = LineKind::Road;
        // Not continued: the first anchor half the label plus two ems in
        // (25 + 20 px), then every 350 px while the label fits.
        let line = pts(&[(10.0, 100.0), (510.0, 100.0)]);
        let a = anchors(&line, 350.0, road.max_angle(), 50.0, 10.0, false, 512.0);
        assert_eq!(
            a.iter().map(|a| a.at.x).collect::<Vec<_>>(),
            vec![55.0, 405.0]
        );
        // Continued from the tile edge: half a spacing in.
        let line = pts(&[(0.0, 100.0), (500.0, 100.0)]);
        let a = anchors(&line, 350.0, road.max_angle(), 50.0, 10.0, true, 512.0);
        assert_eq!(a.iter().map(|a| a.at.x).collect::<Vec<_>>(), vec![175.0]);
        // A label longer than three quarters of the spacing widens it:
        // edges stay a quarter spacing (87.5 px) apart.
        let line = pts(&[(0.0, 100.0), (2000.0, 100.0)]);
        let a = anchors(&line, 350.0, road.max_angle(), 300.0, 10.0, false, 4000.0);
        assert!(
            a.windows(2)
                .all(|w| (w[1].distance - w[0].distance - 387.5).abs() < 1e-3)
        );
        // Only anchors inside the tile, and only where the label fits.
        let a = anchors(&line, 350.0, road.max_angle(), 300.0, 10.0, false, 512.0);
        assert!(a.iter().all(|a| a.at.x < 512.0) && !a.is_empty());
        let short = pts(&[(100.0, 100.0), (140.0, 100.0)]);
        assert!(anchors(&short, 350.0, road.max_angle(), 50.0, 10.0, false, 512.0).is_empty());
    }

    #[test]
    fn a_sharp_bend_under_the_label_has_no_anchor() {
        // A right angle at (200, 100).
        let line = pts(&[(100.0, 100.0), (200.0, 100.0), (200.0, 200.0)]);
        // Short enough to sit before the corner.
        let a = anchors(
            &line,
            350.0,
            LineKind::Road.max_angle(),
            60.0,
            10.0,
            false,
            512.0,
        );
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].at, Point::new(150.0, 100.0));
        // Too long: every place for it, and the middle, crosses the corner.
        assert!(
            anchors(
                &line,
                350.0,
                LineKind::Road.max_angle(),
                150.0,
                10.0,
                false,
                512.0
            )
            .is_empty()
        );
        assert!(
            anchors(
                &line,
                500.0,
                LineKind::Water.max_angle(),
                150.0,
                12.0,
                false,
                512.0
            )
            .is_empty()
        );
        // Gentle turns of 10°, 100 px apart, pass a 30° limit.
        let mut l = vec![Point::new(0.0, 0.0)];
        let mut a = 0f32;
        for _ in 0..5 {
            let p = *l.last().unwrap();
            l.push(Point::new(p.x + 100.0 * a.cos(), p.y + 100.0 * a.sin()));
            a += 10f32.to_radians();
        }
        let anchor = Anchor {
            at: l[2],
            segment: 2,
            distance: 200.0,
        };
        assert!(check_max_angle(
            &l,
            &anchor,
            250.0,
            6.0,
            LineKind::Road.max_angle()
        ));
        assert!(
            !check_max_angle(&l, &anchor, 250.0, 300.0, 15f32.to_radians()),
            "summed over a wide window"
        );
    }

    #[test]
    fn points_along_the_line_from_an_anchor() {
        let line = pts(&[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)]);
        let a = Anchor {
            at: Point::new(50.0, 0.0),
            segment: 0,
            distance: 50.0,
        };
        assert_eq!(along(&line, &a, 20.0), Some((Point::new(70.0, 0.0), 0.0)));
        assert_eq!(along(&line, &a, -50.0), Some((Point::new(0.0, 0.0), 0.0)));
        let (p, angle) = along(&line, &a, 100.0).unwrap();
        assert_eq!(p, Point::new(100.0, 50.0));
        assert!((angle - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert_eq!(along(&line, &a, -51.0), None);
        assert_eq!(along(&line, &a, 151.0), None);
    }

    /// A Shortbread tile of a few layers (an MVT is its layers one after
    /// another).
    fn shortbread_tile() -> Vec<u8> {
        let square =
            |x: i32, y: i32, w: i32| vec![9, zz(x), zz(y), 26, zz(w), 0, 0, zz(w), zz(-w), 0, 15];
        let mut t = mvt("ocean", &[], &[], &[(3, vec![], square(0, 0, 400))]);
        t.extend(mvt(
            "buildings",
            &[],
            &[],
            &[(3, vec![], square(1000, 1000, 600))],
        ));
        t.extend(mvt(
            "streets",
            &["kind"],
            &["primary", "footway", "platform"],
            &[
                (2, vec![0, 0], vec![9, zz(0), zz(3000), 10, zz(4096), 0]),
                (2, vec![0, 1], vec![9, zz(0), zz(3500), 10, zz(4096), 0]),
                (2, vec![0, 2], vec![9, zz(0), zz(3600), 10, zz(4096), 0]),
            ],
        ));
        t.extend(mvt(
            "street_labels",
            &["kind", "name", "ref"],
            &[
                "secondary_link",
                "Unter den Linden",
                "motorway",
                "A 100\nA 113",
            ],
            &[
                (
                    2,
                    vec![0, 0, 1, 1],
                    vec![9, zz(0), zz(500), 10, zz(4096), 0],
                ),
                (
                    2,
                    vec![0, 2, 2, 3],
                    vec![9, zz(0), zz(700), 10, zz(4096), 0],
                ),
            ],
        ));
        t.extend(mvt(
            "place_labels",
            &["kind", "name"],
            &["capital", "Berlin"],
            &[(1, vec![0, 0, 1, 1], vec![9, zz(1000), zz(1000)])],
        ));
        t
    }

    #[test]
    fn shortbread_becomes_openmaptiles() {
        let sb = shortbread_tile();
        let source = layers(&sb);
        assert!(is_shortbread(&source));
        let omt = shortbread(&source);
        let ls = layers(&omt);
        assert!(!is_shortbread(&ls));
        let names: Vec<&str> = ls.iter().map(|l| l.name).collect();
        assert_eq!(
            names,
            [
                "water",
                "building",
                "transportation",
                "transportation_name",
                "place"
            ]
        );
        let t = &ls[2];
        let classes: Vec<_> = t
            .features()
            .map(|f| f.get("class").and_then(Val::str).map(str::to_owned))
            .collect();
        assert_eq!(
            classes,
            [Some("primary".into()), Some("path".into())],
            "a platform is not drawn"
        );
        let n = &ls[3];
        let f: Vec<_> = n.features().collect();
        assert!(
            f[0].is("class", "secondary")
                && f[0].is("name", "Unter den Linden")
                && f[0].is("name:latin", "Unter den Linden")
        );
        assert!(
            f[1].is("class", "motorway") && f[1].is("ref", "A 100"),
            "the first of several refs"
        );
        let p = ls[4].features().next().unwrap();
        assert!(p.is("class", "city") && p.num("rank") == Some(2.0));
        // Geometry is carried over as it was.
        let src_street = source[2].features().next().unwrap();
        assert_eq!(t.features().next().unwrap().parts(), src_street.parts());
    }

    #[test]
    fn a_shortbread_tile_draws_in_the_same_style() {
        let sb = shortbread_tile();
        // Style zoom 14 (raster 15): buildings show. Raster tile (15, 0, 0)
        // is the top-left quadrant of vector tile (14, 0, 0).
        let t = render(&sb, 15, 0, 0, 1.0).unwrap();
        let px = |x: usize, y: usize| t.image.pixels()[y * 256 + x] & 0xffffff;
        assert_eq!(px(5, 5), 0x1b1b1d, "ocean is water");
        // The building covers tile units 1000..1600 of 4096: pixels
        // 125..200 of the vector tile's 512.
        assert_eq!(px(160, 160), 0x0a0a0a, "building fill");
        assert_eq!(px(230, 230), 0x0c0c0c, "background");
        // A large city's name stops at style zoom 12, so no place label
        // shows here. The street names that cross this quadrant do (y 500
        // and 700 of 4096 are 62 and 87 px down).
        assert!(t.labels.points.is_empty());
        let lines: Vec<_> = t
            .labels
            .lines
            .iter()
            .map(|l| (l.kind, l.text.as_str(), l.continued))
            .collect();
        assert_eq!(
            lines,
            [
                (LineKind::Road, "UNTER DEN LINDEN", true),
                (LineKind::Motorway, "A 100", true)
            ]
        );
        // The bottom-right quadrant: no street name crosses it.
        assert!(render(&sb, 15, 1, 1, 1.0).unwrap().labels.lines.is_empty());
        // Below style zoom 12 no building is drawn.
        let t = render(&sb, 12, 0, 0, 1.0).unwrap();
        assert_ne!(t.image.pixels()[160 * 256 + 160] & 0xffffff, 0x0a0a0a);
        // There the capital's name shows.
        assert_eq!(t.labels.points.len(), 1);
        assert_eq!(t.labels.points[0].text, "BERLIN");
    }

    #[test]
    fn templates_come_from_the_tilejson() {
        let j = br#"{"tiles":["https://tiles.openfreemap.org/planet/20261122_124456_pt/{z}/{x}/{y}.pbf"]}"#;
        assert_eq!(
            template(j).as_deref(),
            Some("https://tiles.openfreemap.org/planet/20261122_124456_pt/{z}/{x}/{y}.pbf")
        );
        assert_eq!(template(br#"{"tiles":["http://x/{z}/{x}/{y}"]}"#), None);
        assert_eq!(template(b"nope"), None);
    }
}
