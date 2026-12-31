//! Caelum's own cat, drawn from primitives, for when CatWalk's frames are
//! not installed: five running frames (the legs and tail swing through one
//! stride) and a sitting idle frame. Original artwork, MIT like the rest
//! of Caelum.

use super::{Frame, Shape};
use std::f32::consts::TAU;
use std::rc::Rc;
use wisp::Point;
use wisp::render::path::Path;

/// The design is on a 100 × 100 grid, scaled to `size`.
fn scaled(size: f32) -> impl Fn(f32, f32) -> Point {
    let k = size / 100.0;
    move |x, y| Point::new(x * k, y * k)
}

fn fill(p: Path) -> Shape {
    Shape {
        path: Rc::new(p),
        stroke: None,
    }
}

fn stroke(p: Path, w: f32) -> Shape {
    Shape {
        path: Rc::new(p),
        stroke: Some(w),
    }
}

fn line(a: Point, b: Point) -> Path {
    let mut p = Path::new();
    p.move_to(a.x, a.y).line_to(b.x, b.y);
    p
}

fn head(at: &impl Fn(f32, f32) -> Point, cx: f32, cy: f32, size: f32) -> Vec<Shape> {
    let k = size / 100.0;
    let mut ears = Path::new();
    for (a, b, c) in [
        ((-9.0, -5.0), (-6.0, -18.0), (0.0, -9.0)),
        ((2.0, -9.0), (8.0, -18.0), (10.0, -3.0)),
    ] {
        let (a, b, c) = (
            at(cx + a.0, cy + a.1),
            at(cx + b.0, cy + b.1),
            at(cx + c.0, cy + c.1),
        );
        ears.move_to(a.x, a.y)
            .line_to(b.x, b.y)
            .line_to(c.x, c.y)
            .close();
    }
    vec![fill(Path::circle(at(cx, cy), 11.0 * k)), fill(ears)]
}

/// Running frame `j` of 5.
fn running(j: usize, size: f32) -> Frame {
    let at = scaled(size);
    let k = size / 100.0;
    let phase = j as f32 / 5.0 * TAU;
    let bob = 2.0 * (2.0 * phase).sin();
    let mut shapes = vec![fill(Path::ellipse(
        at(50.0, 55.0 + bob),
        24.0 * k,
        12.0 * k,
    ))];
    shapes.extend(head(&at, 78.0, 42.0 + bob, size));
    let mut tail = Path::new();
    let (t0, t1, t2) = (
        at(28.0, 52.0 + bob),
        at(14.0, 44.0 + 4.0 * phase.sin()),
        at(6.0, 32.0 + 7.0 * phase.sin()),
    );
    tail.move_to(t0.x, t0.y).quad_to(t1.x, t1.y, t2.x, t2.y);
    shapes.push(stroke(tail, 5.0 * k));
    // Two pairs of legs in opposite phase; the legs of a pair a stride apart.
    for (hip_x, offset) in [(66.0, 0.0), (34.0, TAU / 2.0)] {
        for second in [0.0, TAU / 2.0] {
            let a = std::f32::consts::FRAC_PI_2 + 0.6 * (phase + offset + second).sin();
            let hip = at(hip_x, 60.0 + bob);
            let foot = Point::new(hip.x + 22.0 * k * a.cos(), hip.y + 22.0 * k * a.sin());
            shapes.push(stroke(line(hip, foot), 6.0 * k));
        }
    }
    Frame(shapes)
}

/// The idle frame: sitting, tail around the paws.
fn sitting(size: f32) -> Frame {
    let at = scaled(size);
    let k = size / 100.0;
    let mut shapes = vec![fill(Path::ellipse(at(44.0, 64.0), 20.0 * k, 24.0 * k))];
    shapes.extend(head(&at, 60.0, 32.0, size));
    for x in [54.0, 62.0] {
        shapes.push(stroke(line(at(x, 70.0), at(x, 90.0)), 6.0 * k));
    }
    let mut tail = Path::new();
    let (a, c, b) = (at(28.0, 82.0), at(34.0, 96.0), at(70.0, 92.0));
    tail.move_to(a.x, a.y).quad_to(c.x, c.y, b.x, b.y);
    shapes.push(stroke(tail, 5.0 * k));
    Frame(shapes)
}

/// The five running frames and the idle frame, in CatWalk's order.
pub fn frames(size: f32) -> [Frame; 6] {
    [
        running(0, size),
        running(1, size),
        running(2, size),
        running(3, size),
        running(4, size),
        sitting(size),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_stays_in_its_box_and_frames_differ() {
        let f = frames(44.8);
        for (i, frame) in f.iter().enumerate() {
            for s in &frame.0 {
                let b = s.path.bounds();
                let pad = s.stroke.unwrap_or(0.0) / 2.0 + 0.01;
                assert!(
                    b.x >= -pad
                        && b.y >= -pad
                        && b.x + b.w <= 44.8 + pad
                        && b.y + b.h <= 44.8 + pad,
                    "frame {i}: {b:?}"
                );
            }
        }
        for i in 0..5 {
            assert_ne!(f[i], f[(i + 1) % 6], "frames {i} and {}", (i + 1) % 6);
        }
    }
}
