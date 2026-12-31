//! Icons for the shell's own surfaces: the icon theme's (`crate::icons`)
//! first, then vector drawings for the names used here and letter tiles
//! for applications, for systems whose theme lacks them.

use crate::widget::Msg;
use std::f32::consts::PI;
use std::rc::Rc;
use std::task::Poll;
use wisp::Color;
use wisp::prelude::*;
use wisp::render::path::{LineCap, Path};

/// A freedesktop icon by name (`audio-volume-high`, `display-brightness`,
/// `media-playback-start`, ...), `size` logical pixels square: the theme's,
/// drawn in the theme's colours as KIconLoader does, else a vector drawing
/// in `color`. Space while the theme's loads (a frame).
pub fn icon(name: &str, size: f32, color: Color) -> Element<Msg> {
    match crate::icons::poll(name, size.round() as u32) {
        Poll::Ready(Some(img)) => crate::icons::image(img, size),
        Poll::Pending => gap(size),
        Poll::Ready(None) => {
            let shape = Shape::for_name(name);
            Canvas::new(move |cx, s| shape.draw(cx, s.w.min(s.h), color)).size_px(size, size)
        }
    }
}

/// The icon size for a panel `thickness` px thick: the largest standard
/// size that leaves a margin, as Plasma rounds its panel icons.
pub fn panel_icon_size(thickness: f32) -> f32 {
    [64.0, 48.0, 32.0, 22.0, 16.0]
        .into_iter()
        .find(|&s| s <= thickness - 12.0)
        .unwrap_or(16.0)
}

/// A window's or application's icon by app id: its desktop entry's icon,
/// else the theme's icon named like the app id (as Plasma's task manager
/// does), else a rounded tile with the app's initial.
pub fn app_icon(app_id: &str, size: f32, accent: Color) -> Element<Msg> {
    let entry = crate::apps::try_index().and_then(|i| i.for_app_id(app_id).map(|e| e.icon.clone()));
    let name = entry.as_deref().filter(|n| !n.is_empty()).unwrap_or(app_id);
    if !name.is_empty() {
        match crate::icons::poll(name, size.round() as u32) {
            Poll::Ready(Some(img)) => return crate::icons::image(img, size),
            Poll::Pending => return gap(size),
            Poll::Ready(None) => {}
        }
    }
    letter_tile(app_id, size, accent)
}

/// A window's icon in KWin's order: its desktop entry's icon, else the
/// window's own (`WindowInfo::icon`, an X11 window's `_NET_WM_ICON`),
/// else the theme's icon named like the app id, else the letter tile.
pub fn window_icon(w: &caelum_ipc::WindowInfo, size: f32, accent: Color) -> Element<Msg> {
    let entry = crate::apps::try_index()
        .and_then(|i| i.for_app_id(&w.app_id).map(|e| e.icon.clone()))
        .filter(|n| !n.is_empty());
    if entry.is_none()
        && let Some(path) = &w.icon
    {
        match crate::icons::poll(path, size.round() as u32) {
            Poll::Ready(Some(img)) => return crate::icons::image(img, size),
            Poll::Pending => return gap(size),
            Poll::Ready(None) => {}
        }
    }
    app_icon(&w.app_id, size, accent)
}

fn letter_tile(app_id: &str, size: f32, accent: Color) -> Element<Msg> {
    let name = app_id.rsplit('.').next().unwrap_or(app_id);
    let initial: String = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into());
    let tile = container(
        text(initial)
            .size((size * 0.55).round())
            .bold()
            .color(Color::WHITE),
    )
    .center()
    .background(accent)
    .radius(size * 0.22);
    Element::new(tile).size_px(size, size)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// Speaker with 0–3 waves, or muted.
    Speaker(Option<u8>),
    Microphone {
        muted: bool,
    },
    Sun,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    /// A monitor on a stand (`user-desktop`).
    Desktop,
    /// Two overlapping windows (`preferences-system-windows`).
    Windows,
    Lock,
    /// A crescent moon (`system-suspend`).
    Sleep,
    /// A snowflake (`system-suspend-hibernate`).
    Hibernate,
    /// A circular arrow (`system-reboot`).
    Restart,
    /// The power symbol (`system-shutdown`).
    Power,
    /// An arrow leaving a door (`system-log-out`).
    LogOut,
    None,
}

impl Shape {
    fn for_name(name: &str) -> Shape {
        let level = |n: &str| match n.rsplit('-').next() {
            Some("muted") => None,
            Some("low") => Some(1),
            Some("medium") => Some(2),
            _ => Some(3),
        };
        match name {
            n if n.starts_with("audio-volume") => Shape::Speaker(level(n)),
            n if n.starts_with("microphone") || n.starts_with("audio-input-microphone") => {
                Shape::Microphone {
                    muted: n.ends_with("muted"),
                }
            }
            n if n.contains("brightness") => Shape::Sun,
            "media-playback-start" => Shape::Play,
            "media-playback-pause" => Shape::Pause,
            "media-playback-stop" => Shape::Stop,
            "media-skip-forward" => Shape::Next,
            "media-skip-backward" => Shape::Previous,
            "user-desktop" | "user-desktop-symbolic" => Shape::Desktop,
            "preferences-system-windows" => Shape::Windows,
            "system-lock-screen" => Shape::Lock,
            "system-suspend" => Shape::Sleep,
            "system-suspend-hibernate" => Shape::Hibernate,
            "system-reboot" => Shape::Restart,
            "system-shutdown" => Shape::Power,
            "system-log-out" => Shape::LogOut,
            _ => Shape::None,
        }
    }

    /// Draws in a 24-unit square scaled to `size`, strokes of 2 units.
    fn draw(self, cx: &mut wisp::ui::PaintCx, size: f32, color: Color) {
        let k = size / 24.0;
        let mut stroke = Path::new();
        let mut fill = Path::new();
        let s = |p: &mut Path, pts: &[(f32, f32)], close: bool| {
            for (i, &(x, y)) in pts.iter().enumerate() {
                if i == 0 {
                    p.move_to(x * k, y * k);
                } else {
                    p.line_to(x * k, y * k);
                }
            }
            if close {
                p.close();
            }
        };
        match self {
            Shape::Speaker(level) => {
                s(
                    &mut fill,
                    &[
                        (3.0, 9.0),
                        (7.0, 9.0),
                        (12.0, 4.5),
                        (12.0, 19.5),
                        (7.0, 15.0),
                        (3.0, 15.0),
                    ],
                    true,
                );
                match level {
                    None => {
                        s(&mut stroke, &[(15.5, 9.5), (20.5, 14.5)], false);
                        s(&mut stroke, &[(20.5, 9.5), (15.5, 14.5)], false);
                    }
                    Some(n) => {
                        for i in 0..n {
                            let r = (4.0 + 3.5 * i as f32) * k;
                            stroke.arc(Point::new(12.0 * k, 12.0 * k), r, -0.9, 0.9, true);
                        }
                    }
                }
            }
            Shape::Microphone { muted } => {
                s(
                    &mut fill,
                    &[(9.5, 4.0), (14.5, 4.0), (14.5, 13.0), (9.5, 13.0)],
                    true,
                );
                stroke.arc(
                    Point::new(12.0 * k, 11.0 * k),
                    6.0 * k,
                    0.0,
                    std::f32::consts::PI,
                    true,
                );
                s(&mut stroke, &[(12.0, 17.0), (12.0, 21.0)], false);
                if muted {
                    s(&mut stroke, &[(4.0, 4.0), (20.0, 20.0)], false);
                }
            }
            Shape::Sun => {
                fill = Path::circle(Point::new(12.0 * k, 12.0 * k), 4.5 * k);
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::FRAC_PI_4;
                    let (sn, cs) = a.sin_cos();
                    s(
                        &mut stroke,
                        &[
                            (12.0 + 7.5 * cs, 12.0 + 7.5 * sn),
                            (12.0 + 10.0 * cs, 12.0 + 10.0 * sn),
                        ],
                        false,
                    );
                }
            }
            Shape::Play => s(&mut fill, &[(7.0, 4.5), (19.0, 12.0), (7.0, 19.5)], true),
            Shape::Pause => {
                s(
                    &mut fill,
                    &[(6.5, 5.0), (10.0, 5.0), (10.0, 19.0), (6.5, 19.0)],
                    true,
                );
                s(
                    &mut fill,
                    &[(14.0, 5.0), (17.5, 5.0), (17.5, 19.0), (14.0, 19.0)],
                    true,
                );
            }
            Shape::Stop => s(
                &mut fill,
                &[(6.0, 6.0), (18.0, 6.0), (18.0, 18.0), (6.0, 18.0)],
                true,
            ),
            Shape::Next => {
                s(&mut fill, &[(5.0, 5.0), (15.0, 12.0), (5.0, 19.0)], true);
                s(
                    &mut fill,
                    &[(16.0, 5.0), (19.0, 5.0), (19.0, 19.0), (16.0, 19.0)],
                    true,
                );
            }
            Shape::Previous => {
                s(&mut fill, &[(19.0, 5.0), (9.0, 12.0), (19.0, 19.0)], true);
                s(
                    &mut fill,
                    &[(5.0, 5.0), (8.0, 5.0), (8.0, 19.0), (5.0, 19.0)],
                    true,
                );
            }
            Shape::Desktop => {
                s(
                    &mut stroke,
                    &[(3.0, 4.0), (21.0, 4.0), (21.0, 16.0), (3.0, 16.0)],
                    true,
                );
                s(&mut stroke, &[(12.0, 16.0), (12.0, 20.0)], false);
                s(&mut stroke, &[(8.0, 20.0), (16.0, 20.0)], false);
            }
            Shape::Windows => {
                s(
                    &mut stroke,
                    &[(3.0, 8.0), (16.0, 8.0), (16.0, 19.0), (3.0, 19.0)],
                    true,
                );
                s(
                    &mut stroke,
                    &[
                        (8.0, 8.0),
                        (8.0, 4.0),
                        (21.0, 4.0),
                        (21.0, 15.0),
                        (16.0, 15.0),
                    ],
                    false,
                );
                s(
                    &mut fill,
                    &[(3.0, 8.0), (16.0, 8.0), (16.0, 11.0), (3.0, 11.0)],
                    true,
                );
            }
            Shape::Lock => {
                s(
                    &mut fill,
                    &[(5.5, 11.0), (18.5, 11.0), (18.5, 20.5), (5.5, 20.5)],
                    true,
                );
                stroke.arc(Point::new(12.0 * k, 8.0 * k), 4.0 * k, PI, 2.0 * PI, true);
                s(&mut stroke, &[(8.0, 8.0), (8.0, 11.0)], false);
                s(&mut stroke, &[(16.0, 8.0), (16.0, 11.0)], false);
            }
            Shape::Sleep => {
                // The part of one disc outside another, meeting where the
                // circles cross.
                let (c1, r1, c2, r2) = ((11.0, 13.0), 8.0, (16.0, 8.0), 7.0);
                let (dx, dy) = (c2.0 - c1.0, c2.1 - c1.1);
                let d = f32::hypot(dx, dy);
                let a = (r1 * r1 - r2 * r2 + d * d) / (2.0 * d);
                let h = (r1 * r1 - a * a).sqrt();
                let (mx, my) = (c1.0 + a * dx / d, c1.1 + a * dy / d);
                let p1 = (mx + h * dy / d, my - h * dx / d);
                let p2 = (mx - h * dy / d, my + h * dx / d);
                let ang = |c: (f32, f32), p: (f32, f32)| (p.1 - c.1).atan2(p.0 - c.0);
                // Clockwise round the far side of the first circle, then
                // back along the second, inside the first.
                let (o0, mut o1) = (ang(c1, p2), ang(c1, p1));
                if o1 < o0 {
                    o1 += 2.0 * PI;
                }
                let (i0, mut i1) = (ang(c2, p1), ang(c2, p2));
                if i1 > i0 {
                    i1 -= 2.0 * PI;
                }
                fill.arc(Point::new(c1.0 * k, c1.1 * k), r1 * k, o0, o1, true);
                fill.arc(Point::new(c2.0 * k, c2.1 * k), r2 * k, i0, i1, false);
                fill.close();
            }
            Shape::Hibernate => {
                for i in 0..3 {
                    let (sn, cs) = (i as f32 * PI / 3.0 + PI / 2.0).sin_cos();
                    s(
                        &mut stroke,
                        &[
                            (12.0 - 8.5 * cs, 12.0 - 8.5 * sn),
                            (12.0 + 8.5 * cs, 12.0 + 8.5 * sn),
                        ],
                        false,
                    );
                }
            }
            Shape::Restart => {
                let (a0, a1) = (-PI / 2.0 + 0.3, 1.5 * PI - 0.9);
                stroke.arc(Point::new(12.0 * k, 12.0 * k), 7.5 * k, a0, a1, true);
                // An arrowhead at the end, along the clockwise tangent.
                let (sn, cs) = a1.sin_cos();
                let (px, py) = (12.0 + 7.5 * cs, 12.0 + 7.5 * sn);
                let (tx, ty) = (-sn, cs);
                s(
                    &mut fill,
                    &[
                        (px + 3.5 * tx, py + 3.5 * ty),
                        (px - 1.0 * tx + 3.5 * cs, py - 1.0 * ty + 3.5 * sn),
                        (px - 1.0 * tx - 3.5 * cs, py - 1.0 * ty - 3.5 * sn),
                    ],
                    true,
                );
            }
            Shape::Power => {
                stroke.arc(
                    Point::new(12.0 * k, 13.0 * k),
                    7.5 * k,
                    -PI / 2.0 + 0.65,
                    1.5 * PI - 0.65,
                    true,
                );
                s(&mut stroke, &[(12.0, 3.0), (12.0, 11.5)], false);
            }
            Shape::LogOut => {
                s(
                    &mut stroke,
                    &[
                        (13.0, 8.0),
                        (13.0, 4.0),
                        (4.0, 4.0),
                        (4.0, 20.0),
                        (13.0, 20.0),
                        (13.0, 16.0),
                    ],
                    false,
                );
                s(&mut stroke, &[(9.0, 12.0), (21.0, 12.0)], false);
                s(
                    &mut stroke,
                    &[(17.0, 8.0), (21.0, 12.0), (17.0, 16.0)],
                    false,
                );
            }
            Shape::None => return,
        }
        cx.painter.path(&Rc::new(fill), None, color);
        cx.painter
            .path(&Rc::new(stroke), Some((2.0 * k, LineCap::Round)), color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_pick_their_shapes() {
        assert_eq!(Shape::for_name("audio-volume-muted"), Shape::Speaker(None));
        assert_eq!(
            Shape::for_name("audio-volume-medium"),
            Shape::Speaker(Some(2))
        );
        assert_eq!(
            Shape::for_name("microphone-sensitivity-muted"),
            Shape::Microphone { muted: true }
        );
        assert_eq!(Shape::for_name("display-brightness"), Shape::Sun);
        assert_eq!(Shape::for_name("media-playback-pause"), Shape::Pause);
        assert_eq!(Shape::for_name("firefox"), Shape::None);
    }
}
