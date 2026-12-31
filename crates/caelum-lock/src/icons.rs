//! The few icons the greeter draws (`user-identity`, `go-next`,
//! `system-suspend`, ...), from the configured icon theme, rasterised and
//! tinted with the text colour as Kirigami tints monochrome icons.

use std::path::{Path, PathBuf};
use wisp::image::Image;

/// The icon file for `name` drawn at `px`: the theme, then Breeze and
/// hicolor (`<context>/<size>/name.svg` as Breeze lays it out, or
/// `<size>x<size>/<context>/name.svg`).
pub fn find(theme: &str, name: &str, px: u32) -> Option<PathBuf> {
    let mut bases = vec![caelum_config::paths::data_home().join("icons")];
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty());
    for d in sys
        .as_deref()
        .unwrap_or("/usr/local/share:/usr/share")
        .split(':')
        .filter(|s| !s.is_empty())
    {
        bases.push(Path::new(d).join("icons"));
    }
    let themes = [theme, "breeze-dark", "breeze", "hicolor"];
    const CONTEXTS: [&str; 6] = ["actions", "places", "status", "devices", "apps", "applets"];
    // The drawn size nearest `px` first (Breeze draws small sizes with
    // other detail), larger on ties, then the scalable one.
    let mut sizes: Vec<String> = [16u32, 22, 24, 32, 48, 64]
        .iter()
        .map(u32::to_string)
        .collect();
    sizes.sort_by_key(|s| {
        let v: u32 = s.parse().unwrap_or(0);
        (v.abs_diff(px), u32::MAX - v)
    });
    sizes.push("scalable".into());
    for t in themes.iter().filter(|t| !t.is_empty()) {
        for base in &bases {
            let root = base.join(t);
            if !root.is_dir() {
                continue;
            }
            for size in &sizes {
                for ctx in CONTEXTS {
                    for p in [
                        root.join(ctx).join(size).join(format!("{name}.svg")),
                        root.join(format!("{size}x{size}"))
                            .join(ctx)
                            .join(format!("{name}.svg")),
                    ] {
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    None
}

/// `name` at `px` device pixels, every pixel tinted `color` (alpha kept).
pub fn load(theme: &str, name: &str, px: u32, color: wisp::Color) -> Option<Image> {
    let path = find(theme, name, px)?;
    let text = std::fs::read_to_string(&path).ok()?;
    rasterize(&text, px.clamp(1, 1024), color)
}

fn rasterize(svg: &str, px: u32, color: wisp::Color) -> Option<Image> {
    use resvg::{tiny_skia, usvg};
    let tree =
        usvg::Tree::from_str(svg, &usvg::Options::default(), &usvg::Resolvers::default()).ok()?;
    let size = tree.size();
    let k = px as f32 / size.width().max(size.height());
    let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
    let (dx, dy) = (
        (px as f32 - size.width() * k) / 2.0,
        (px as f32 - size.height() * k) / 2.0,
    );
    resvg::render(
        &tree,
        tiny_skia::Transform::from_row(k, 0.0, 0.0, k, dx, dy),
        &mut pixmap.as_mut(),
    );
    let tint = |a: u32, c: u8| (u32::from(c) * a * u32::from(color.a) / (255 * 255)) & 0xff;
    let argb = pixmap
        .data()
        .chunks_exact(4)
        .map(|p| {
            let a = u32::from(p[3]);
            (a * u32::from(color.a) / 255) << 24
                | tint(a, color.r) << 16
                | tint(a, color.g) << 8
                | tint(a, color.b)
        })
        .collect();
    Some(Image::from_premul(px, px, argb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_and_tints() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 4 4"><rect x="0" y="0" width="2" height="4" fill="black"/></svg>"#;
        let img = rasterize(svg, 8, wisp::Color::rgb(252, 252, 252)).unwrap();
        assert_eq!((img.width(), img.height()), (8, 8));
        assert_eq!(img.pixels()[0], 0xfffc_fcfc, "covered: the tint, opaque");
        assert_eq!(img.pixels()[7], 0, "uncovered: transparent");
    }
}
