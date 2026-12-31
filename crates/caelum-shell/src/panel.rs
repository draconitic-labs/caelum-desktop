//! The panel window: a layer surface along one edge that reserves its
//! thickness (the exclusive zone), on the `top` layer as Plasma's panel is:
//! above ordinary windows, below fullscreen ones and the lock screen.

use caelum_config::{Edge, Panel};
use wisp::{Anchor, KeyboardMode, Layer, LayerOptions, WindowOptions};

/// How far a floating panel stands off the screen edges, in logical pixels.
pub const FLOAT_GAP: i32 = 8;

pub fn panel_options(p: &Panel) -> WindowOptions {
    let t = p.thickness as f32;
    let (edges, w, h) = match p.edge {
        Edge::Bottom => (Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT, 0.0, t),
        Edge::Top => (Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, 0.0, t),
        Edge::Left => (Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, t, 0.0),
        Edge::Right => (Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM, t, 0.0),
    };
    let gap = if p.floating { FLOAT_GAP } else { 0 };
    let layer = LayerOptions::new(Layer::Top, edges)
        .exclusive_zone(p.thickness as i32)
        .margin([gap; 4])
        .keyboard(KeyboardMode::None)
        .namespace("caelum-panel");
    let mut o = WindowOptions::new("caelum-panel")
        .size(w, h)
        .layer(layer)
        .transparent(p.floating);
    o.output.clone_from(&p.output);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bottom_panel_reserves_its_thickness_across_the_bottom() {
        let p = Panel {
            thickness: 46,
            output: Some("DP-3".into()),
            ..Panel::default()
        };
        let o = panel_options(&p);
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!("not a layer surface")
        };
        assert_eq!(
            (l.layer, l.anchor, l.exclusive_zone, l.margin, l.keyboard),
            (
                Layer::Top,
                Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                46,
                [0; 4],
                KeyboardMode::None
            )
        );
        assert_eq!(
            (o.size.w, o.size.h, o.output.as_deref(), o.transparent),
            (0.0, 46.0, Some("DP-3"), false)
        );
        let o = panel_options(&Panel {
            edge: Edge::Left,
            floating: true,
            thickness: 40,
            ..Panel::default()
        });
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!()
        };
        assert_eq!(
            (l.anchor, l.margin, o.size.w, o.transparent),
            (
                Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
                [FLOAT_GAP; 4],
                40.0,
                true
            )
        );
    }
}
