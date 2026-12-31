//! The user's theme (`caelum_config::Theme`, imported from Plasma) as
//! wisp's theme, and the font family handed to wisp.

use caelum_config::{Color as ConfigColor, Theme as Palette};
use wisp::Color;

pub fn color(c: ConfigColor) -> Color {
    Color::rgba(c.r, c.g, c.b, c.a)
}

/// Points to logical pixels (Plasma sizes fonts in points at 96 dpi).
pub fn pt_to_px(pt: f32) -> f32 {
    pt * 96.0 / 72.0
}

/// wisp's theme for the shell's windows. `background` is the panel colour,
/// since the panel is the only opaque window (popups paint their own
/// rounded card on a transparent window).
pub fn wisp_theme(p: &Palette, background: ConfigColor) -> wisp::ui::Theme {
    let text = color(p.text);
    wisp::ui::Theme {
        dark: true,
        background: color(background),
        surface: color(p.window),
        muted: color(p.button),
        border: text.with_alpha(0.18),
        text,
        text_muted: color(p.text_inactive),
        primary: color(p.accent),
        on_primary: color(p.selection_text),
        danger: color(p.negative),
        on_danger: color(p.selection_text),
        success: color(p.positive),
        focus: color(p.accent).with_alpha(0.6),
        selection: color(p.selection),
        radius: p.corner_radius,
        font_size: pt_to_px(p.font_size),
        spacing: 8.0,
    }
}

/// Points wisp at the theme's font families. Must run before wisp starts
/// (it reads the environment once, when it loads fonts) and before any
/// other thread exists.
pub fn export_fonts(p: &Palette) {
    for (var, family) in [
        ("WISP_FONT_FAMILY", &p.font),
        ("WISP_MONO_FAMILY", &p.monospace_font),
    ] {
        if !family.is_empty() && std::env::var_os(var).is_none() {
            // SAFETY: called at the top of `main`, before the shell starts
            // any thread, so nothing reads the environment concurrently.
            unsafe { std::env::set_var(var, family) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_palette_maps_across() {
        let p = Palette::default();
        let t = wisp_theme(&p, ConfigColor::rgb(0, 0, 0));
        assert_eq!(t.background, Color::BLACK);
        assert_eq!(t.primary, color(p.accent));
        assert_eq!(t.font_size, pt_to_px(p.font_size));
        assert!((pt_to_px(10.0) - 13.333).abs() < 0.01);
    }
}
