//! The overview's desktops, as KWin 6.8's Overview effect shows them.
//!
//! - The desktop bar (`DesktopBar.qml`) across the top of the overview
//!   (Meta+W): a thumbnail of each desktop (its windows, drawn from their
//!   textures, over nothing), its name under it, and a "+" button that adds
//!   a desktop. The current desktop is highlighted, a hovered one half so;
//!   a click switches to the desktop (to the current one, closes).
//! - The desktop grid (Meta+G, `Main.qml`'s grid mode): every desktop,
//!   its wallpaper and its windows laid out as the overview lays out one
//!   desktop's, the output scaled into a grid of `desktop_rows` rows. A
//!   click on a window activates it, on a desktop switches to it; both
//!   close the grid.
//!
//! The window view (Present Windows) has neither, as in KWin.

use std::cell::RefCell;
use std::collections::HashMap;

use caelum_config::{Color, Theme};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Scale};

use super::WmData;
use super::render::premul;
use super::thumb::{Thumb, ThumbPrograms};
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration::{Text, paint, upload};

/// Kirigami's units at the default font (as `overview_search`).
const GRID: f64 = 18.0;
const SMALL: f64 = 4.0;
const LARGE: f64 = 8.0;
/// A thumbnail's height (`desktopHeight`, five grid units).
const THUMB_H: f64 = 5.0 * GRID;
/// The bar's height: a thumbnail, its name, small spacings around.
pub const BAR_H: f64 = THUMB_H + GRID + 4.0 * SMALL;
/// What the search field and the windows leave above them for the bar
/// (the field's row starts a large spacing under it, the field is centred
/// in the row).
pub const BAR_ROOM: f64 = BAR_H + SMALL;
/// The highlight around a thumbnail (`highlightThickness`).
const HIGHLIGHT: f64 = SMALL;
/// `Kirigami.Units.cornerRadius`.
const RADIUS: f32 = 5.0;
/// The "+" button's icon.
pub const ICON: i32 = 22;
/// KWin's `VirtualDesktopManager::maximum`.
pub const MAX_DESKTOPS: u32 = 20;
/// The search field's row under the bar (`topBar`: the field and a large
/// spacing), as the grid's heaps leave room for it.
const TOP_BAR: f64 = 34.0 + LARGE;

/// What a press on the desktops can hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Desktop(u32),
    Add,
}

/// A desktop in the bar (its thumbnail) or the grid (its cell): where
/// the output is drawn for it and at what scale.
pub struct Cell {
    pub output: Output,
    pub index: u32,
    pub rect: Rectangle<f64, Logical>,
    pub scale: f64,
}

/// The bar's or the grid's desktops while the overview is open.
#[derive(Default)]
pub struct Desktops {
    pub cells: Vec<Cell>,
    /// The bar's "+" button on each output.
    pub add: Vec<(Output, Rectangle<f64, Logical>)>,
    pub hovered: Option<Hit>,
    cache: RefCell<Cache>,
}

#[derive(Default)]
struct Cache {
    text: Text,
    buffers: HashMap<Key, MemoryRenderBuffer>,
    strips: Vec<SolidColorBuffer>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    /// A thumbnail's border and highlight: size, how highlighted (0 not,
    /// 1 hovered, 2 current), colours.
    Chrome(i32, i32, u8, [u32; 2], i32),
    Label(String, i32, u32, i32),
    /// The "+" button: size, hovered, enabled, colours.
    Add(i32, i32, bool, bool, [u32; 3], i32),
}

impl Desktops {
    /// What is under `p`.
    pub fn hit(&self, p: Point<f64, Logical>) -> Option<Hit> {
        if self.add.iter().any(|(_, r)| r.contains(p)) {
            return Some(Hit::Add);
        }
        self.cells
            .iter()
            .find(|c| c.rect.contains(p))
            .map(|c| Hit::Desktop(c.index))
    }
}

/// KWin's `DesktopBar` across the top of `out`: `n` thumbnails, then the
/// "+" button, in a centred row; each the output's aspect, five grid
/// units high.
pub fn bar_layout(
    out: Rectangle<f64, Logical>,
    n: u32,
) -> (Vec<Rectangle<f64, Logical>>, Rectangle<f64, Logical>) {
    let dw = THUMB_H * out.size.w / out.size.h.max(1.0);
    let spacing = LARGE + HIGHLIGHT;
    let items = n as f64 + 1.0;
    let content = items * dw + (items - 1.0) * spacing;
    let left = ((out.size.w - content) / 2.0 + HIGHLIGHT).max(HIGHLIGHT);
    let top = (BAR_H - (THUMB_H + GRID)) / 2.0 + HIGHLIGHT;
    let at = |k: f64| {
        Rectangle::new(
            (out.loc.x + left + k * (dw + spacing), out.loc.y + top).into(),
            (dw, THUMB_H).into(),
        )
    };
    ((0..n).map(|i| at(i as f64)).collect(), at(n as f64))
}

/// KWin's desktop grid on `out`: desktop `i` of `n` (laid out as at least
/// two) in `rows` rows, each the output scaled by 0.98 over the grid's
/// larger side and centred in its cell; with that scale.
pub fn grid_layout(
    out: Rectangle<f64, Logical>,
    n: u32,
    rows: u32,
) -> Vec<(Rectangle<f64, Logical>, f64)> {
    let count = n.max(2);
    let rows = rows.clamp(1, count);
    let cols = count.div_ceil(rows);
    let s = 0.98 / rows.max(cols) as f64;
    let (cw, ch) = (out.size.w / cols as f64, out.size.h / rows as f64);
    let (w, h) = (out.size.w * s, out.size.h * s);
    (0..n)
        .map(|i| {
            let (col, row) = ((i % cols) as f64, (i / cols) as f64);
            let loc = (
                out.loc.x + col * cw + (cw - w) / 2.0,
                out.loc.y + row * ch + (ch - h) / 2.0,
            );
            (Rectangle::new(loc.into(), (w, h).into()), s)
        })
        .collect()
}

/// Where a desktop's windows are laid out on `out` before the grid scales
/// it: the overview's heap area, centred (`backgroundArea.sizeAdjust`).
pub fn grid_heap_area(out: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    let (w, h) = (out.size.w as f64, out.size.h as f64);
    let max_w = w - LARGE - 2.0 * GRID;
    let max_h = h - (LARGE + TOP_BAR + BAR_H) - 2.0 * GRID;
    let adjust = (max_w / w).min(max_h / h).clamp(0.1, 1.0);
    let (aw, ah) = (w * adjust, h * adjust);
    Rectangle::new(
        (
            out.loc.x + ((w - aw) / 2.0) as i32,
            out.loc.y + ((h - ah) / 2.0) as i32,
        )
            .into(),
        (aw as i32, ah as i32).into(),
    )
}

/// `rect` (on the output at `out`) where `cell` draws it.
pub fn into_cell(
    rect: Rectangle<f64, Logical>,
    out: Rectangle<f64, Logical>,
    cell: Rectangle<f64, Logical>,
    s: f64,
) -> Rectangle<f64, Logical> {
    Rectangle::new(
        (
            cell.loc.x + (rect.loc.x - out.loc.x) * s,
            cell.loc.y + (rect.loc.y - out.loc.y) * s,
        )
            .into(),
        (rect.size.w * s, rect.size.h * s).into(),
    )
}

fn rgba(c: Color) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

fn w8(c: Color, alpha: f32) -> wisp::Color {
    wisp::Color::rgba(c.r, c.g, c.b, (c.a as f32 * alpha).round() as u8)
}

fn push_mem(
    renderer: &mut GlesRenderer,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
    buf: &MemoryRenderBuffer,
    at: Point<f64, Logical>,
    alpha: f32,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) {
    let loc = (at - out_geo.loc.to_f64())
        .to_physical_precise_round::<f64, i32>(scale)
        .to_f64();
    match MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        loc,
        buf,
        Some(alpha),
        None,
        None,
        Kind::Unspecified,
    ) {
        Ok(e) => out.push(e.into()),
        Err(e) => tracing::warn!("overview desktop texture: {e:?}"),
    }
}

impl Cache {
    fn buffer(
        &mut self,
        key: Key,
        theme: &Theme,
        w: i32,
        h: i32,
        bs: i32,
        draw: impl FnOnce(&mut wisp::render::Painter, &wisp::text::Fonts),
    ) -> MemoryRenderBuffer {
        if let Some(b) = self.buffers.get(&key) {
            return b.clone();
        }
        if self.buffers.len() > 64 {
            self.buffers.clear();
        }
        let mut t = self.text.family(&theme.font);
        let t = &mut *t;
        let fonts_ref = &t.fonts;
        let px = paint(
            &mut t.painter,
            fonts_ref,
            w,
            h,
            bs,
            wisp::Color::rgba(0, 0, 0, 0),
            |p| draw(p, fonts_ref),
        );
        let buf = upload(&px, w * bs, h * bs, bs, false);
        self.buffers.insert(key, buf.clone());
        buf
    }

    /// A desktop's name, centred in `w` (cut at the right when longer).
    fn label(&mut self, theme: &Theme, name: &str, w: i32, bs: i32) -> MemoryRenderBuffer {
        let key = Key::Label(name.to_owned(), w, rgba(theme.text), bs);
        let style = wisp::text::TextStyle {
            size: theme.font_size * 96.0 / 72.0,
            line_height: 1.0,
            ..Default::default()
        };
        let mut layout = None;
        if !self.buffers.contains_key(&key) {
            let mut t = self.text.family(&theme.font);
            layout = Some(t.fonts.layout(name, &style, None));
        }
        let text = theme.text;
        self.buffer(key, theme, w, GRID as i32, bs, |p, _| {
            if let Some(l) = layout {
                let x = ((w as f32 - l.size.w) / 2.0).max(0.0);
                let y = (GRID as f32 - l.size.h) / 2.0;
                p.text(&l, wisp::Point::new(x, y), w8(text, 1.0));
            }
        })
    }
}

/// The bar's or the grid's elements on one output, top first (under the
/// overview's windows). `wallpapers` are the output's background layer
/// surfaces, top first, at their places on the screen.
#[allow(clippy::too_many_arguments)]
pub fn push_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    ov: &super::overview::Overview,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    program: Option<&ThumbPrograms>,
    wallpapers: &[(WlSurface, Rectangle<i32, Logical>)],
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let alpha = ov.motion.value() as f32;
    if alpha <= 0.0 {
        return;
    }
    if ov.grid {
        grid_elements(
            renderer, scene, ov, output, out_geo, scale, program, wallpapers, alpha, out,
        );
    } else {
        bar_elements(
            renderer, scene, ov, output, out_geo, scale, program, alpha, out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn bar_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    ov: &super::overview::Overview,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    program: Option<&ThumbPrograms>,
    alpha: f32,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let d = &ov.desktops;
    let theme = &scene.config.theme;
    let bs = scale.x.ceil().max(1.0) as i32;
    let geo = out_geo.to_f64();
    let names = &scene.config.windows.desktops;
    let mut cache = d.cache.borrow_mut();
    for (o, rect) in &d.add {
        if o != output {
            continue;
        }
        let enabled =
            (d.cells.iter().filter(|c| &c.output == output).count() as u32) < MAX_DESKTOPS;
        let hovered = enabled && d.hovered == Some(Hit::Add);
        if let Some(icon) = scene
            .wm
            .deco
            .borrow_mut()
            .icon("list-add", &theme.icon_theme, ICON, bs)
            .cloned()
        {
            let at = Point::from((
                rect.loc.x + (rect.size.w - ICON as f64) / 2.0,
                rect.loc.y + (rect.size.h - ICON as f64) / 2.0,
            ));
            let a = if enabled { alpha } else { alpha * 0.5 };
            push_mem(renderer, out, &icon, at, a, out_geo, scale);
        }
        let (w, h) = (
            (rect.size.w + 2.0 * HIGHLIGHT).round() as i32,
            (rect.size.h + 2.0 * HIGHLIGHT).round() as i32,
        );
        let colors = [rgba(theme.button), rgba(theme.text), rgba(theme.selection)];
        let (button, text, sel) = (theme.button, theme.text, theme.selection);
        let buf = cache.buffer(
            Key::Add(w, h, hovered, enabled, colors, bs),
            theme,
            w,
            h,
            bs,
            |p, _| {
                let hl = HIGHLIGHT as f32;
                if hovered {
                    let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
                    p.fill(r, wisp::Radii::all(RADIUS), w8(sel, 0.5));
                }
                let r = wisp::Rect::new(hl, hl, w as f32 - 2.0 * hl, h as f32 - 2.0 * hl);
                p.fill(
                    r,
                    wisp::Radii::all(RADIUS),
                    w8(button, if enabled { 1.0 } else { 0.5 }),
                );
                p.border(r, wisp::Radii::all(RADIUS), 1.0, w8(text, 0.2));
            },
        );
        let at = rect.loc - Point::from((HIGHLIGHT, HIGHLIGHT));
        push_mem(renderer, out, &buf, at, alpha, out_geo, scale);
    }
    for cell in d.cells.iter().filter(|c| &c.output == output) {
        let rect = cell.rect;
        let name = names
            .get(cell.index as usize)
            .cloned()
            .unwrap_or_else(|| format!("Desktop {}", cell.index + 1));
        let label = cache.label(theme, &name, rect.size.w.round() as i32, bs);
        let at = Point::from((rect.loc.x, rect.loc.y + rect.size.h + SMALL));
        push_mem(renderer, out, &label, at, alpha, out_geo, scale);
        // Its windows, top first, as they are on it.
        for w in scene.wm.stack.iter().rev() {
            if !shows_on(scene, w, cell.index, geo) {
                continue;
            }
            let Some((frame, _)) = super::overview::natural(scene, w) else {
                continue;
            };
            let r = into_cell(frame, geo, rect, cell.scale);
            super::thumb::window_elements(
                renderer, scene, w, r.loc, cell.scale, alpha, out_geo, scale, program, out,
            );
        }
        let lit = if cell.index == scene.wm.desktop {
            2
        } else if d.hovered == Some(Hit::Desktop(cell.index)) {
            1
        } else {
            0
        };
        let (w, h) = (
            (rect.size.w + 2.0 * HIGHLIGHT).round() as i32,
            (rect.size.h + 2.0 * HIGHLIGHT).round() as i32,
        );
        let colors = [rgba(theme.text), rgba(theme.selection)];
        let (text, sel) = (theme.text, theme.selection);
        let buf = cache.buffer(
            Key::Chrome(w, h, lit, colors, bs),
            theme,
            w,
            h,
            bs,
            |p, _| {
                let hl = HIGHLIGHT as f32;
                if lit > 0 {
                    let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
                    p.fill(
                        r,
                        wisp::Radii::all(RADIUS),
                        w8(sel, if lit == 2 { 1.0 } else { 0.5 }),
                    );
                }
                let r = wisp::Rect::new(hl, hl, w as f32 - 2.0 * hl, h as f32 - 2.0 * hl);
                let border = if lit > 0 { w8(sel, 1.0) } else { w8(text, 1.0) };
                p.border(r, wisp::Radii::all(RADIUS), 1.0, border);
            },
        );
        let at = rect.loc - Point::from((HIGHLIGHT, HIGHLIGHT));
        push_mem(renderer, out, &buf, at, alpha, out_geo, scale);
    }
}

/// Whether the bar's thumbnail of desktop `index` shows `w`: on that
/// desktop (or all), the current activity and the output at `geo` (its
/// centre), and not minimized (`DesktopView`'s `WindowFilterModel`).
fn shows_on(scene: &Scene, w: &Window, index: u32, geo: Rectangle<f64, Logical>) -> bool {
    let d = WmData::get(w);
    if d.minimized.get()
        || d.desktop.get().is_some_and(|x| x != index)
        || !scene.wm.on_current_activity(w)
    {
        return false;
    }
    super::overview::natural(scene, w).is_some_and(|(r, _)| {
        geo.contains(Point::from((
            r.loc.x + r.size.w / 2.0,
            r.loc.y + r.size.h / 2.0,
        )))
    })
}

#[allow(clippy::too_many_arguments)]
fn grid_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    ov: &super::overview::Overview,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    program: Option<&ThumbPrograms>,
    wallpapers: &[(WlSurface, Rectangle<i32, Logical>)],
    alpha: f32,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let d = &ov.desktops;
    let theme = &scene.config.theme;
    let mut cache = d.cache.borrow_mut();
    let cells: Vec<&Cell> = d.cells.iter().filter(|c| &c.output == output).collect();
    cache
        .strips
        .resize_with(cells.len() * 4, SolidColorBuffer::default);
    for (k, cell) in cells.iter().enumerate() {
        // The border: the current desktop's, a hovered one's wider in the
        // focus colour (`mainBackground.border` in grid mode).
        let (width, color) = if d.hovered == Some(Hit::Desktop(cell.index)) {
            (LARGE, theme.accent)
        } else if cell.index == scene.wm.desktop {
            (SMALL, theme.selection)
        } else {
            (0.0, theme.selection)
        };
        if width > 0.0 {
            let r = cell.rect.to_i32_round::<i32>();
            let b = width as i32;
            let (x, y, w, h) = (r.loc.x, r.loc.y, r.size.w, r.size.h);
            let pieces = [
                Rectangle::new((x, y).into(), (w, b).into()),
                Rectangle::new((x, y + h - b).into(), (w, b).into()),
                Rectangle::new((x, y + b).into(), (b, h - 2 * b).into()),
                Rectangle::new((x + w - b, y + b).into(), (b, h - 2 * b).into()),
            ];
            for (buf, rect) in cache.strips[k * 4..k * 4 + 4].iter_mut().zip(pieces) {
                buf.update(rect.size, premul(color, alpha));
                let loc = (rect.loc - out_geo.loc).to_physical_precise_round(scale);
                out.push(
                    SolidColorRenderElement::from_buffer(buf, loc, scale, 1.0, Kind::Unspecified)
                        .into(),
                );
            }
        }
        // Its wallpaper: the output's background layer, scaled into it.
        let origin = (cell.rect.loc - out_geo.loc.to_f64()).to_physical_precise_round(scale);
        for (surface, geo) in wallpapers.iter().filter(|(_, g)| out_geo.contains(g.loc)) {
            let loc = origin
                + (geo.loc - out_geo.loc)
                    .to_f64()
                    .to_physical_precise_round(scale);
            let elems: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
                    renderer,
                    surface,
                    loc,
                    scale,
                    alpha,
                    Kind::Unspecified,
                );
            out.extend(elems.into_iter().map(|e| {
                CaelumElement::Thumb(Thumb::new(e, origin, cell.scale, program.cloned(), None))
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// KWin on 1920×1080 with Kirigami's default units: thumbnails 160×90
    /// with the "+" button after them, 12 apart, centred, 12 from the top.
    #[test]
    fn the_bar_is_kwins() {
        let out = r(0.0, 0.0, 1920.0, 1080.0);
        let (thumbs, add) = bar_layout(out, 1);
        assert_eq!(BAR_H, 124.0);
        assert_eq!(thumbs, vec![r(798.0, 12.0, 160.0, 90.0)]);
        assert_eq!(add, r(970.0, 12.0, 160.0, 90.0));
        // Centred: the row's middle (between the two) is the output's,
        // moved by the highlight's width as KWin's margin is.
        assert_eq!(thumbs[0].loc.x + (2.0 * 160.0 + 12.0) / 2.0, 960.0 + 4.0);
        let (thumbs, _) = bar_layout(r(100.0, 50.0, 1920.0, 1080.0), 3);
        assert_eq!(thumbs.len(), 3);
        assert!(thumbs.iter().all(|t| t.loc.y == 62.0));
    }

    /// One desktop is laid out as two (KWin's `Math.max(desktopCount, 2)`),
    /// four in two rows as a 2×2 grid.
    #[test]
    fn the_grid_is_kwins() {
        let out = r(0.0, 0.0, 1920.0, 1080.0);
        let one = grid_layout(out, 1, 1);
        assert_eq!(one.len(), 1);
        let (rect, s) = one[0];
        assert!((s - 0.49).abs() < 1e-12);
        assert!((rect.size.w - 1920.0 * 0.49).abs() < 1e-9);
        // In the left half, centred in it.
        assert!((rect.loc.x + rect.size.w / 2.0 - 480.0).abs() < 1e-9);
        assert!((rect.loc.y + rect.size.h / 2.0 - 540.0).abs() < 1e-9);
        let four = grid_layout(out, 4, 2);
        let centres: Vec<(f64, f64)> = four
            .iter()
            .map(|(r, _)| (r.loc.x + r.size.w / 2.0, r.loc.y + r.size.h / 2.0))
            .collect();
        let want = [
            (480.0, 270.0),
            (1440.0, 270.0),
            (480.0, 810.0),
            (1440.0, 810.0),
        ];
        for (c, w) in centres.iter().zip(want) {
            assert!(
                (c.0 - w.0).abs() < 1e-9 && (c.1 - w.1).abs() < 1e-9,
                "{c:?} {w:?}"
            );
        }
        // A rectangle maps into its cell by the cell's scale.
        let m = into_cell(r(960.0, 540.0, 100.0, 100.0), out, four[3].0, four[3].1);
        assert!((m.size.w - 100.0 * four[3].1).abs() < 1e-9);
    }
}
