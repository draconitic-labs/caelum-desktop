//! The configured colours as a wisp theme.

use caelum_config::Color as C;
use wisp::Color;
use wisp::ui::Theme;

fn c(x: C) -> Color {
    Color::rgba(x.r, x.g, x.b, x.a)
}

/// Relative luminance in 0..=255, good enough to tell dark from light.
fn luma(x: C) -> u32 {
    (u32::from(x.r) * 299 + u32::from(x.g) * 587 + u32::from(x.b) * 114) / 1000
}

/// wisp's theme with Caelum's colours, font size and corner radius.
pub fn wisp_theme(t: &caelum_config::Theme) -> Theme {
    let dark = luma(t.window) < 128;
    let base = if dark { Theme::dark() } else { Theme::light() };
    Theme {
        dark,
        background: c(t.window),
        surface: c(t.view),
        muted: c(t.button),
        text: c(t.text),
        text_muted: c(t.text_inactive),
        primary: c(t.accent),
        on_primary: c(t.selection_text),
        danger: c(t.negative),
        success: c(t.positive),
        focus: c(t.accent).with_alpha(0.55),
        selection: c(t.selection).with_alpha(0.35),
        radius: (t.corner_radius * 0.75).max(2.0),
        // Points to logical pixels at 96 dpi.
        font_size: (t.font_size * 96.0 / 72.0).round(),
        ..base
    }
}

/// The theme of `caelum.toml`, read without creating or importing anything
/// (the session does that); the default theme when the file is missing or
/// does not parse.
pub fn load() -> Theme {
    let path = caelum_config::paths::config_file();
    let theme = match caelum_config::Config::load_from(&path) {
        Ok(c) => c.theme,
        Err(e) => {
            if path.exists() {
                eprintln!("{e}; using the default theme");
            }
            caelum_config::Theme::default()
        }
    };
    wisp_theme(&theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breeze_dark_is_dark() {
        let t = wisp_theme(&caelum_config::Theme::default());
        assert!(t.dark);
        assert_eq!(t.background, Color::rgb(32, 35, 38));
        assert_eq!(t.primary, Color::rgb(61, 174, 233));
        assert_eq!(t.font_size, 13.0);
    }
}
