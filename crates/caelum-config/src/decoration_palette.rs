//! KWin's decoration palette (`DecorationPalette`): the title bar colours
//! a colour scheme gives. Shared by the Plasma import (the default title
//! bar, from `kdeglobals`) and Caelum's `server_decoration_palette`
//! protocol (an app's own scheme).
//!
//! The scheme's Header set when it has one (active: `[Colors:Header]`,
//! inactive: `[Colors:Header][Inactive]`, missing keys from
//! `[Colors:Window]`), else the legacy `[WM]` group, else the Window set.
//! Not ported: the `[ColorEffects:Inactive]` state effects (every scheme
//! installed here disables them).

use crate::Color;
use crate::kconfig::{Cascade, KConfig};

/// The decoration's colours for one state (KDecoration's roles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoColors {
    /// `ColorRole::TitleBar`.
    pub bar: Color,
    /// `ColorRole::Foreground`: caption and button glyphs.
    pub font: Color,
    /// `ColorRole::Frame`: mixed into the outline.
    pub frame: Color,
    /// The scheme's text colour (`palette().text()`), mixed into the outline.
    pub text: Color,
    /// `ColorGroup::Warning` foreground: the close button's red.
    pub warning: Color,
}

/// A loaded scheme: the colours for an active and an inactive window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub active: DecoColors,
    pub inactive: DecoColors,
}

/// KColorScheme's built-in defaults for the keys read here.
const WINDOW_BG: Color = Color::rgb(239, 240, 241);
const WINDOW_FG: Color = Color::rgb(35, 38, 41);
const HEADER_BG: Color = Color::rgb(222, 224, 226);
const HEADER_FG: Color = Color::rgb(35, 38, 41);
const NEGATIVE: Color = Color::rgb(218, 68, 83);
const VIEW_FG: Color = Color::rgb(35, 38, 41);
const SELECTION_BG: Color = Color::rgb(61, 174, 233);
const SELECTION_FG: Color = Color::rgb(255, 255, 255);
/// `DecorationPalette`'s default warning colour for `[WM]` schemes.
const LEGACY_WARNING: Color = Color::rgb(237, 21, 2);

impl Palette {
    /// Reads a scheme file as KWin's `DecorationPalette::update` does.
    pub fn from_scheme(cfg: &KConfig) -> Palette {
        Palette::read(|g, k| cfg.get(g, k), |g| cfg.group(g).is_some())
    }

    /// Reads a cascaded config (`kdeglobals`) the same way.
    pub fn from_cascade(cfg: &Cascade) -> Palette {
        Palette::read(
            |g, k| cfg.get(g, k),
            |g| cfg.0.iter().any(|c| c.group(g).is_some()),
        )
    }

    /// Whether `cfg` holds any of the groups [`Palette::from_cascade`]
    /// reads (else it gives KColorScheme's built-in light colours).
    pub fn in_cascade(cfg: &Cascade) -> bool {
        ["Colors:Header", "WM", "Colors:Window"]
            .iter()
            .any(|g| cfg.0.iter().any(|c| c.group(&[g]).is_some()))
    }

    fn read<'a>(
        lookup: impl Fn(&[&str], &str) -> Option<&'a str>,
        has: impl Fn(&[&str]) -> bool,
    ) -> Palette {
        let get = |group: &[&str], key: &str| lookup(group, key).and_then(Color::from_kde);
        // `palette().text()`: the View set's normal foreground, active.
        let text = get(&["Colors:View"], "ForegroundNormal").unwrap_or(VIEW_FG);
        // `KColorScheme(state, set)`: the set's group, or its `[Inactive]`
        // subgroup when inactive and present; missing keys from `defaults`.
        let set = |name: &str, inactive: bool, key: &str, default: Color| {
            let sub = [name, "Inactive"];
            let group: &[&str] = if inactive && has(&sub) {
                &sub
            } else {
                &sub[..1]
            };
            get(group, key).unwrap_or(default)
        };
        if has(&["Colors:Header"]) {
            // The Header set's defaults are the Window set's values.
            let wbg = get(&["Colors:Window"], "BackgroundNormal").unwrap_or(HEADER_BG);
            let wfg = get(&["Colors:Window"], "ForegroundNormal").unwrap_or(HEADER_FG);
            let wneg = get(&["Colors:Window"], "ForegroundNegative").unwrap_or(NEGATIVE);
            let warning = set("Colors:Header", true, "ForegroundNegative", wneg);
            let state = |inactive: bool| {
                let bg = set("Colors:Header", inactive, "BackgroundNormal", wbg);
                DecoColors {
                    bar: bg,
                    font: set("Colors:Header", inactive, "ForegroundNormal", wfg),
                    frame: bg,
                    text,
                    warning,
                }
            };
            return Palette {
                active: state(false),
                inactive: state(true),
            };
        }
        if !has(&["WM"]) {
            let warning = set("Colors:Window", true, "ForegroundNegative", NEGATIVE);
            let state = |inactive: bool| {
                let bg = set("Colors:Window", inactive, "BackgroundNormal", WINDOW_BG);
                DecoColors {
                    bar: bg,
                    font: set("Colors:Window", inactive, "ForegroundNormal", WINDOW_FG),
                    frame: bg,
                    text,
                    warning,
                }
            };
            return Palette {
                active: state(false),
                inactive: state(true),
            };
        }
        // The legacy `[WM]` colours, with `DecorationPalette`'s fallbacks:
        // the palette's highlight colours, and for the inactive title bar
        // an unset (black) colour.
        let wm = |key: &str| get(&["WM"], key);
        let window_bg = get(&["Colors:Window"], "BackgroundNormal").unwrap_or(WINDOW_BG);
        let highlight = get(&["Colors:Selection"], "BackgroundNormal").unwrap_or(SELECTION_BG);
        let highlighted_text =
            get(&["Colors:Selection"], "ForegroundNormal").unwrap_or(SELECTION_FG);
        let frame = wm("frame").unwrap_or(window_bg);
        let active_fg = wm("activeForeground").unwrap_or(highlighted_text);
        let warning = get(&["Colors:Window"], "ForegroundNegative").unwrap_or(LEGACY_WARNING);
        Palette {
            active: DecoColors {
                bar: wm("activeBackground").unwrap_or(highlight),
                font: active_fg,
                frame,
                text,
                warning,
            },
            inactive: DecoColors {
                bar: wm("inactiveBackground").unwrap_or(Color::BLACK),
                font: wm("inactiveForeground").unwrap_or_else(|| darker(active_fg)),
                frame: wm("inactiveFrame").unwrap_or(frame),
                text,
                warning,
            },
        }
    }
}

/// `QColor::darker()` (factor 200): half the HSV value, which scales the
/// three channels alike.
fn darker(c: Color) -> Color {
    let half = |v: u8| u16::from(v).div_ceil(2) as u8;
    Color::rgba(half(c.r), half(c.g), half(c.b), c.a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_scheme_uses_header_colours() {
        let cfg = KConfig::parse(
            "[Colors:Window]\nBackgroundNormal=10,10,10\nForegroundNormal=200,200,200\n\
             [Colors:Header]\nBackgroundNormal=0,0,0\nForegroundNormal=61,174,233\n\
             [Colors:Header][Inactive]\nBackgroundNormal=5,5,5\n\
             [Colors:View]\nForegroundNormal=250,250,250\n\
             [WM]\nactiveBackground=1,2,3\n",
        );
        let p = Palette::from_scheme(&cfg);
        assert_eq!(p.active.bar, Color::rgb(0, 0, 0));
        assert_eq!(p.active.font, Color::rgb(61, 174, 233));
        assert_eq!(p.inactive.bar, Color::rgb(5, 5, 5));
        // A key missing from [Colors:Header][Inactive] falls back to the
        // Window set, not to [Colors:Header] (KColorScheme's defaults).
        assert_eq!(p.inactive.font, Color::rgb(200, 200, 200));
        assert_eq!(p.active.text, Color::rgb(250, 250, 250));
        assert_eq!(p.active.warning, NEGATIVE);
    }

    #[test]
    fn legacy_wm_scheme() {
        let cfg = KConfig::parse(
            "[Colors:Window]\nBackgroundNormal=239,240,241\n\
             [WM]\nactiveBackground=71,80,87\nactiveForeground=252,252,252\ninactiveBackground=239,240,241\n",
        );
        let p = Palette::from_scheme(&cfg);
        assert_eq!(p.active.bar, Color::rgb(71, 80, 87));
        assert_eq!(p.inactive.bar, Color::rgb(239, 240, 241));
        assert_eq!(p.inactive.font, Color::rgb(126, 126, 126));
        assert_eq!(p.active.frame, Color::rgb(239, 240, 241));
        assert_eq!(p.active.warning, LEGACY_WARNING);
    }

    #[test]
    fn window_set_without_header_or_wm() {
        let cfg = KConfig::parse("[Colors:Window]\nBackgroundNormal=1,1,1\n");
        let p = Palette::from_scheme(&cfg);
        assert_eq!(p.active.bar, Color::rgb(1, 1, 1));
        assert_eq!(p.active.font, WINDOW_FG);
    }

    #[test]
    fn cascade_reads_the_first_file_with_the_key() {
        let cfg = Cascade(vec![
            KConfig::parse("[Colors:Header]\nBackgroundNormal=41,44,48\n"),
            KConfig::parse(
                "[Colors:Header][Inactive]\nBackgroundNormal=32,35,38\n[WM]\nactiveBackground=39,44,49\n",
            ),
        ]);
        assert!(Palette::in_cascade(&cfg));
        let p = Palette::from_cascade(&cfg);
        assert_eq!(p.active.bar, Color::rgb(41, 44, 48));
        assert_eq!(p.inactive.bar, Color::rgb(32, 35, 38));
        assert!(!Palette::in_cascade(&Cascade(vec![KConfig::parse(
            "[General]\nfont=x\n"
        )])));
    }
}
