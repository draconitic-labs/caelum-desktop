//! The on-screen display: the short-lived bubble that shows a volume,
//! microphone, brightness or media change, as Plasma's does.
//!
//! A widget calls [`WidgetCx::show_osd`](crate::widget::WidgetCx::show_osd).
//! The shell keeps at most one OSD surface. A repeated key press replaces
//! its content in place and restarts its timeout; the surface is reopened
//! only when the content needs a different size. It hides
//! [`TIMEOUT`] after the last change. The OSD is an overlay layer surface
//! that takes no pointer or keyboard input, centred near the bottom of the
//! output above the panel.

use crate::theme::{color, pt_to_px};
use crate::widget::Msg;
use caelum_config::Theme as Palette;
use std::time::Duration;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

/// How long an OSD stays after its last change (Plasma's default).
pub const TIMEOUT: Duration = Duration::from_millis(1800);

/// Distance from the bottom of the usable area (above the panel).
const BOTTOM_MARGIN: i32 = 48;

/// What the OSD shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Osd {
    /// A freedesktop icon name: `audio-volume-high`, `audio-volume-muted`,
    /// `microphone-sensitivity-medium`, `display-brightness`,
    /// `media-playback-start`, ...
    pub icon: String,
    pub content: OsdContent,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OsdContent {
    /// A bar with the value as a percentage of 100, which may run up to
    /// `max` (volume above 100%).
    Level { percent: u32, max: u32 },
    /// A line of text ("Microphone muted", a track title).
    Text(String),
}

impl Osd {
    /// A level from 0 to 100 percent.
    pub fn level(icon: impl Into<String>, percent: u32) -> Osd {
        Osd {
            icon: icon.into(),
            content: OsdContent::Level { percent, max: 100 },
        }
    }

    /// A level that may go past 100 percent, up to `max` (the volume
    /// widget's "raise maximum volume" setting).
    pub fn level_up_to(icon: impl Into<String>, percent: u32, max: u32) -> Osd {
        Osd {
            icon: icon.into(),
            content: OsdContent::Level {
                percent: percent.min(max),
                max: max.max(1),
            },
        }
    }

    pub fn text(icon: impl Into<String>, text: impl Into<String>) -> Osd {
        Osd {
            icon: icon.into(),
            content: OsdContent::Text(text.into()),
        }
    }

    /// The surface size in logical pixels: Plasma's 15 grid units wide at
    /// least (a grid unit is a line of text), wider for long text, up to
    /// `max_width`.
    pub fn size(&self, palette: &Palette, max_width: f32) -> (f32, f32) {
        let font = pt_to_px(palette.font_size);
        let grid = (font * 1.36).round();
        let min = grid * 15.0 + 2.0 * PADDING;
        let w = match &self.content {
            OsdContent::Level { .. } => min,
            // An over-estimate of the advance width (Noto Sans averages
            // about 0.55 em), so long titles are not cut.
            OsdContent::Text(t) => {
                (ICON + 3.0 * PADDING + t.chars().count() as f32 * font * 0.6).max(min)
            }
        };
        (w.min(max_width).round(), (ICON + 2.0 * PADDING).round())
    }
}

const ICON: f32 = 32.0;
const PADDING: f32 = 12.0;

/// The OSD surface.
pub fn options(output: Option<&str>, (w, h): (f32, f32)) -> WindowOptions {
    let layer = LayerOptions::new(Layer::Overlay, Anchor::BOTTOM)
        .margin([0, 0, BOTTOM_MARGIN, 0])
        .namespace("caelum-osd");
    let mut o = WindowOptions::new("caelum-osd")
        .size(w, h)
        .layer(layer)
        .transparent(true)
        .click_through(true);
    o.output = output.map(str::to_owned);
    o
}

/// The OSD's content: a rounded card with the icon, then the bar and the
/// percentage, or the text.
pub fn view(osd: &Osd, palette: &Palette) -> Element<Msg> {
    let fg = color(palette.text);
    let body: Element<Msg> = match &osd.content {
        OsdContent::Level { percent, max } => {
            let fraction = *percent as f32 / *max as f32;
            let accent = color(palette.accent);
            let track = fg.with_alpha(0.2);
            let bar = Canvas::new(move |cx, s| {
                let h = 6.0;
                let y = ((s.h - h) / 2.0).round();
                cx.painter
                    .fill(Rect::new(0.0, y, s.w, h), Radii::all(h / 2.0), track);
                cx.painter.fill(
                    Rect::new(0.0, y, (s.w * fraction).round(), h),
                    Radii::all(h / 2.0),
                    accent,
                );
            })
            .height(ICON)
            .fill_width();
            // The label keeps the width of "100%" so the bar does not jump.
            let label = text(format!("{percent}%")).color(fg).align(TextAlign::End);
            row![
                bar,
                Element::new(label).width(pt_to_px(palette.font_size) * 2.8)
            ]
            .gap(PADDING)
            .align(Align::Center)
            .fill_width()
        }
        OsdContent::Text(t) => Element::new(
            text(t.clone())
                .color(fg)
                .size(pt_to_px(palette.font_size) * 1.2),
        )
        .fill_width(),
    };
    let content = row![crate::glyphs::icon(&osd.icon, ICON, fg), body]
        .gap(PADDING)
        .align(Align::Center);
    let card = container(content)
        .padding(PADDING)
        .background(color(palette.window))
        .border(1.0, fg.with_alpha(0.15))
        .radius(palette.corner_radius)
        .clip(true);
    Element::new(card).fill()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_keep_one_size_and_text_grows_to_a_limit() {
        let p = Palette::default();
        let a = Osd::level("audio-volume-high", 40).size(&p, 960.0);
        assert_eq!(
            a,
            Osd::level("audio-volume-low", 5).size(&p, 960.0),
            "a key press can replace the content in place"
        );
        assert!(a.0 >= 270.0 && a.1 == 56.0);
        let long = Osd::text("media-playback-start", "x".repeat(200)).size(&p, 960.0);
        assert_eq!(long.0, 960.0);
        assert_eq!(
            Osd::level_up_to("audio-volume-high", 180, 150).content,
            OsdContent::Level {
                percent: 150,
                max: 150
            }
        );
    }

    #[test]
    fn the_surface_takes_no_input_and_sits_above_the_panel() {
        let o = options(Some("DP-3"), (300.0, 56.0));
        let wisp::SurfaceRole::Layer(l) = &o.role else {
            panic!()
        };
        assert_eq!(
            (l.layer, l.anchor, l.exclusive_zone, l.keyboard),
            (Layer::Overlay, Anchor::BOTTOM, 0, KeyboardMode::None)
        );
        assert!(o.click_through && o.transparent);
    }
}
