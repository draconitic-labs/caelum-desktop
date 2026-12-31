//! Enough SVG to read a single-path icon: the first `<path>`'s `d`
//! attribute and the document's size, turned into a wisp [`Path`] scaled
//! to a box. The path grammar is SVG 1.1's (`M L H V C S Q T A Z`, both
//! cases, implicit repeats, compact numbers such as `1.5.5` or `1-2`);
//! arcs become cubic Béziers.

use std::f32::consts::{FRAC_PI_2, TAU};
use wisp::render::path::Path;

/// The first path of `svg`, scaled from the document's view box (its
/// `viewBox`, else `width` × `height`) to a `size` × `size` box.
pub fn icon_path(svg: &str, size: f32) -> Option<Path> {
    let (vw, vh) = view_box(svg)?;
    let d = attr(&svg[svg.find("<path")?..], "d")?;
    let k = size / vw.max(vh);
    parse(d, k)
}

/// The value of attribute `name` in the first tag of `tag`.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let end = tag.find('>')?;
    let tag = &tag[..end];
    let mut from = 0;
    while let Some(i) = tag[from..].find(name) {
        let at = from + i;
        let before = tag[..at].chars().next_back();
        let rest = tag[at + name.len()..].trim_start();
        if before.is_some_and(char::is_whitespace)
            && let Some(rest) = rest.strip_prefix('=')
        {
            let rest = rest.trim_start();
            let q = rest.chars().next()?;
            if q == '"' || q == '\'' {
                let body = &rest[1..];
                return body.find(q).map(|e| &body[..e]);
            }
        }
        from = at + name.len();
    }
    None
}

fn view_box(svg: &str) -> Option<(f32, f32)> {
    let root = &svg[svg.find("<svg")?..];
    if let Some(vb) = attr(root, "viewBox") {
        let n: Vec<f32> = numbers(vb).collect();
        if let [_, _, w, h] = n[..]
            && w > 0.0
            && h > 0.0
        {
            return Some((w, h));
        }
    }
    let dim = |name| attr(root, name).and_then(|v| numbers(v).next());
    Some((dim("width")?, dim("height")?))
}

/// The numbers in `s`, in SVG's number syntax.
fn numbers(s: &str) -> impl Iterator<Item = f32> + '_ {
    let mut lex = Lexer {
        s: s.as_bytes(),
        i: 0,
    };
    std::iter::from_fn(move || lex.number())
}

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

impl Lexer<'_> {
    fn skip(&mut self) {
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_whitespace() || self.s[self.i] == b',')
        {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip();
        self.s.get(self.i).copied()
    }

    /// One number, or `None` (and no progress) if none starts here.
    fn number(&mut self) -> Option<f32> {
        self.skip();
        let start = self.i;
        let mut j = self.i;
        let s = self.s;
        if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
            j += 1;
        }
        let digits = |j: &mut usize| {
            let from = *j;
            while *j < s.len() && s[*j].is_ascii_digit() {
                *j += 1;
            }
            *j > from
        };
        let mut any = digits(&mut j);
        if j < s.len() && s[j] == b'.' {
            j += 1;
            any |= digits(&mut j);
        }
        if !any {
            return None;
        }
        if j < s.len() && (s[j] == b'e' || s[j] == b'E') {
            let mut k = j + 1;
            if k < s.len() && (s[k] == b'+' || s[k] == b'-') {
                k += 1;
            }
            if digits(&mut k) {
                j = k;
            }
        }
        let v = std::str::from_utf8(&s[start..j]).ok()?.parse().ok()?;
        self.i = j;
        Some(v)
    }

    /// An arc flag: a single `0` or `1`, which may run into the next number.
    fn flag(&mut self) -> Option<bool> {
        match self.peek()? {
            b'0' => {
                self.i += 1;
                Some(false)
            }
            b'1' => {
                self.i += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

/// Path data `d`, every coordinate multiplied by `k`. `None` if it is not
/// valid path data or draws nothing.
pub fn parse(d: &str, k: f32) -> Option<Path> {
    let mut lex = Lexer {
        s: d.as_bytes(),
        i: 0,
    };
    let mut path = Path::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    // The last control point, for S and T reflections.
    let mut last_cubic: Option<(f32, f32)> = None;
    let mut last_quad: Option<(f32, f32)> = None;
    let mut cmd = 0u8;
    let mut drew = false;
    while let Some(c) = lex.peek() {
        if c.is_ascii_alphabetic() {
            cmd = c;
            lex.i += 1;
        } else if cmd == 0 {
            return None;
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (x, y) } else { (0.0, 0.0) };
        macro_rules! num {
            () => {
                lex.number()?
            };
        }
        let (mut cubic, mut quad) = (None, None);
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (nx, ny) = (num!() + ox, num!() + oy);
                path.move_to(nx * k, ny * k);
                (x, y, sx, sy) = (nx, ny, nx, ny);
                // Further pairs after a moveto are linetos.
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                (x, y) = (num!() + ox, num!() + oy);
                path.line_to(x * k, y * k);
                drew = true;
            }
            b'H' => {
                x = num!() + ox;
                path.line_to(x * k, y * k);
                drew = true;
            }
            b'V' => {
                y = num!() + oy;
                path.line_to(x * k, y * k);
                drew = true;
            }
            b'C' | b'S' => {
                let (x1, y1) = if cmd.eq_ignore_ascii_case(&b'C') {
                    (num!() + ox, num!() + oy)
                } else {
                    last_cubic.map_or((x, y), |(cx, cy)| (2.0 * x - cx, 2.0 * y - cy))
                };
                let (x2, y2) = (num!() + ox, num!() + oy);
                let (nx, ny) = (num!() + ox, num!() + oy);
                path.cubic_to(x1 * k, y1 * k, x2 * k, y2 * k, nx * k, ny * k);
                (x, y) = (nx, ny);
                cubic = Some((x2, y2));
                drew = true;
            }
            b'Q' | b'T' => {
                let (x1, y1) = if cmd.eq_ignore_ascii_case(&b'Q') {
                    (num!() + ox, num!() + oy)
                } else {
                    last_quad.map_or((x, y), |(cx, cy)| (2.0 * x - cx, 2.0 * y - cy))
                };
                let (nx, ny) = (num!() + ox, num!() + oy);
                path.quad_to(x1 * k, y1 * k, nx * k, ny * k);
                (x, y) = (nx, ny);
                quad = Some((x1, y1));
                drew = true;
            }
            b'A' => {
                let (rx, ry, rot) = (num!(), num!(), num!());
                let large = lex.flag()?;
                let sweep = lex.flag()?;
                let (nx, ny) = (num!() + ox, num!() + oy);
                arc(&mut path, (x, y), (rx, ry), rot, large, sweep, (nx, ny), k);
                (x, y) = (nx, ny);
                drew = true;
            }
            b'Z' => {
                path.close();
                (x, y) = (sx, sy);
                // Z takes no numbers; a number after it is an error.
                if lex.peek().is_some_and(|c| !c.is_ascii_alphabetic()) {
                    return None;
                }
            }
            _ => return None,
        }
        last_cubic = cubic;
        last_quad = quad;
    }
    drew.then_some(path)
}

/// Appends an SVG elliptical arc from `p0` to `p1` as cubics (SVG 1.1
/// implementation notes F.6.5–F.6.6), coordinates scaled by `k`.
#[allow(clippy::too_many_arguments)]
fn arc(
    path: &mut Path,
    p0: (f32, f32),
    (rx, ry): (f32, f32),
    rotation_deg: f32,
    large: bool,
    sweep: bool,
    p1: (f32, f32),
    k: f32,
) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if (p0.0 - p1.0).abs() < 1e-6 && (p0.1 - p1.1).abs() < 1e-6 {
        return;
    }
    if rx < 1e-6 || ry < 1e-6 {
        path.line_to(p1.0 * k, p1.1 * k);
        return;
    }
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    let (dx, dy) = ((p0.0 - p1.0) / 2.0, (p0.1 - p1.1) / 2.0);
    let x1 = cos * dx + sin * dy;
    let y1 = -sin * dx + cos * dy;
    // Radii too small for the endpoints are scaled up (F.6.6).
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut co = (num / den).max(0.0).sqrt();
    if large == sweep {
        co = -co;
    }
    let cx1 = co * rx * y1 / ry;
    let cy1 = -co * ry * x1 / rx;
    let cx = cos * cx1 - sin * cy1 + (p0.0 + p1.0) / 2.0;
    let cy = sin * cx1 + cos * cy1 + (p0.1 + p1.1) / 2.0;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| {
        let a = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
        if a.is_nan() { 0.0 } else { a }
    };
    let (ux, uy) = ((x1 - cx1) / rx, (y1 - cy1) / ry);
    let (vx, vy) = ((-x1 - cx1) / rx, (-y1 - cy1) / ry);
    let theta = angle(1.0, 0.0, ux, uy);
    let mut delta = angle(ux, uy, vx, vy);
    if !sweep && delta > 0.0 {
        delta -= TAU;
    } else if sweep && delta < 0.0 {
        delta += TAU;
    }
    let n = (delta.abs() / FRAC_PI_2).ceil().max(1.0) as usize;
    let step = delta / n as f32;
    let t = 4.0 / 3.0 * (step / 4.0).tan();
    // A point and its derivative on the ellipse at angle `a`.
    let at = |a: f32| {
        let (s, c) = a.sin_cos();
        let (ex, ey) = (rx * c, ry * s);
        let (dx, dy) = (-rx * s, ry * c);
        (
            (cx + cos * ex - sin * ey, cy + sin * ex + cos * ey),
            (cos * dx - sin * dy, sin * dx + cos * dy),
        )
    };
    let mut a = theta;
    for i in 0..n {
        let b = a + step;
        let ((ax, ay), (dax, day)) = at(a);
        let ((bx, by), (dbx, dby)) = at(b);
        // The last segment ends exactly on the endpoint.
        let (bx, by) = if i + 1 == n { p1 } else { (bx, by) };
        path.cubic_to(
            (ax + t * dax) * k,
            (ay + t * day) * k,
            (bx - t * dbx) * k,
            (by - t * dby) * k,
            bx * k,
            by * k,
        );
        a = b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wisp::Point;
    use wisp::render::path::Verb;

    fn end(p: &Path) -> Point {
        match *p
            .verbs
            .iter()
            .rev()
            .find(|v| !matches!(v, Verb::Close))
            .unwrap()
        {
            Verb::Move(a) | Verb::Line(a) | Verb::Quad(_, a) | Verb::Cubic(_, _, a) => a,
            Verb::Close => unreachable!(),
        }
    }

    #[test]
    fn numbers_in_compact_syntax() {
        let n: Vec<f32> = numbers("1.5.5-2e1,3 -.25").collect();
        assert_eq!(n, [1.5, 0.5, -20.0, 3.0, -0.25]);
    }

    #[test]
    fn relative_commands_and_implicit_linetos() {
        let p = parse("m 10,10 5,0 0,5 h -5 v -5 z", 1.0).unwrap();
        assert_eq!(
            p.verbs,
            [
                Verb::Move(Point::new(10.0, 10.0)),
                Verb::Line(Point::new(15.0, 10.0)),
                Verb::Line(Point::new(15.0, 15.0)),
                Verb::Line(Point::new(10.0, 15.0)),
                Verb::Line(Point::new(10.0, 10.0)),
                Verb::Close,
            ]
        );
        assert!(
            parse("10,10", 1.0).is_none(),
            "data must start with a command"
        );
        assert!(parse("M 0 0", 1.0).is_none(), "a lone moveto draws nothing");
    }

    #[test]
    fn smooth_curves_reflect_their_control_point() {
        let p = parse("M0 0 C 0 10 10 10 10 0 S 20 -10 20 0", 1.0).unwrap();
        let Verb::Cubic(c1, _, _) = p.verbs[2] else {
            panic!("{:?}", p.verbs)
        };
        assert_eq!(c1, Point::new(10.0, -10.0));
    }

    #[test]
    fn a_half_circle_arc_reaches_its_endpoint_through_the_far_side() {
        // From (0,0) to (20,0) with radius 10, sweeping clockwise on screen
        // (y down): the curve passes through (10,-10).
        let p = parse("M0 0 A10 10 0 0 1 20 0", 1.0).unwrap();
        assert_eq!(end(&p), Point::new(20.0, 0.0));
        let b = p.bounds();
        assert!((b.y + 10.0).abs() < 0.2 && b.h < 10.2, "{b:?}");
        // Flags written without separators: `a5 5 0 016 0`.
        let q = parse("M0 0 a5 5 0 016 0", 1.0).unwrap();
        assert!((end(&q).x - 6.0).abs() < 1e-4);
    }

    #[test]
    fn icons_scale_from_their_document_size() {
        let svg = r#"<svg width="388" height="388"><path style="fill:currentColor" d="M 0,0 L 388,388 0,388 z"/></svg>"#;
        let p = icon_path(svg, 44.8).unwrap();
        let b = p.bounds();
        assert!(
            (b.w - 44.8).abs() < 1e-3 && (b.h - 44.8).abs() < 1e-3,
            "{b:?}"
        );
        let vb = r#"<svg viewBox="0 0 100 50" width="1"><path d="M0 0 L100 50"/></svg>"#;
        assert!((icon_path(vb, 10.0).unwrap().bounds().w - 10.0).abs() < 1e-4);
    }

    /// The user's installed CatWalk frames, when present, all parse.
    #[test]
    fn the_installed_frames_parse() {
        let Some(dir) = super::super::frame_dir("org.kde.plasma.catwalkEnhanced") else {
            return;
        };
        for name in super::super::FRAME_FILES {
            let svg = std::fs::read_to_string(dir.join(name)).unwrap();
            let p = icon_path(&svg, 44.8).unwrap_or_else(|| panic!("{name}"));
            let b = p.bounds();
            assert!(
                b.x >= -0.5 && b.y >= -0.5 && b.x + b.w <= 45.5 && b.y + b.h <= 45.5,
                "{name}: {b:?}"
            );
            assert!(b.w > 20.0, "{name}: {b:?}");
        }
    }
}
