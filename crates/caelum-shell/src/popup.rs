//! Popups: an overlay layer surface placed against the widget that opened
//! it, over an invisible catcher surface that closes it on an outside click.
//!
//! The catcher is anchored to every edge with exclusive zone 0, so the
//! compositor keeps it out of the panel's exclusive zone: clicks on the
//! panel still reach the panel (another widget's popup opens in place of
//! this one, the same widget's closes it). The popup takes the keyboard so
//! Escape closes it and a launcher can be typed into.

use caelum_config::Edge;
use std::cell::Cell;
use std::rc::Rc;
use wisp::ui::{Constraints, Element, LayoutCx, PaintCx, Widget};
use wisp::{Anchor, KeyboardMode, Layer, LayerOptions, Point, Rect, Size, WindowOptions};

/// Where a popup of length `len` starts along a panel of length `total`:
/// centred on `center`, but never past either end (proved in
/// `proofs/Shell.lean`: `popup_on_screen`,
/// `popup_covers_anchor_when_room`).
pub fn place(center: f32, len: f32, total: f32) -> f32 {
    (center - len / 2.0).min(total - len).max(0.0)
}

/// The popup window for a widget painted at `anchor` (panel coordinates)
/// in a panel of size `panel` on `edge`.
pub fn popup_options(
    edge: Edge,
    output: Option<&str>,
    anchor: Rect,
    panel: Size,
    (w, h): (f32, f32),
) -> WindowOptions {
    let along_x = || place(anchor.x + anchor.w / 2.0, w, panel.w).round() as i32;
    let along_y = || place(anchor.y + anchor.h / 2.0, h, panel.h).round() as i32;
    let (edges, margin) = match edge {
        Edge::Bottom => (Anchor::BOTTOM | Anchor::LEFT, [0, 0, 0, along_x()]),
        Edge::Top => (Anchor::TOP | Anchor::LEFT, [0, 0, 0, along_x()]),
        Edge::Left => (Anchor::LEFT | Anchor::TOP, [along_y(), 0, 0, 0]),
        Edge::Right => (Anchor::RIGHT | Anchor::TOP, [along_y(), 0, 0, 0]),
    };
    let layer = LayerOptions::new(Layer::Overlay, edges)
        .margin(margin)
        .keyboard(KeyboardMode::Exclusive)
        .namespace("caelum-popup");
    let mut o = WindowOptions::new("caelum-popup")
        .size(w, h)
        .layer(layer)
        .transparent(true);
    o.output = output.map(str::to_owned);
    o
}

/// The invisible surface behind a popup that catches outside clicks.
pub fn catcher_options(output: Option<&str>) -> WindowOptions {
    let layer = LayerOptions::new(Layer::Overlay, Anchor::ALL).namespace("caelum-catcher");
    let mut o = WindowOptions::new("caelum-catcher")
        .layer(layer)
        .invisible(true);
    o.output = output.map(str::to_owned);
    o
}

/// Wraps an element and records where it was last painted, in window
/// coordinates. wisp records the whole display list on every paint, so the
/// rectangle is current whenever the user can click.
pub struct Probe<M> {
    child: [Element<M>; 1],
    rect: Rc<Cell<Rect>>,
}

impl<M: 'static> Probe<M> {
    /// The probe takes the child's width and height lengths, so wrapping
    /// changes nothing about layout.
    pub fn wrap(child: Element<M>, rect: Rc<Cell<Rect>>) -> Element<M> {
        let (w, h) = (child.width, child.height);
        Element::new(Probe {
            child: [child],
            rect,
        })
        .width(w)
        .height(h)
    }
}

impl<M> Widget<M> for Probe<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        self.rect
            .set(Rect::from_origin_size(cx.painter.origin(), size));
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popups_stay_on_screen_and_centre_when_there_is_room() {
        assert_eq!(place(960.0, 300.0, 1920.0), 810.0);
        assert_eq!(place(20.0, 300.0, 1920.0), 0.0);
        assert_eq!(place(1900.0, 300.0, 1920.0), 1620.0);
        assert_eq!(
            place(100.0, 3000.0, 1920.0),
            0.0,
            "wider than the panel: start at the edge"
        );
        for c in (0..1920).step_by(37) {
            let x = place(c as f32, 647.0, 1920.0);
            assert!(x >= 0.0 && x + 647.0 <= 1920.0);
            assert!(x <= c as f32 && c as f32 <= x + 647.0, "covers its anchor");
        }
    }

    #[test]
    fn a_bottom_panel_popup_sits_on_the_panel_edge() {
        let o = popup_options(
            Edge::Bottom,
            Some("DP-3"),
            Rect::new(100.0, 0.0, 40.0, 46.0),
            Size::new(1920.0, 46.0),
            (300.0, 200.0),
        );
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!("not a layer surface")
        };
        assert_eq!(
            (l.layer, l.anchor, l.margin, l.keyboard),
            (
                Layer::Overlay,
                Anchor::BOTTOM | Anchor::LEFT,
                [0, 0, 0, 0],
                KeyboardMode::Exclusive
            )
        );
        assert_eq!(
            (o.size, o.output.as_deref(), o.transparent),
            (Size::new(300.0, 200.0), Some("DP-3"), true)
        );
        let o = popup_options(
            Edge::Right,
            None,
            Rect::new(0.0, 500.0, 46.0, 40.0),
            Size::new(46.0, 1080.0),
            (300.0, 200.0),
        );
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!()
        };
        assert_eq!(
            (l.anchor, l.margin),
            (Anchor::RIGHT | Anchor::TOP, [420, 0, 0, 0])
        );
    }
}
