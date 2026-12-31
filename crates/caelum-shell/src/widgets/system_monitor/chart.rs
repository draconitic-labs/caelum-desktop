//! Drawing shared by the monitor widgets: a history ring, a canvas that can
//! also place text, and the chart shapes (pie ring, bars, lines, grid).

use std::collections::VecDeque;
use std::rc::Rc;
use wisp::render::path::{LineCap, Path};
use wisp::text::{FamilyId, TextAlign, TextLayout, TextStyle, Weight};
use wisp::ui::{Constraints, LayoutCx, PaintCx, Widget};
use wisp::{Color, Point, Radii, Rect, Size};

/// The last `cap` values of a series, oldest first.
#[derive(Clone, Debug, Default)]
pub struct History {
    values: VecDeque<f32>,
    cap: usize,
}

impl History {
    pub fn new(cap: usize) -> History {
        History {
            values: VecDeque::with_capacity(cap),
            cap,
        }
    }

    pub fn push(&mut self, v: f32) {
        if self.values.len() == self.cap {
            self.values.pop_front();
        }
        self.values.push_back(v);
    }

    pub fn clear(&mut self) {
        self.values.clear();
    }

    /// Average, lowest and highest value, if any.
    pub fn stats(&self) -> Option<(f32, f32, f32)> {
        if self.values.is_empty() {
            return None;
        }
        let (sum, lo, hi) = self
            .iter()
            .fold((0.0, f32::INFINITY, f32::NEG_INFINITY), |(s, lo, hi), v| {
                (s + v, lo.min(v), hi.max(v))
            });
        Some((sum / self.values.len() as f32, lo, hi))
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = f32> + ExactSizeIterator + '_ {
        self.values.iter().copied()
    }
}

/// A line of text for a [`Painted`], laid out with the panel's fonts.
pub struct Label {
    pub text: String,
    pub px: f32,
    pub weight: Weight,
    /// Shrink the text to fit this width (KDE's `HorizontalFit`).
    pub fit: Option<f32>,
}

impl Label {
    pub fn new(text: impl Into<String>, px: f32) -> Label {
        Label {
            text: text.into(),
            px,
            weight: Weight::Regular,
            fit: None,
        }
    }
    pub fn fit(mut self, w: f32) -> Label {
        self.fit = Some(w);
        self
    }
}

type Draw = Box<dyn Fn(&mut PaintCx, Size, &[TextLayout])>;

/// A canvas of a preferred size whose drawing gets its labels laid out
/// (wisp's own canvas has no access to the fonts).
pub struct Painted {
    size: Size,
    labels: Vec<Label>,
    laid: Vec<TextLayout>,
    draw: Draw,
}

impl Painted {
    pub fn new(
        size: Size,
        labels: Vec<Label>,
        draw: impl Fn(&mut PaintCx, Size, &[TextLayout]) + 'static,
    ) -> Painted {
        Painted {
            size,
            labels,
            laid: Vec::new(),
            draw: Box::new(draw),
        }
    }
}

fn style(px: f32, weight: Weight) -> TextStyle {
    TextStyle {
        family: FamilyId::SANS,
        size: px,
        weight,
        line_height: 1.0,
        align: TextAlign::Start,
    }
}

impl<M> Widget<M> for Painted {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        self.laid = self
            .labels
            .iter()
            .map(|l| {
                let laid = cx.fonts.layout(&l.text, &style(l.px, l.weight), None);
                match l.fit {
                    Some(w) if laid.size.w > w && laid.size.w > 0.0 => {
                        let px = (l.px * w / laid.size.w).max(1.0);
                        cx.fonts.layout(&l.text, &style(px, l.weight), None)
                    }
                    _ => laid,
                }
            })
            .collect();
        bc.constrain(self.size)
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        (self.draw)(cx, size, &self.laid);
    }
}

/// Draws `laid` centred on `c`.
pub fn text_centered(cx: &mut PaintCx, laid: &TextLayout, c: Point, color: Color) {
    let o = Point::new(c.x - laid.size.w / 2.0, c.y - laid.size.h / 2.0);
    cx.painter.text(laid, o, color);
}

/// A pie face: a ring of `thickness` inside `size`, starting at the bottom
/// and running clockwise (KDE's `fromAngle: -180, toAngle: 180`), one arc
/// per `(fraction, colour)` with rounded ends, over a background ring.
pub fn pie(cx: &mut PaintCx, size: Size, thickness: f32, arcs: &[(f32, Color)], track: Color) {
    let d = size.w.min(size.h);
    let c = Point::new(size.w / 2.0, size.h / 2.0);
    let r = (d - thickness) / 2.0;
    if r <= 0.0 {
        return;
    }
    let ring = Rc::new(Path::circle(c, r));
    cx.painter
        .path(&ring, Some((thickness, LineCap::Butt)), track);
    let tau = std::f32::consts::TAU;
    let mut start = std::f32::consts::FRAC_PI_2;
    for &(f, color) in arcs {
        // To 1/1024 of a turn (0.1 px of the panel ring's 107 px): memory
        // moves by a few MB every tick, which would redraw the ring for a
        // change no one can see.
        let f = (f.clamp(0.0, 1.0) * 1024.0).round() / 1024.0;
        if f <= 0.0 {
            continue;
        }
        let mut arc = Path::new();
        arc.arc(c, r, start, start + f * tau, true);
        cx.painter
            .path(&Rc::new(arc), Some((thickness, LineCap::Round)), color);
        start += f * tau;
    }
}

/// Vertical bars from the bottom of `area`, one per `(fraction, colour)`,
/// separated as KDE's bar face separates them.
pub fn bars(cx: &mut PaintCx, area: Rect, values: &[(f32, Color)], min_spacing: f32) {
    let n = values.len();
    if n == 0 {
        return;
    }
    let spacing = (area.w / n as f32 * 0.25).floor().max(min_spacing);
    let w = ((area.w - spacing * (n - 1) as f32) / n as f32).max(1.0);
    for (i, &(f, color)) in values.iter().enumerate() {
        let h = (f.clamp(0.0, 1.0) * area.h).round();
        if h <= 0.0 {
            continue;
        }
        let x = area.x + i as f32 * (w + spacing);
        cx.painter
            .fill(Rect::new(x, area.y + area.h - h, w, h), Radii::ZERO, color);
    }
}

/// The points of a series in `area`, newest at the right edge, spaced for
/// `slots` points across the width (KDE's `ZeroAtEnd` direction).
fn points(series: &History, slots: usize, area: Rect, lo: f32, hi: f32) -> Vec<Point> {
    let n = series.len();
    let step = area.w / (slots.max(2) - 1) as f32;
    let span = (hi - lo).max(f32::EPSILON);
    series
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = area.x + area.w - (n - 1 - i) as f32 * step;
            let y = area.y + area.h - ((v - lo) / span).clamp(0.0, 1.0) * area.h;
            Point::new(x, y)
        })
        .collect()
}

/// Appends a smooth curve through `p` (monotone cubic, so it never
/// overshoots the data: a rate never dips below zero).
fn curve(path: &mut Path, p: &[Point]) {
    let n = p.len();
    if n < 3 {
        for q in &p[1.min(n)..] {
            path.line_to(q.x, q.y);
        }
        return;
    }
    let slope = |a: Point, b: Point| {
        let dx = b.x - a.x;
        if dx.abs() < f32::EPSILON {
            0.0
        } else {
            (b.y - a.y) / dx
        }
    };
    let d: Vec<f32> = p.windows(2).map(|w| slope(w[0], w[1])).collect();
    let mut m = vec![0.0; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = if d[i - 1] * d[i] <= 0.0 {
            0.0
        } else {
            // Harmonic mean of the neighbouring slopes (Fritsch–Butland).
            2.0 * d[i - 1] * d[i] / (d[i - 1] + d[i])
        };
    }
    for i in 0..n - 1 {
        let (a, b) = (p[i], p[i + 1]);
        let h = (b.x - a.x) / 3.0;
        path.cubic_to(
            a.x + h,
            a.y + m[i] * h,
            b.x - h,
            b.y - m[i + 1] * h,
            b.x,
            b.y,
        );
    }
}

/// A line chart: each series as a 1 px line over a fill of 10 % of its
/// colour down to the bottom of `area`.
pub fn lines(
    cx: &mut PaintCx,
    area: Rect,
    series: &[(&History, Color)],
    slots: usize,
    (lo, hi): (f32, f32),
    smooth: bool,
) {
    for &(h, color) in series {
        let p = points(h, slots, area, lo, hi);
        let Some(&first) = p.first() else {
            continue;
        };
        let mut line = Path::new();
        line.move_to(first.x, first.y);
        if smooth {
            curve(&mut line, &p);
        } else {
            for q in &p[1..] {
                line.line_to(q.x, q.y);
            }
        }
        let last = p[p.len() - 1];
        let bottom = area.y + area.h;
        let mut fill = line.clone();
        fill.line_to(last.x, bottom)
            .line_to(first.x, bottom)
            .close();
        cx.painter.path(&Rc::new(fill), None, color.with_alpha(0.1));
        cx.painter
            .path(&Rc::new(line), Some((1.0, LineCap::Round)), color);
    }
}

/// The range KDE's automatic y range gives these series: their lowest to
/// highest value, widened to 1 when flat.
pub fn auto_range<'a>(series: impl IntoIterator<Item = &'a History>) -> (f32, f32) {
    let (lo, hi) = series
        .into_iter()
        .flat_map(History::iter)
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    if !lo.is_finite() {
        return (0.0, 1.0);
    }
    if hi - lo < 1e-6 {
        (lo, lo + 1.0)
    } else {
        (lo, hi)
    }
}

/// `count` horizontal grid lines evenly inside `area` (not on its edges).
pub fn grid(cx: &mut PaintCx, area: Rect, count: usize, color: Color) {
    for i in 1..=count {
        let y = (area.y + area.h * i as f32 / (count + 1) as f32).round();
        cx.painter
            .fill(Rect::new(area.x, y, area.w, 1.0), Radii::ZERO, color);
    }
}

/// Axis labels down the right edge of a column `w` wide beside `area`:
/// `laid[0]` at the bottom, the last at the top, each centred on its grid
/// position but kept inside the area (KDE's `constrainToBounds`).
pub fn axis(cx: &mut PaintCx, x_right: f32, area: Rect, laid: &[TextLayout], color: Color) {
    let n = laid.len();
    for (i, l) in laid.iter().enumerate() {
        let t = if n > 1 {
            i as f32 / (n - 1) as f32
        } else {
            0.0
        };
        let cy = area.y + area.h * (1.0 - t);
        let y = (cy - l.size.h / 2.0).clamp(area.y, area.y + area.h - l.size.h);
        cx.painter.text(l, Point::new(x_right - l.size.w, y), color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_the_newest() {
        let mut h = History::new(3);
        for v in [1.0, 2.0, 3.0, 4.0] {
            h.push(v);
        }
        assert_eq!(h.iter().collect::<Vec<_>>(), [2.0, 3.0, 4.0]);
        assert_eq!(h.stats(), Some((3.0, 2.0, 4.0)));
        h.clear();
        assert_eq!(h.stats(), None);
    }

    #[test]
    fn newest_point_is_at_the_right_edge() {
        let mut h = History::new(120);
        h.push(0.0);
        h.push(10.0);
        let p = points(&h, 120, Rect::new(0.0, 0.0, 119.0, 10.0), 0.0, 10.0);
        assert_eq!(p, [Point::new(118.0, 10.0), Point::new(119.0, 0.0)]);
    }

    #[test]
    fn the_curve_stays_within_the_data() {
        let p: Vec<Point> = [0.0, 0.0, 10.0, 0.0, 0.0]
            .iter()
            .enumerate()
            .map(|(i, &y)| Point::new(i as f32 * 10.0, y))
            .collect();
        let mut path = Path::new();
        path.move_to(0.0, 0.0);
        curve(&mut path, &p);
        let b = path.bounds();
        assert!(b.y >= -1e-4 && b.y + b.h <= 10.0 + 1e-4, "{b:?}");
    }

    #[test]
    fn flat_series_get_a_unit_range() {
        let mut h = History::new(4);
        h.push(0.0);
        h.push(0.0);
        assert_eq!(auto_range([&h]), (0.0, 1.0));
        h.push(5.0);
        assert_eq!(auto_range([&h]), (0.0, 5.0));
        assert_eq!(auto_range([]), (0.0, 1.0));
    }
}
