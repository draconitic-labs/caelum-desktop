//! Panel tooltips, as Plasma shows an applet's `ToolTipArea`: wisp decides
//! when one shows (`Element::tooltip`, with Plasma's 700 ms delay, its
//! keep-alive between items and its 200 ms linger); the shell shows it
//! beside the panel, centred on the item and kept on the panel's length
//! (`popup::place`), as Plasma's `ToolTipDialog` places it.
//!
//! The box is drawn in a click-through, transparent overlay strip along the
//! panel's edge, as deep as the tallest tooltip, so moving from item to item
//! moves and redraws the box (wisp damages only what changed) without a new
//! surface. The strip is open only while a tooltip shows.

use crate::popup::place;
use crate::widget::Msg;
use caelum_config::Edge;
use std::time::Duration;
use wisp::ui::Tooltip;
use wisp::ui::{Constraints, Element, LayoutCx, Widget};
use wisp::{Anchor, Layer, LayerOptions, Point, Rect, Size, WindowOptions};

/// The tooltip delay from `plasmarc` (`[PlasmaToolTips] Delay`, in ms;
/// 0 or less turns tooltips off), Plasma's 700 ms when unset.
pub fn delay() -> Option<Duration> {
    let rc = caelum_config::kconfig::KConfig::open(
        &caelum_config::paths::config_home().join("plasmarc"),
    );
    delay_from(rc.get(&["PlasmaToolTips"], "Delay"))
}

fn delay_from(v: Option<&str>) -> Option<Duration> {
    match v.and_then(|v| v.trim().parse::<i64>().ok()) {
        Some(ms) if ms <= 0 => None,
        Some(ms) => Some(Duration::from_millis(ms as u64)),
        None => Some(wisp::ui::tooltip::DEFAULT_DELAY),
    }
}

/// How deep the strip is: room for the tallest tooltip wisp draws (a
/// three-line title at 1.15 × the font and eight lines of text, with
/// padding), or, beside a vertical panel, for the widest.
pub fn strip_depth(edge: Edge, font_px: f32) -> f32 {
    match edge {
        Edge::Top | Edge::Bottom => (font_px * 1.3 * (3.0 * 1.15 + 8.0) + 24.0).ceil(),
        Edge::Left | Edge::Right => (font_px * 26.0 + 24.0).ceil(),
    }
}

/// The strip beside a panel on `edge`: anchored to that edge and both ends,
/// with exclusive zone 0 so the compositor keeps it out of the panel's
/// zone, and taking no input.
pub fn strip_options(edge: Edge, output: Option<&str>, depth: f32) -> WindowOptions {
    let (anchor, size) = match edge {
        Edge::Bottom => (Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT, (0.0, depth)),
        Edge::Top => (Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0.0, depth)),
        Edge::Left => (Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, (depth, 0.0)),
        Edge::Right => (Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM, (depth, 0.0)),
    };
    let layer = LayerOptions::new(Layer::Overlay, anchor).namespace("caelum-tooltip");
    let mut o = WindowOptions::new("caelum-tooltip")
        .size(size.0, size.1)
        .layer(layer)
        .transparent(true)
        .click_through(true);
    o.output = output.map(str::to_owned);
    o
}

/// Where along the panel the item's centre is, from its rectangle in the
/// panel's coordinates.
pub fn centre(edge: Edge, anchor: Rect) -> f32 {
    match edge {
        Edge::Top | Edge::Bottom => anchor.x + anchor.w / 2.0,
        Edge::Left | Edge::Right => anchor.y + anchor.h / 2.0,
    }
}

/// The strip's content: the tooltip's box against the panel, centred on
/// `centre` along it.
pub fn view(tip: &Tooltip, edge: Edge, centre: f32) -> Element<Msg> {
    Element::new(Placed {
        child: [wisp::ui::tooltip::tooltip_box(tip)],
        edge,
        centre,
    })
    .fill()
}

struct Placed {
    child: [Element<Msg>; 1],
    edge: Edge,
    centre: f32,
}

impl Widget<Msg> for Placed {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let size = bc.max;
        let s = self.child[0].layout(
            cx,
            Constraints {
                min: Size::ZERO,
                max: size,
            },
        );
        let at = match self.edge {
            Edge::Bottom => Point::new(place(self.centre, s.w, size.w), size.h - s.h),
            Edge::Top => Point::new(place(self.centre, s.w, size.w), 0.0),
            Edge::Left => Point::new(0.0, place(self.centre, s.h, size.h)),
            Edge::Right => Point::new(size.w - s.w, place(self.centre, s.h, size.h)),
        };
        self.child[0].set_pos(Point::new(at.x.round(), at.y.round()));
        size
    }
    fn children(&self) -> &[Element<Msg>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<Msg>] {
        &mut self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_follows_plasmarc() {
        assert_eq!(delay_from(None), Some(Duration::from_millis(700)));
        assert_eq!(delay_from(Some("250")), Some(Duration::from_millis(250)));
        assert_eq!(delay_from(Some("0")), None, "0 turns tooltips off");
        assert_eq!(delay_from(Some("-1")), None);
        assert_eq!(delay_from(Some("soon")), Some(Duration::from_millis(700)));
    }

    #[test]
    fn the_strip_runs_along_the_panel_and_takes_no_input() {
        let o = strip_options(Edge::Bottom, Some("DP-3"), 220.0);
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!("not a layer surface")
        };
        assert_eq!(l.anchor, Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        assert_eq!(l.exclusive_zone, 0, "kept out of the panel's zone");
        assert!(o.click_through && o.transparent);
        assert_eq!(o.size.h, 220.0);
        assert!(strip_depth(Edge::Bottom, 13.33) > 13.33 * 1.3 * 11.0);
        assert_eq!(
            centre(Edge::Bottom, Rect::new(100.0, 0.0, 40.0, 46.0)),
            120.0
        );
        assert_eq!(centre(Edge::Left, Rect::new(0.0, 100.0, 46.0, 40.0)), 120.0);
    }
}
