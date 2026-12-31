//! xdg-decoration negotiation and Breeze-style server-side decorations.
//!
//! The drawing follows Breeze (breezedecoration.cpp, breezebutton.cpp)
//! with its default settings: a title bar in the theme's title bar colour
//! with rounded top corners (radius 2.5 × smallSpacing), the caption
//! centred on the full width when it fits (`AlignCenterFullWidth`) and
//! elided in the middle when it does not, the app icon as the menu button,
//! round buttons drawn from Breeze's 20-unit glyphs, a 1 px outline mixed
//! from the frame and text colours by `frameContrast`, and the large
//! two-layer shadow (opacity 1.0 active, 0.5 inactive). No side borders
//! (Breeze's recommended border size is None); KDecoration's resize-only
//! borders make the band around the window resize it.
//!
//! Cost: the bar and outline are solid colour elements;
//! textures are drawn once and kept: the caption per window and title
//! (one per active/inactive look, redrawn only when the elided string
//! changes), button glyphs and corners shared by every window, icons per
//! app, one shadow texture shown as nine slices. Hover and focus changes
//! swap cached textures; nothing is redrawn per frame.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;

use caelum_config::{Color, Config, DecorationPolicy, TitleButton};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::delegate_xdg_decoration;
use smithay::desktop::{Window, WindowSurface};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::ToplevelSurface;
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;

use crate::render::CaelumElement;
use crate::state::State;
use crate::wm::icons::{Want, icon_name};
use crate::wm::{Edges, Layout, WmData, overview_desktops, switcher};

/// The decoration mode a client asked for (`None`: no preference).
#[derive(Default)]
struct Asked(Cell<Option<DecorationMode>>);

fn note_asked(surface: &WlSurface, mode: Option<DecorationMode>) {
    with_states(surface, |s| {
        s.data_map.insert_if_missing(Asked::default);
        if let Some(a) = s.data_map.get::<Asked>() {
            a.0.set(mode);
        }
    });
}

fn asked(surface: &WlSurface) -> Option<DecorationMode> {
    with_states(surface, |s| s.data_map.get::<Asked>().and_then(|a| a.0.get()))
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.decoration_settle(&toplevel);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        note_asked(toplevel.wl_surface(), Some(mode));
        self.decoration_settle(&toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        note_asked(toplevel.wl_surface(), None);
        self.decoration_settle(&toplevel);
    }
}
delegate_xdg_decoration!(State);

impl State {
    /// What the client asked for; when it asked for nothing (it bound
    /// the protocol, so it can do either), server-side if the config
    /// prefers it. KWin honours an explicit request too
    /// (`XdgToplevelWindow::preferredDecorationMode`): a client that asks
    /// for client-side, as Chrome with its own tab-strip frame does, keeps
    /// drawing its title bar whatever the configure says, and forcing
    /// server-side gave it two.
    fn decoration_mode(&self, requested: Option<DecorationMode>) -> DecorationMode {
        requested.unwrap_or(if self.config.windows.decorations.prefer_server_side {
            DecorationMode::ServerSide
        } else {
            DecorationMode::ClientSide
        })
    }

    /// Settles `toplevel`'s mode after its client asked for one, and tells
    /// it. A maximized or tiled window keeps its frame: the client gives up
    /// the room of a title bar it gets, or takes that of one it loses.
    pub fn decoration_settle(&mut self, toplevel: &ToplevelSurface) {
        let mode = self.decoration_mode_for(toplevel);
        let changed =
            toplevel.with_pending_state(|s| s.decoration_mode.replace(mode) != Some(mode));
        let layout = |w: &Window| {
            let d = WmData::get(w);
            Some(d.layout.get()).filter(|l| *l != Layout::Free && !d.fullscreen.get())
        };
        if changed
            && let Some(w) = self.wm_xdg_window(toplevel)
            && let Some(l) = layout(&w)
            && let Some(output) = self.wm_output_of(&w)
        {
            let frame = self.wm_layout_frame(&w, l, &output);
            self.wm_set_frame(&w, frame, |_| {});
        } else if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    /// The mode `toplevel` is told: server-side when its window's
    /// decoration policy is not the client's choice (no decoration is told
    /// as server-side, as KWin does, so the client draws none either),
    /// otherwise [`State::decoration_mode`] of what the client asked for.
    pub fn decoration_mode_for(&self, toplevel: &ToplevelSurface) -> DecorationMode {
        // A client on KDE's protocol is told its mode there.
        use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::Mode as KdeMode;
        if let Some(m) = self.kde_decoration_mode(toplevel.wl_surface()) {
            return match m {
                KdeMode::Server => DecorationMode::ServerSide,
                _ => DecorationMode::ClientSide,
            };
        }
        let policy = self
            .window_for_surface(toplevel.wl_surface())
            .map(|w| WmData::get(&w).decoration.get())
            .unwrap_or_default();
        match policy {
            DecorationPolicy::ClientPreference => self.decoration_mode(asked(toplevel.wl_surface())),
            _ => DecorationMode::ServerSide,
        }
    }
}

/// Whether the compositor draws this window's title bar: never with the
/// decoration policy none; Wayland windows that negotiated server-side
/// decorations, unless the policy is shadow; X11 windows unless their
/// Motif hints ask for none, or always with the policy server (KWin's
/// X11 shadow policy decorates a window that wants decorations).
pub fn has_ssd(window: &Window) -> bool {
    ssd(window, |t| t.current_state().decoration_mode)
}

/// [`has_ssd`], with the mode of a Wayland window's toplevel from `mode`.
fn ssd(window: &Window, mode: impl Fn(&ToplevelSurface) -> Option<DecorationMode>) -> bool {
    // A closed window's ghost keeps the title bar it had (`wm::fx`).
    if let Some(k) = crate::wm::fx::kept(window) {
        return k.ssd;
    }
    let policy = WmData::get(window).decoration.get();
    if policy == DecorationPolicy::None {
        return false;
    }
    match window.underlying_surface() {
        WindowSurface::Wayland(t) => {
            policy != DecorationPolicy::Shadow && mode(t) == Some(DecorationMode::ServerSide)
        }
        // Nor X11 docks, splashes, notifications and the like (KWin's
        // `detectNoBorder`).
        WindowSurface::X11(x) => {
            !x.is_override_redirect()
                && !crate::xwayland::x11_no_border(x)
                && (policy == DecorationPolicy::Server || !x.is_decorated())
        }
    }
}

/// Whether the compositor draws only this window's shadow and outline:
/// KWin's shadow decoration mode (Breeze's `Style::Shadow`, no title bar
/// and no borders) for the policy shadow, while not fullscreen, on a
/// Wayland window told server-side decorations or an X11 window whose
/// Motif hints ask for none.
pub fn shadow_only(window: &Window) -> bool {
    if let Some(k) = crate::wm::fx::kept(window) {
        return k.shadow;
    }
    let d = WmData::get(window);
    if d.decoration.get() != DecorationPolicy::Shadow || d.fullscreen.get() {
        return false;
    }
    match window.underlying_surface() {
        WindowSurface::Wayland(t) => {
            t.current_state().decoration_mode == Some(DecorationMode::ServerSide)
        }
        WindowSurface::X11(x) => {
            !x.is_override_redirect() && x.is_decorated() && !crate::xwayland::x11_no_border(x)
        }
    }
}

/// Whether the compositor draws a decoration for this window: a title bar
/// or only a shadow ([`pieces`] draws it, in place of the client's own
/// shadow).
pub fn decorated(config: &Config, window: &Window) -> bool {
    titlebar_height(config, window) > 0 || shadow_only(window)
}

/// The title bar's height for this window: 0 without server-side
/// decorations or while fullscreen.
pub fn titlebar_height(config: &Config, window: &Window) -> i32 {
    height(config, window, has_ssd(window))
}

/// [`titlebar_height`] as it will be once the client has taken what it was
/// last told, or is about to be: what the size it is asked for leaves room
/// for. Until a client that wants a title bar has drawn, or while it
/// changes to or from its own, the two differ.
pub fn titlebar_height_next(config: &Config, window: &Window) -> i32 {
    let told = |t: &ToplevelSurface| t.with_pending_state(|s| s.decoration_mode);
    height(config, window, ssd(window, told))
}

fn height(config: &Config, window: &Window, ssd: bool) -> i32 {
    if ssd && !WmData::get(window).fullscreen.get() {
        let set = config.windows.decorations.titlebar_height;
        set.unwrap_or_else(|| BreezeSizes::fallback(config).titlebar) as i32
    } else {
        0
    }
}

/// The band outside a borderless frame that still resizes the window.
pub fn resize_band(config: &Config) -> f64 {
    let set = config.windows.decorations.resize_border;
    set.unwrap_or_else(|| BreezeSizes::fallback(config).band) as f64
}

/// Breeze's title bar height and resize band for a font, as KWin draws
/// them with the default button size and no borders
/// (`Decoration::bordersFor`, `recalculateBorders`, KDecoration's
/// `DecorationSettings`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BreezeSizes {
    pub titlebar: u32,
    pub band: u32,
}

impl BreezeSizes {
    /// From the font's metrics in pixels: the bounds of 'M' (bottom, top,
    /// y up) and the ascent and descent. The grid unit is the height of
    /// 'M''s box on the pixel grid, made even; the buttons are two grid
    /// units; the title bar is the taller of them and the font's height,
    /// plus two small spacings (a quarter grid unit, at least 2) above and
    /// two below. The band is the large spacing, a grid unit.
    pub fn from_metrics(m_bottom: f32, m_top: f32, ascent: f32, descent: f32) -> BreezeSizes {
        let mut grid = (m_top.ceil() - m_bottom.floor()).max(1.0) as u32;
        grid += grid % 2;
        let small = (grid / 4).max(2);
        let height = (ascent.ceil() + descent.abs().ceil()) as u32;
        BreezeSizes {
            titlebar: height.max(2 * grid) + 4 * small,
            band: grid,
        }
    }

    /// For `font` at `px` pixels.
    pub fn of_font(font: &wisp::text::Font, px: f32) -> BreezeSizes {
        let scale = px / font.units_per_em;
        let m = font.glyph_index('M').and_then(|g| font.outline(g)).map(|p| p.bounds());
        let (bottom, top) = m.map_or((0.0, 714.0 / 1000.0 * font.units_per_em), |b| (b.y, b.y + b.h));
        let v = font.vmetrics;
        BreezeSizes::from_metrics(bottom * scale, top * scale, v.ascent * scale, v.descent * scale)
    }

    /// For the theme's font size with Noto Sans's metrics (KDE's default
    /// font: 'M' 0 to 714, ascent 1069, descent 293 per 1000), when the
    /// theme's font cannot be read.
    pub fn fallback(config: &Config) -> BreezeSizes {
        let px = config.theme.font_size * 96.0 / 72.0;
        BreezeSizes::from_metrics(0.0, 0.714 * px, 1.069 * px, 0.293 * px)
    }

    /// The title bar height and band left unset in `config` set to
    /// Breeze's for the theme font (its regular face, at the size the
    /// caption is drawn: points at 96 dpi).
    pub fn fill_in(config: &mut Config) {
        let d = &config.windows.decorations;
        if d.titlebar_height.is_some() && d.resize_border.is_some() {
            return;
        }
        let px = config.theme.font_size * 96.0 / 72.0;
        let sizes = match family_font(&config.theme.font) {
            Some((regular, _)) => BreezeSizes::of_font(&regular, px),
            None => BreezeSizes::fallback(config),
        };
        let d = &mut config.windows.decorations;
        d.titlebar_height.get_or_insert(sizes.titlebar);
        d.resize_border.get_or_insert(sizes.band);
    }
}

/// The radius of `window`'s bottom corners, which the client's surfaces
/// are clipped to (Breeze rounds them when the window is not tiled and has
/// no borders, as here); 0 when square.
pub fn bottom_radius(config: &Config, window: &Window) -> i32 {
    let th = titlebar_height(config, window);
    if (th > 0 || shadow_only(window)) && geometry(config, window, th).rounded {
        RADIUS
    } else {
        0
    }
}

/// Whether the client's top corners are rounded too, with
/// [`bottom_radius`]: Breeze rounds them when it hides the title bar, as
/// its shadow style does.
pub fn top_rounded(config: &Config, window: &Window) -> bool {
    shadow_only(window) && bottom_radius(config, window) > 0
}

/// A part of the decoration under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Title,
    Button(TitleButton),
    /// The resize band around the window (KDecoration's sections).
    Resize(Edges),
}

/// Breeze's `smallSpacing` on Wayland at scale 1.
const SMALL: i32 = 2;
/// Title bar margins and button spacing: `2 × smallSpacing`.
const MARGIN: i32 = 2 * SMALL;
/// Corner radius: `Frame_FrameRadius × smallSpacing`, rounded.
pub(crate) const RADIUS: i32 = 5;
/// `KColorScheme::frameContrast()` (the user's kdeglobals: 0.2).
const FRAME_CONTRAST: f32 = 0.2;

/// Where the parts of a title bar go, in frame coordinates.
struct Geometry {
    width: i32,
    buttons: Vec<(TitleButton, Rectangle<i32, Logical>)>,
    /// The title bar's own area (inside its margins), for hit testing.
    title_area: Rectangle<i32, Logical>,
    /// Space left of and right of the caption (Breeze's offsets).
    left_offset: i32,
    right_offset: i32,
    maximized: bool,
    /// Breeze's `isLeftEdge` ... `isBottomEdge` (maximized axes, tile
    /// anchors).
    edges: Edges,
    /// The resize-only band on each side: none along a maximized axis.
    band: Edges,
    rounded: bool,
    outline: bool,
}

/// Button size in a title bar `th` high: 2 × gridUnit, kept even and inside
/// the bar's margins.
fn button_size(th: i32) -> i32 {
    (((th - 2 * MARGIN) / 2) * 2).max(2)
}

fn geometry(config: &Config, w: &Window, th: i32) -> Geometry {
    let deco = &config.windows.decorations;
    let width = crate::wm::fx::client_size(w).w;
    let d = WmData::get(w);
    let layout = d.layout.get();
    let maximized = layout == Layout::Maximized;
    let edges = crate::wm::states::screen_edges(layout, d.tile_edges.get());
    let tiled = edges.left || edges.right || edges.top || edges.bottom;
    let (mh, mv) = layout.max_axes();
    let bs = button_size(th);
    let by = (th - bs) / 2;
    // KDecoration hides on all desktops while there is one desktop, and
    // hide from screenshots unless the window is hidden from them or the
    // setting shows it always; Breeze lays out the visible buttons only.
    let shown = |b: &&TitleButton| th > 0 && match b {
        TitleButton::OnAllDesktops => config.windows.desktops.len() > 1,
        TitleButton::ExcludeFromCapture => {
            deco.always_show_exclude_from_capture || d.exclude_from_capture.get()
        }
        // KDecoration hides it for a window that cannot be maximized
        // (its size is fixed).
        TitleButton::Maximize => !d.fixed_size.get(),
        _ => true,
    };
    let left: Vec<TitleButton> = deco.buttons_left.iter().filter(shown).copied().collect();
    let right: Vec<TitleButton> = deco.buttons_right.iter().filter(shown).copied().collect();
    let mut buttons = Vec::new();
    let mut x = MARGIN;
    for &b in &left {
        buttons.push((b, Rectangle::new((x, by).into(), (bs, bs).into())));
        x += bs + MARGIN;
    }
    let left_end = if left.is_empty() {
        0
    } else {
        x - MARGIN
    };
    let mut x = width - MARGIN - bs;
    for &b in right.iter().rev() {
        buttons.push((b, Rectangle::new((x, by).into(), (bs, bs).into())));
        x -= bs + MARGIN;
    }
    let right_start = if right.is_empty() {
        width
    } else {
        x + bs + MARGIN
    };
    // Breeze's `updateTitleBar`: the side margins go when maximized, the
    // top one also at a top edge.
    let (tx, tw) = if maximized {
        (0, width)
    } else {
        // `hit` can ask about a window with no size left.
        (MARGIN, (width - 2 * MARGIN).max(0))
    };
    let ty = if maximized || edges.top || th == 0 { 0 } else { MARGIN };
    let title_area = Rectangle::new((tx, ty).into(), (tw, th - ty).into());
    Geometry {
        width,
        buttons,
        title_area,
        left_offset: left_end + MARGIN,
        right_offset: width - right_start + MARGIN,
        maximized,
        edges,
        band: Edges {
            left: !mh,
            right: !mh,
            top: !mv,
            bottom: !mv,
        },
        rounded: !tiled,
        outline: !maximized,
    }
}

/// What is under `p` (frame coordinates: the title bar's top-left is the
/// origin), following KDecoration's `updateSectionUnderMouse` with Breeze's
/// resize-only borders.
pub fn hit(config: &Config, window: &Window, p: Point<f64, Logical>) -> Option<Part> {
    let th = titlebar_height(config, window);
    if th == 0 && !shadow_only(window) {
        return None;
    }
    let g = geometry(config, window, th);
    let (w, h) = (g.width as f64, (crate::wm::fx::client_size(window).h + th) as f64);
    let band = resize_band(config);
    let b = |on: bool| if on { band } else { 0.0 };
    if p.x < -b(g.band.left)
        || p.x >= w + b(g.band.right)
        || p.y < -b(g.band.top)
        || p.y >= h + b(g.band.bottom)
    {
        return None;
    }
    // Inside the client area: not the decoration's.
    if p.x >= 0.0 && p.x < w && p.y >= th as f64 && p.y < h {
        return None;
    }
    let ta = g.title_area.to_f64();
    let in_title = p.x >= ta.loc.x
        && p.x < ta.loc.x + ta.size.w
        && p.y >= ta.loc.y
        && p.y < ta.loc.y + ta.size.h;
    if in_title || (g.maximized && p.y < th as f64) {
        let pi = p.to_i32_floor();
        let first = g.buttons.iter().map(|(_, r)| r.loc.x).min();
        let last = g.buttons.iter().map(|(_, r)| r.loc.x).max();
        for (b, r) in &g.buttons {
            // At a screen edge buttons reach it (Breeze extends them for
            // Fitts' law): up at the top, the outer ones out at the sides.
            let mut r = *r;
            if g.edges.top {
                r.size.h += r.loc.y;
                r.loc.y = 0;
            }
            if g.edges.left && Some(r.loc.x) == first {
                r.size.w += r.loc.x;
                r.loc.x = 0;
            }
            if g.edges.right && Some(r.loc.x) == last {
                r.size.w = g.width - r.loc.x;
            }
            if r.contains(pi) {
                return Some(Part::Button(*b));
            }
        }
        return Some(Part::Title);
    }
    let corner = 2.0 * band;
    let tb_top = ta.loc.y;
    let tb_bottom = ta.loc.y + ta.size.h;
    let left = p.x < 0.0;
    let right = p.x >= w;
    let top = p.y < th as f64;
    let bottom = p.y >= h;
    let e = |l, r, t, b| {
        Some(Part::Resize(Edges {
            left: l,
            right: r,
            top: t,
            bottom: b,
        }))
    };
    if left || right {
        return if top && p.y < tb_top + corner {
            e(left, right, true, false)
        } else if p.y >= h - corner && p.y >= tb_bottom {
            e(left, right, false, true)
        } else {
            e(left, right, false, false)
        };
    }
    if bottom {
        if p.y < tb_bottom {
            return Some(Part::Title);
        }
        return e(p.x < corner, p.x >= w - corner, false, true);
    }
    if top {
        if p.y >= tb_top {
            return Some(Part::Title);
        }
        return e(p.x < corner, p.x >= w - corner, true, false);
    }
    None
}

/// Where button `b` is, in frame coordinates.
pub fn button_rect(
    config: &Config,
    window: &Window,
    b: TitleButton,
) -> Option<Rectangle<i32, Logical>> {
    let th = titlebar_height(config, window);
    if th == 0 {
        return None;
    }
    geometry(config, window, th)
        .buttons
        .into_iter()
        .find_map(|(x, r)| (x == b).then_some(r))
}

/// How far the decoration draws outside the frame (the shadow).
pub fn visual_margin() -> i32 {
    SHADOW_PAD
}

// --- Colours -------------------------------------------------------------

fn w8(c: Color) -> wisp::Color {
    wisp::Color::rgba(c.r, c.g, c.b, c.a)
}

fn color32(c: Color) -> Color32F {
    let [r, g, b, a] = c.to_f32();
    Color32F::new(r * a, g * a, b * a, a)
}

/// `KColorUtils::mix`.
fn mix(a: Color, b: Color, t: f32) -> Color {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color::rgba(l(a.r, b.r), l(a.g, b.g), l(a.b, b.b), l(a.a, b.a))
}

/// Qt's `QColor::lighter(150)` / `darker(200)` in HSV.
fn hsv_scale(c: Color, factor: f32) -> Color {
    let (r, g, b) = (c.r as f32, c.g as f32, c.b as f32);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let mut v = max;
    let mut s = if max > 0.0 {
        (max - min) / max * 255.0
    } else {
        0.0
    };
    let h = if max == min {
        0.0
    } else if max == r {
        60.0 * (((g - b) / (max - min)).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / (max - min) + 2.0)
    } else {
        60.0 * ((r - g) / (max - min) + 4.0)
    };
    v *= factor;
    if v > 255.0 {
        s = (s - (v - 255.0)).max(0.0);
        v = 255.0;
    }
    let (s, v) = (s / 255.0, v / 255.0);
    let cc = v * s;
    let x = cc * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - cc;
    let (r1, g1, b1) = match (h / 60.0) as i32 {
        0 => (cc, x, 0.0),
        1 => (x, cc, 0.0),
        2 => (0.0, cc, x),
        3 => (0.0, x, cc),
        4 => (x, 0.0, cc),
        _ => (cc, 0.0, x),
    };
    let to = |f: f32| ((f + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Color::rgba(to(r1), to(g1), to(b1), c.a)
}

fn key(c: Color) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

// --- Caches ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    button: u8,
    checked: bool,
    /// 0 normal, 1 hovered, 2 pressed.
    state: u8,
    active: bool,
    bar: u32,
    font: u32,
    red: u32,
    size: i32,
    scale: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CornerKey {
    right: bool,
    bar: u32,
    outline: Option<u32>,
    scale: i32,
    /// A bottom corner: the outline's arc alone (the client fills the
    /// corner, clipped by `wm::corners`).
    bottom: bool,
    /// A top corner of a window without a title bar: the same.
    ring: bool,
}

/// The icon of an app that has none.
const GENERIC: &str = "application-x-executable";

/// Decoration resources shared by all windows.
#[derive(Default)]
pub struct DecoCache {
    text: Text,
    glyphs: HashMap<GlyphKey, MemoryRenderBuffer>,
    corners: HashMap<CornerKey, MemoryRenderBuffer>,
    icons: HashMap<(String, &'static str, i32, i32), Option<MemoryRenderBuffer>>,
    shadow: Option<(i32, MemoryRenderBuffer)>,
    /// Whether an app id's desktop file names an icon (`window_icon`).
    desktop_icon: HashMap<String, bool>,
    /// X11 windows' `_NET_WM_ICON`s drawn, by the list (held, so its
    /// address is not reused while cached), size and scale.
    net_icons: HashMap<(usize, i32, i32), (crate::wm::net_icon::Icons, MemoryRenderBuffer)>,
}

/// One caption texture.
struct TitleTex {
    text: String,
    fg: u32,
    bg: u32,
    scale: i32,
    height: i32,
    buf: MemoryRenderBuffer,
    width: i32,
}

/// Per-window decoration state.
#[derive(Default)]
pub struct WindowDeco {
    solids: Vec<SolidColorBuffer>,
    /// The title the widths below are for.
    title: String,
    full_width: f32,
    /// The elided caption for an available width.
    elided: Option<(i32, String, f32)>,
    /// Caption textures: active, inactive.
    tex: [Option<TitleTex>; 2],
}

/// Premultiplied ARGB pixels to a texture.
pub(crate) fn upload(
    pixels: &[u32],
    w: i32,
    h: i32,
    scale: i32,
    opaque: bool,
) -> MemoryRenderBuffer {
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
    let opaque = opaque.then(|| vec![Rectangle::from_size((w, h).into())]);
    MemoryRenderBuffer::from_slice(
        &bytes,
        Fourcc::Argb8888,
        (w, h),
        scale,
        Transform::Normal,
        opaque,
    )
}

/// Whether `app_id`'s desktop file names an icon: the lookup finds one
/// other than the app id itself, or the file's `Icon=` is the app id.
pub fn has_desktop_icon(app_id: &str) -> bool {
    icon_name(app_id) != app_id
        || crate::wm::icons::desktop_value(app_id, "Icon")
            .flatten()
            .is_some()
}

/// Draws with wisp into a `w`×`h` (logical) texture at `scale`.
pub(crate) fn paint(
    painter: &mut wisp::render::Renderer,
    fonts: &wisp::text::Fonts,
    w: i32,
    h: i32,
    scale: i32,
    background: wisp::Color,
    draw: impl FnOnce(&mut wisp::render::Painter),
) -> Vec<u32> {
    let (pw, ph) = (w * scale, h * scale);
    let mut pm = wisp::render::Pixmap::new(pw, ph);
    let mut list = wisp::render::DisplayList::default();
    let vp = wisp::IRect::new(0, 0, pw, ph);
    {
        let mut p = wisp::render::Painter::new(&mut list, scale as f32, vp);
        draw(&mut p);
    }
    painter.render(&list, &mut pm.target(), &[vp], fonts, background);
    pm.data
}

/// Font files `<Family>-Regular` / `-Bold` (".ttf" or ".otf") in the font
/// directories, as fontconfig names Noto's.
fn family_font(family: &str) -> Option<(wisp::text::Font, Option<wisp::text::Font>)> {
    let stem: String = family.chars().filter(|c| !c.is_whitespace()).collect();
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(h) = std::env::var_os("HOME") {
        let h = std::path::PathBuf::from(h);
        dirs.push(h.join(".local/share/fonts"));
        dirs.push(h.join(".fonts"));
    }
    dirs.push("/usr/share/fonts".into());
    dirs.push("/usr/local/share/fonts".into());
    let want: Vec<String> = ["Regular", "Bold"]
        .iter()
        .flat_map(|s| ["ttf", "otf"].map(|e| format!("{stem}-{s}.{e}").to_lowercase()))
        .collect();
    let mut found: HashMap<String, std::path::PathBuf> = HashMap::new();
    let mut stack = dirs;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(n) = p.file_name().and_then(|n| n.to_str()) {
                let n = n.to_lowercase();
                if want.contains(&n) {
                    found.entry(n).or_insert(p);
                }
            }
        }
    }
    let load = |style: &str| {
        ["ttf", "otf"].iter().find_map(|e| {
            let p = found.get(&format!("{stem}-{style}.{e}").to_lowercase())?;
            wisp::text::Font::open(p, 0).ok()
        })
    };
    Some((load("Regular")?, load("Bold")))
}

fn load_fonts(family: &str) -> wisp::text::Fonts {
    let mut fonts = wisp::text::Fonts::system();
    if let Some((regular, bold)) = family_font(family) {
        let id = fonts.add_family(regular, bold);
        fonts.set_default(id);
    } else {
        tracing::warn!("font family {family:?} not found; using wisp's default");
    }
    fonts
}

thread_local! {
    /// The fonts a thread loads for the first text, and their family.
    static AHEAD_FONTS: Cell<Option<(String, JoinHandle<wisp::text::Fonts>)>> =
        const { Cell::new(None) };
    /// The shadow a thread draws, and its scale.
    static AHEAD_SHADOW: Cell<Option<(i32, JoinHandle<Vec<u32>>)>> = const { Cell::new(None) };
}

/// Has threads read and draw what the first title bar needs: its frame
/// would wait some 50 ms for the fonts, the icon theme, the icon of windows
/// that have none and the shadow.
pub fn prepare(config: &Config, cache: &DecoCache, scale: i32) {
    let family = config.theme.font.clone();
    let named = family.clone();
    if let Ok(t) = thread("fonts", move || load_fonts(&named)) {
        AHEAD_FONTS.set(Some((family, t)));
    }
    if let Ok(t) = thread("shadow", move || shadow_pixels(scale)) {
        AHEAD_SHADOW.set(Some((scale, t)));
    }
    icons_ahead(config, cache, "", scale);
    // The overview's and the switcher's own.
    icon_ahead(config, cache, "list-add", overview_desktops::ICON, scale);
    icon_ahead(
        config,
        cache,
        "window-close-symbolic",
        switcher::CLOSE_ICON,
        scale,
    );
}

fn thread<T: Send + 'static>(
    name: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<JoinHandle<T>> {
    std::thread::Builder::new().name(name.into()).spawn(f)
}

/// What the thread made, if it is done. The event loop does not wait for
/// it: its own priority is higher, so it is faster itself.
fn done<T>(t: JoinHandle<T>) -> Option<T> {
    t.is_finished().then(|| t.join().ok()).flatten()
}

/// Has threads draw the icons a new window will show: in its title bar, and
/// in the window switcher.
pub fn icons_ahead(config: &Config, cache: &DecoCache, app_id: &str, scale: i32) {
    let bar = config.windows.decorations.titlebar_height;
    let bar = bar.unwrap_or_else(|| BreezeSizes::fallback(config).titlebar) as i32;
    for size in [button_size(bar), switcher::ICON] {
        icon_ahead(config, cache, app_id, size, scale);
    }
}

fn icon_ahead(config: &Config, cache: &DecoCache, name: &str, size: i32, scale: i32) {
    let k = (name.to_string(), GENERIC, size, scale);
    if !cache.icons.contains_key(&k) {
        Want {
            app_id: k.0,
            fallback: GENERIC,
            theme: config.theme.icon_theme.clone(),
            size,
            scale,
        }
        .ahead();
    }
}

/// The compositor's fonts and drawn glyphs, one set for everything it
/// writes (title bars, overview, switcher, on-screen labels). Finding the
/// fonts reads every font directory, so they stay loaded: an overview that
/// loaded its own spent its first frames on that at each opening.
#[derive(Clone)]
pub(crate) struct Text(Rc<RefCell<TextSet>>);

pub(crate) struct TextSet {
    /// The family `fonts` has as its default; none before the first text.
    family: Option<String>,
    pub fonts: wisp::text::Fonts,
    pub painter: wisp::render::Renderer,
}

impl Default for Text {
    fn default() -> Self {
        thread_local! {
            static SHARED: Text = Text(Rc::new(RefCell::new(TextSet {
                family: None,
                fonts: wisp::text::Fonts::empty(),
                painter: wisp::render::Renderer::default(),
            })));
        }
        SHARED.with(Clone::clone)
    }
}

impl Text {
    /// The set with the theme's family as the default. Hold it only while
    /// drawing: there is one.
    pub(crate) fn family(&self, family: &str) -> RefMut<'_, TextSet> {
        let mut set = self.0.borrow_mut();
        if set.family.as_deref() != Some(family) {
            let ahead = AHEAD_FONTS.with(Cell::take).filter(|(f, _)| f == family);
            let fonts = ahead
                .and_then(|(_, t)| done(t))
                .unwrap_or_else(|| load_fonts(family));
            // The drawn glyphs are known by face number, which starts over.
            *set = TextSet {
                family: Some(family.to_string()),
                fonts,
                painter: wisp::render::Renderer::default(),
            };
        }
        set
    }

    /// The painter, for shapes without text.
    pub(crate) fn painter(&self) -> RefMut<'_, wisp::render::Renderer> {
        RefMut::map(self.0.borrow_mut(), |t| &mut t.painter)
    }
}

impl DecoCache {
    fn glyph(
        &mut self,
        k: GlyphKey,
        b: TitleButton,
        colors: (Color, Color, Color),
    ) -> &MemoryRenderBuffer {
        if !self.glyphs.contains_key(&k) {
            let (bar, font, red) = colors;
            let fonts = wisp::text::Fonts::empty();
            let px = paint(
                &mut self.text.painter(),
                &fonts,
                k.size,
                k.size,
                k.scale,
                wisp::Color::rgba(0, 0, 0, 0),
                |p| {
                    draw_button(
                        p,
                        b,
                        k.checked,
                        k.state,
                        k.active,
                        k.size as f32,
                        bar,
                        font,
                        red,
                    );
                },
            );
            self.glyphs.insert(
                k,
                upload(&px, k.size * k.scale, k.size * k.scale, k.scale, false),
            );
        }
        &self.glyphs[&k]
    }

    fn corner(&mut self, k: CornerKey, bar: Color, outline: Option<Color>) -> &MemoryRenderBuffer {
        if !self.corners.contains_key(&k) {
            let r = RADIUS as f32;
            let n = if outline.is_some() {
                RADIUS + 1
            } else {
                RADIUS
            };
            let fonts = wisp::text::Fonts::empty();
            let px = paint(
                &mut self.text.painter(),
                &fonts,
                n,
                n,
                k.scale,
                wisp::Color::rgba(0, 0, 0, 0),
                |p| {
                    let o = n as f32;
                    match outline {
                        Some(oc) if k.bottom || k.ring => {
                            // A ring from the radius to one past it, centred
                            // on the arc's centre.
                            let x = if k.right { -o } else { 0.0 };
                            let y = if k.bottom { -o } else { 0.0 };
                            p.border(
                                wisp::Rect::new(x, y, 2.0 * o, 2.0 * o),
                                wisp::Radii::all(o),
                                1.0,
                                w8(oc),
                            );
                        }
                        _ if k.bottom || k.ring => {}
                        Some(oc) => {
                            // Outer edge of the outline, centred on the corner's centre.
                            let x = if k.right { -o } else { 0.0 };
                            p.fill(
                                wisp::Rect::new(x, 0.0, 2.0 * o, 2.0 * o),
                                wisp::Radii::all(o),
                                w8(oc),
                            );
                            let x = if k.right { -r } else { 1.0 };
                            p.fill(
                                wisp::Rect::new(x, 1.0, 2.0 * r, 2.0 * r),
                                wisp::Radii::all(r),
                                w8(bar),
                            );
                        }
                        None => {
                            let x = if k.right { -r } else { 0.0 };
                            p.fill(
                                wisp::Rect::new(x, 0.0, 2.0 * r, 2.0 * r),
                                wisp::Radii::all(r),
                                w8(bar),
                            );
                        }
                    }
                },
            );
            self.corners
                .insert(k, upload(&px, n * k.scale, n * k.scale, k.scale, false));
        }
        &self.corners[&k]
    }

    /// A window's icon in KWin's order (`X11Window::getIcons`): its
    /// desktop file's icon, else an X11 window's `_NET_WM_ICON` (Wine and
    /// Proton windows, `wm::net_icon`), else the icon named after its app
    /// id or the generic one ([`Self::icon`]).
    pub(crate) fn window_icon(
        &mut self,
        w: &Window,
        theme: &str,
        size: i32,
        scale: i32,
    ) -> Option<&MemoryRenderBuffer> {
        let app = crate::wm::app_id(w);
        let own = w.x11_surface().and_then(|x| x.icons());
        let Some(icons) = own.filter(|_| !self.has_desktop_icon(&app)) else {
            return self.icon(&app, theme, size, scale);
        };
        let k = (Arc::as_ptr(&icons) as usize, size, scale);
        if !self.net_icons.contains_key(&k) {
            // Forget the lists no window holds any more.
            self.net_icons.retain(|_, (i, _)| Arc::strong_count(i) > 1);
            let px = (size * scale) as u32;
            let image = crate::wm::net_icon::pick(&icons, px)?;
            let pixels = crate::wm::net_icon::scaled(image, px);
            let buf = upload(&pixels, px as i32, px as i32, scale, false);
            self.net_icons.insert(k, (icons.clone(), buf));
        }
        self.net_icons.get(&k).map(|(_, b)| b)
    }

    /// Whether `app_id`'s desktop file names an icon.
    fn has_desktop_icon(&mut self, app_id: &str) -> bool {
        *self
            .desktop_icon
            .entry(app_id.to_string())
            .or_insert_with(|| has_desktop_icon(app_id))
    }

    pub(crate) fn icon(
        &mut self,
        app_id: &str,
        theme: &str,
        size: i32,
        scale: i32,
    ) -> Option<&MemoryRenderBuffer> {
        self.icon_or(app_id, GENERIC, theme, size, scale)
    }

    /// The icon of `app_id`, else the theme's `fallback`; `None` also while
    /// a thread draws it ([`Want::pixels`]).
    pub(crate) fn icon_or(
        &mut self,
        app_id: &str,
        fallback: &'static str,
        theme: &str,
        size: i32,
        scale: i32,
    ) -> Option<&MemoryRenderBuffer> {
        let k = (app_id.to_string(), fallback, size, scale);
        if !self.icons.contains_key(&k) {
            let want = Want {
                app_id: app_id.to_string(),
                fallback,
                theme: theme.to_string(),
                size,
                scale,
            };
            let px = size * scale;
            let buf = want
                .pixels()?
                .map(|pixels| upload(&pixels, px, px, scale, false));
            self.icons.insert(k.clone(), buf);
        }
        self.icons[&k].as_ref()
    }

    fn shadow(&mut self, scale: i32) -> &MemoryRenderBuffer {
        if self.shadow.as_ref().is_none_or(|(s, _)| *s != scale) {
            let ahead = AHEAD_SHADOW.with(Cell::take).filter(|(s, _)| *s == scale);
            let px = ahead
                .and_then(|(_, t)| done(t))
                .unwrap_or_else(|| shadow_pixels(scale));
            let side = SHADOW_TEX * scale;
            self.shadow = Some((scale, upload(&px, side, side, scale, false)));
        }
        &self.shadow.as_ref().expect("set above").1
    }
}

fn shadow_pixels(scale: i32) -> Vec<u32> {
    let fonts = wisp::text::Fonts::empty();
    let t = SHADOW_TEX;
    paint(
        &mut wisp::render::Renderer::default(),
        &fonts,
        t,
        t,
        scale,
        wisp::Color::rgba(0, 0, 0, 0),
        |p| {
            let b = SHADOW_BOX as f32;
            let o = SHADOW_PAD as f32;
            let rect = wisp::Rect::new(o, o, b, b);
            let r = RADIUS as f32 + 0.5;
            // Breeze "Large": (0, 12) + 48 px at 0.8, (0, 6) + 24 px at 0.2.
            p.shadow(
                rect,
                r,
                wisp::Point::new(0.0, 12.0),
                48.0,
                wisp::Color::rgba(0, 0, 0, 204),
            );
            p.shadow(
                rect,
                r,
                wisp::Point::new(0.0, 6.0),
                24.0,
                wisp::Color::rgba(0, 0, 0, 51),
            );
        },
    )
}

/// The shadow texture: a box with room for the blur and offset around it,
/// big enough that its middle rows and columns are uniform (3σ + offset
/// from every edge), so the edge slices can be stretched.
const SHADOW_PAD: i32 = 90;
const SHADOW_BOX: i32 = 172;
const SHADOW_TEX: i32 = SHADOW_BOX + 2 * SHADOW_PAD;
/// Corner slice size: the pad plus 3σ and the offset (24 × 3 + 12).
const SHADOW_CORNER: i32 = SHADOW_PAD + 84;

/// Breeze's `Button::drawIcon`, in a 20-unit box scaled to `size`.
#[allow(clippy::too_many_arguments)]
fn draw_button(
    p: &mut wisp::render::Painter,
    b: TitleButton,
    checked: bool,
    state: u8,
    active: bool,
    size: f32,
    bar: Color,
    font: Color,
    red: Color,
) {
    let (hovered, pressed) = (state == 1, state == 2);
    let close = b == TitleButton::Close;
    let toggled = checked
        && matches!(
            b,
            TitleButton::KeepAbove | TitleButton::KeepBelow | TitleButton::ExcludeFromCapture
        );
    let bg = if pressed {
        Some(if close {
            hsv_scale(red, 0.5)
        } else {
            mix(bar, font, 0.3)
        })
    } else if toggled {
        Some(font)
    } else if hovered {
        Some(if close {
            if active { hsv_scale(red, 1.5) } else { red }
        } else {
            font
        })
    } else {
        None
    };
    let fg = if pressed || toggled || hovered {
        bar
    } else {
        font
    };
    let k = size / 20.0;
    let pt = |x: f32, y: f32| ((x + 1.0) * k, (y + 1.0) * k);
    if let Some(bg) = bg {
        let (x, y) = pt(0.0, 0.0);
        p.fill(
            wisp::Rect::new(x, y, 18.0 * k, 18.0 * k),
            wisp::Radii::all(9.0 * k),
            w8(bg),
        );
    }
    let pen = 1.01 * (20.0 / size).max(1.0) * k;
    let stroke = |p: &mut wisp::render::Painter, pts: &[(f32, f32)], closed: bool| {
        let mut path = wisp::render::path::Path::new();
        let (x, y) = pt(pts[0].0, pts[0].1);
        path.move_to(x, y);
        for &(px, py) in &pts[1..] {
            let (x, y) = pt(px, py);
            path.line_to(x, y);
        }
        if closed {
            path.close();
        }
        p.path(
            &Rc::new(path),
            Some((pen, wisp::render::path::LineCap::Round)),
            w8(fg),
        );
    };
    match b {
        TitleButton::Close => {
            stroke(p, &[(5.0, 5.0), (13.0, 13.0)], false);
            stroke(p, &[(13.0, 5.0), (5.0, 13.0)], false);
        }
        TitleButton::Maximize if checked => {
            stroke(p, &[(4.0, 9.0), (9.0, 4.0), (14.0, 9.0), (9.0, 14.0)], true);
        }
        TitleButton::Maximize => stroke(p, &[(4.0, 11.0), (9.0, 6.0), (14.0, 11.0)], false),
        TitleButton::Minimize => stroke(p, &[(4.0, 7.0), (9.0, 12.0), (14.0, 7.0)], false),
        TitleButton::KeepAbove => {
            stroke(p, &[(4.0, 9.0), (9.0, 4.0), (14.0, 9.0)], false);
            stroke(p, &[(4.0, 13.0), (9.0, 8.0), (14.0, 13.0)], false);
        }
        TitleButton::KeepBelow => {
            stroke(p, &[(4.0, 5.0), (9.0, 10.0), (14.0, 5.0)], false);
            stroke(p, &[(4.0, 9.0), (9.0, 14.0), (14.0, 9.0)], false);
        }
        TitleButton::OnAllDesktops if checked => {
            let (x, y) = pt(3.0, 3.0);
            p.fill(
                wisp::Rect::new(x, y, 12.0 * k, 12.0 * k),
                wisp::Radii::all(6.0 * k),
                w8(fg),
            );
            let (x, y) = pt(8.0, 8.0);
            p.fill(
                wisp::Rect::new(x, y, 2.0 * k, 2.0 * k),
                wisp::Radii::all(k),
                w8(bg.unwrap_or(bar)),
            );
        }
        TitleButton::OnAllDesktops => {
            let mut path = wisp::render::path::Path::new();
            for (i, &(x, y)) in [(6.5, 8.5), (12.0, 3.0), (15.0, 6.0), (9.5, 11.5)]
                .iter()
                .enumerate()
            {
                let (x, y) = pt(x, y);
                if i == 0 {
                    path.move_to(x, y);
                } else {
                    path.line_to(x, y);
                }
            }
            path.close();
            p.path(&Rc::new(path), None, w8(fg));
            stroke(p, &[(5.5, 7.5), (10.5, 12.5)], false);
            stroke(p, &[(12.0, 6.0), (4.5, 13.5)], false);
        }
        TitleButton::ExcludeFromCapture => {
            // Breeze's spy hat (like the view-private icon): a filled crown,
            // the brim, round glasses and their bridge.
            let mut crown = wisp::render::path::Path::new();
            let hat = [(4.9, 6.5), (5.8, 2.9), (9.0, 4.0), (12.2, 2.9), (13.1, 6.5)];
            for (i, &(x, y)) in hat.iter().enumerate() {
                let (x, y) = pt(x, y);
                if i == 0 {
                    crown.move_to(x, y);
                } else {
                    crown.line_to(x, y);
                }
            }
            crown.close();
            let crown = Rc::new(crown);
            p.path(&crown, None, w8(fg));
            p.path(&crown, Some((pen, wisp::render::path::LineCap::Round)), w8(fg));
            stroke(p, &[(2.8, 8.5), (15.2, 8.5)], false);
            for cx in [5.0, 13.0] {
                let (x, y) = pt(cx, 12.8);
                let lens = wisp::render::path::Path::circle(wisp::Point::new(x, y), 2.3 * k);
                p.path(
                    &Rc::new(lens),
                    Some((pen, wisp::render::path::LineCap::Round)),
                    w8(fg),
                );
            }
            stroke(p, &[(7.5, 12.8), (10.5, 12.8)], false);
        }
        TitleButton::Menu => {}
    }
}

/// `QFontMetrics::elidedText(.., Qt::ElideMiddle, width)`: the longest
/// "start…end" that fits, keeping both ends equally.
fn elide_middle(
    fonts: &mut wisp::text::Fonts,
    style: &wisp::text::TextStyle,
    text: &str,
    avail: f32,
) -> (String, f32) {
    let chars: Vec<char> = text.chars().collect();
    let make = |k: usize| -> String {
        let right = k / 2;
        let left = k - right;
        let mut s: String = chars[..left].iter().collect();
        s.push('…');
        s.extend(&chars[chars.len() - right..]);
        s
    };
    let (mut lo, mut hi) = (0usize, chars.len());
    // Invariant: make(lo) fits (or lo == 0); make(hi + 1) does not.
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fonts.measure(&make(mid), style, None).w <= avail {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let s = if lo == 0 && fonts.measure(&make(0), style, None).w > avail {
        String::new()
    } else {
        make(lo)
    };
    let w = fonts.measure(&s, style, None).w;
    (s, w)
}

fn text_style(config: &Config) -> wisp::text::TextStyle {
    wisp::text::TextStyle {
        size: config.theme.font_size * 96.0 / 72.0,
        line_height: 1.0,
        ..Default::default()
    }
}

/// One piece of a title bar (buttons, caption, corners, bar, outline,
/// shadow), in frame coordinates. A held list of them draws an old title
/// bar again (`wm::fx`'s cross-fade) without re-rasterising anything: the
/// buffers are shared.
#[derive(Clone, Debug)]
pub struct Piece {
    pub loc: Point<i32, Logical>,
    pub alpha: f32,
    pub what: PieceKind,
}

#[derive(Clone, Debug)]
pub enum PieceKind {
    Mem {
        buf: MemoryRenderBuffer,
        src: Option<Rectangle<f64, Logical>>,
        size: Option<Size<i32, Logical>>,
    },
    Solid {
        size: Size<i32, Logical>,
        color: Color32F,
    },
}

/// Everything the decoration draws for `w`, top first, at full opacity.
/// `frame_loc` is the frame's top-left (title bar included) in
/// output-local physical pixels.
pub fn elements(
    renderer: &mut GlesRenderer,
    config: &Config,
    wm: &crate::wm::Wm,
    w: &Window,
    frame_loc: Point<i32, Physical>,
    scale: Scale<f64>,
    active: bool,
) -> Vec<CaelumElement<GlesRenderer>> {
    elements_faded(renderer, config, wm, w, frame_loc, scale, active, 1.0)
}

/// Everything the decoration draws for `w`, top first, every part's
/// opacity multiplied by `fade` (window effects, `wm::fx`). `frame_loc` is
/// the frame's top-left (title bar included) in output-local physical
/// pixels.
#[allow(clippy::too_many_arguments)]
pub fn elements_faded(
    renderer: &mut GlesRenderer,
    config: &Config,
    wm: &crate::wm::Wm,
    w: &Window,
    frame_loc: Point<i32, Physical>,
    scale: Scale<f64>,
    active: bool,
    fade: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let pieces = pieces(config, wm, w, scale, active);
    let d = WmData::get(w);
    let mut wd = d.deco.borrow_mut();
    elements_of(renderer, &pieces, &mut wd.solids, frame_loc, scale, fade)
}

/// The elements of `pieces` at `frame_loc`; solid pieces fill `solids` in
/// order (kept between frames, so their ids and damage stay stable).
pub fn elements_of(
    renderer: &mut GlesRenderer,
    pieces: &[Piece],
    solids: &mut Vec<SolidColorBuffer>,
    frame_loc: Point<i32, Physical>,
    scale: Scale<f64>,
    fade: f32,
) -> Vec<CaelumElement<GlesRenderer>> {
    let at = |p: Point<i32, Logical>| -> Point<f64, Physical> {
        (frame_loc + p.to_physical_precise_round(scale)).to_f64()
    };
    let n = pieces
        .iter()
        .filter(|p| matches!(p.what, PieceKind::Solid { .. }))
        .count();
    solids.resize_with(n, || {
        SolidColorBuffer::new(Size::from((1, 1)), Color32F::new(0.0, 0.0, 0.0, 0.0))
    });
    let mut solid = solids.iter_mut();
    let mut out = Vec::with_capacity(pieces.len());
    for p in pieces {
        match &p.what {
            PieceKind::Mem { buf, src, size } => {
                match MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    at(p.loc),
                    buf,
                    Some(p.alpha * fade),
                    *src,
                    *size,
                    Kind::Unspecified,
                ) {
                    Ok(e) => out.push(CaelumElement::from(e)),
                    Err(e) => tracing::warn!("decoration texture: {e:?}"),
                }
            }
            PieceKind::Solid { size, color } => {
                let Some(buf) = solid.next() else { continue };
                buf.update(*size, *color);
                out.push(CaelumElement::from(SolidColorRenderElement::from_buffer(
                    buf,
                    at(p.loc).to_i32_round(),
                    scale,
                    fade,
                    Kind::Unspecified,
                )));
            }
        }
    }
    out
}

/// The pieces of `w`'s title bar, top first.
pub fn pieces(
    config: &Config,
    wm: &crate::wm::Wm,
    w: &Window,
    scale: Scale<f64>,
    active: bool,
) -> Vec<Piece> {
    let th = titlebar_height(config, w);
    // A window whose client just died has no size left to decorate; a
    // closing window's ghost has its kept size (it unmapped first). With
    // only a shadow (`th` 0) there are no buttons, caption or bar.
    if !decorated(config, w) || crate::wm::fx::client_size(w).w <= 0 {
        return Vec::new();
    }
    let g = geometry(config, w, th);
    let theme = &config.theme;
    let (bar, font) = if active {
        (theme.titlebar_active, theme.titlebar_text_active)
    } else {
        (theme.titlebar_inactive, theme.titlebar_text_inactive)
    };
    let mut red = theme.negative;
    let mut outline_c = mix(theme.window, theme.text, FRAME_CONTRAST);
    // The app's own colour scheme (`protocols/palette.rs`), as in KWin.
    let (bar, font) = match crate::protocols::palette::colors(w, active) {
        Some(p) => {
            red = p.warning;
            outline_c = mix(p.frame, p.text, FRAME_CONTRAST);
            (p.bar, p.font)
        }
        None => (bar, font),
    };
    let tscale = scale.x.ceil().max(1.0) as i32;
    let d = WmData::get(w);
    let mut cache = wm.deco.borrow_mut();
    let mut wd = d.deco.borrow_mut();
    let width = g.width;
    let height = crate::wm::fx::client_size(w).h + th;
    let mut out: Vec<Piece> = Vec::with_capacity(24);
    let mem = |out: &mut Vec<Piece>,
               buf: &MemoryRenderBuffer,
               loc: Point<i32, Logical>,
               alpha: f32,
               src: Option<Rectangle<f64, Logical>>,
               size: Option<Size<i32, Logical>>| {
        out.push(Piece {
            loc,
            alpha,
            what: PieceKind::Mem {
                buf: buf.clone(),
                src,
                size,
            },
        });
    };

    // Buttons.
    let hover = wm
        .hover
        .as_ref()
        .and_then(|(hw, p)| (hw == w).then_some(*p));
    let pressed = wm
        .pressed
        .as_ref()
        .and_then(|(pw, b)| (pw == w).then_some(*b));
    for (b, r) in &g.buttons {
        if *b == TitleButton::Menu {
            if let Some(buf) = cache.window_icon(w, &theme.icon_theme, r.size.w, tscale) {
                let buf = buf.clone();
                mem(&mut out, &buf, r.loc, 1.0, None, None);
            }
            continue;
        }
        let is_hover = hover == Some(Part::Button(*b));
        let state = match (is_hover, pressed == Some(*b)) {
            (true, true) => 2,
            (true, false) => 1,
            _ => 0,
        };
        let checked = match b {
            TitleButton::Maximize => g.maximized,
            TitleButton::KeepAbove => d.keep_above.get(),
            TitleButton::KeepBelow => d.keep_below.get(),
            TitleButton::ExcludeFromCapture => d.exclude_from_capture.get(),
            TitleButton::OnAllDesktops => d.desktop.get().is_none(),
            _ => false,
        };
        let k = GlyphKey {
            button: *b as u8,
            checked,
            state,
            active,
            bar: key(bar),
            font: key(font),
            red: key(red),
            size: r.size.w,
            scale: tscale,
        };
        let buf = cache.glyph(k, *b, (bar, font, red)).clone();
        mem(&mut out, &buf, r.loc, 1.0, None, None);
    }

    // Caption.
    let title = if th > 0 { crate::wm::caption(w) } else { String::new() };
    let style = text_style(config);
    if wd.title != title || wd.full_width == 0.0 {
        let mut t = cache.text.family(&theme.font);
        wd.full_width = t.fonts.measure(&title, &style, None).w;
        wd.title = title.clone();
        wd.elided = None;
    }
    let caption_h = (th - 2 * MARGIN - 1).max(1);
    let full_x = (width as f32 - wd.full_width) / 2.0;
    let max_w = (width - g.left_offset - g.right_offset).max(0);
    let (avail, align) = if full_x < g.left_offset as f32 {
        (max_w, -1)
    } else if full_x + wd.full_width > (width - g.right_offset) as f32 {
        (max_w, 1)
    } else {
        (width, 0)
    };
    if wd.elided.as_ref().is_none_or(|(a, ..)| *a != avail) {
        let (s, sw) = if wd.full_width <= avail as f32 {
            (title.clone(), wd.full_width)
        } else {
            let mut t = cache.text.family(&theme.font);
            elide_middle(&mut t.fonts, &style, &title, avail as f32)
        };
        wd.elided = Some((avail, s, sw));
    }
    let (_, text, text_w) = wd.elided.clone().expect("set above");
    if !text.is_empty() {
        let slot = usize::from(!active);
        let stale = wd.tex[slot].as_ref().is_none_or(|t| {
            t.text != text
                || t.fg != key(font)
                || t.bg != key(bar)
                || t.scale != tscale
                || t.height != caption_h
        });
        if stale {
            let tw = text_w.ceil() as i32 + 1;
            let mut t = cache.text.family(&theme.font);
            let t = &mut *t;
            let layout = t.fonts.layout(&text, &style, None);
            let ty = (caption_h as f32 - layout.size.h) / 2.0;
            let px = paint(
                &mut t.painter,
                &t.fonts,
                tw,
                caption_h,
                tscale,
                w8(bar),
                |p| {
                    p.text(&layout, wisp::Point::new(0.0, ty), w8(font));
                },
            );
            wd.tex[slot] = Some(TitleTex {
                text: text.clone(),
                fg: key(font),
                bg: key(bar),
                scale: tscale,
                height: caption_h,
                buf: upload(&px, tw * tscale, caption_h * tscale, tscale, true),
                width: tw,
            });
        }
        if let Some(t) = &wd.tex[slot] {
            let x = match align {
                -1 => g.left_offset,
                1 => width - g.right_offset - t.width,
                _ => (width - t.width) / 2,
            };
            let buf = t.buf.clone();
            mem(&mut out, &buf, (x, MARGIN).into(), 1.0, None, None);
        }
    }

    // Rounded corners.
    let r = RADIUS;
    if g.rounded {
        let oc = g.outline.then_some(outline_c);
        for right in [false, true] {
            // Without a title bar (only a shadow) the top corners are the
            // client's as well, and the outline's arc is all there is.
            let k = CornerKey {
                right,
                bar: if th > 0 { key(bar) } else { 0 },
                outline: oc.map(key),
                scale: tscale,
                bottom: false,
                ring: th == 0,
            };
            if th > 0 || oc.is_some() {
                let buf = cache.corner(k, bar, oc).clone();
                let off = if oc.is_some() { -1 } else { 0 };
                let x = if right { width - r } else { off };
                mem(&mut out, &buf, (x, off).into(), 1.0, None, None);
            }
            if let Some(oc) = oc {
                // The bottom corners are the client's, rounded by
                // `wm::corners`; the outline follows them.
                let k = CornerKey {
                    right,
                    bar: 0,
                    outline: Some(key(oc)),
                    scale: tscale,
                    bottom: true,
                    ring: false,
                };
                let buf = cache.corner(k, bar, Some(oc)).clone();
                let x = if right { width - r } else { -1 };
                mem(&mut out, &buf, (x, height - r).into(), 1.0, None, None);
            }
        }
    }

    // Bar and outline: solid colour elements.
    let mut rects: Vec<(Rectangle<i32, Logical>, Color)> = Vec::with_capacity(6);
    if th > 0 && g.rounded {
        rects.push((
            Rectangle::new((r, 0).into(), (width - 2 * r, r).into()),
            bar,
        ));
        rects.push((Rectangle::new((0, r).into(), (width, th - r).into()), bar));
    } else if th > 0 {
        rects.push((Rectangle::new((0, 0).into(), (width, th).into()), bar));
    }
    if g.outline {
        let top = if g.rounded {
            Rectangle::new((r, -1).into(), (width - 2 * r, 1).into())
        } else {
            Rectangle::new((-1, -1).into(), (width + 2, 1).into())
        };
        let y0 = if g.rounded { r } else { 0 };
        // Rounded: the sides end where the bottom arcs begin.
        let (y1, x0) = if g.rounded { (height - r, r) } else { (height + 1, 0) };
        rects.push((top, outline_c));
        rects.push((
            Rectangle::new((-1, y0).into(), (1, y1 - y0).into()),
            outline_c,
        ));
        rects.push((
            Rectangle::new((width, y0).into(), (1, y1 - y0).into()),
            outline_c,
        ));
        rects.push((
            Rectangle::new((x0, height).into(), (width - 2 * x0, 1).into()),
            outline_c,
        ));
    }
    for (rect, c) in rects {
        if rect.size.w <= 0 || rect.size.h <= 0 {
            continue;
        }
        out.push(Piece {
            loc: rect.loc,
            alpha: 1.0,
            what: PieceKind::Solid {
                size: rect.size,
                color: color32(c),
            },
        });
    }

    // Shadow: nine slices of one texture, around the frame.
    let alpha = if active { 1.0 } else { 0.5 };
    let shadow = cache.shadow(tscale).clone();
    let (p, t) = (SHADOW_PAD, SHADOW_TEX);
    let cw = SHADOW_CORNER.min(p + width / 2);
    let ch = SHADOW_CORNER.min(p + height / 2);
    let mid = |n: i32, c: i32| n + 2 * p - 2 * c;
    let slices: [[i32; 8]; 8] = [
        // src x, y, w, h -> dst x, y, w, h (frame coordinates)
        [0, 0, cw, ch, -p, -p, cw, ch],
        [t - cw, 0, cw, ch, width + p - cw, -p, cw, ch],
        [0, t - ch, cw, ch, -p, height + p - ch, cw, ch],
        [
            t - cw,
            t - ch,
            cw,
            ch,
            width + p - cw,
            height + p - ch,
            cw,
            ch,
        ],
        [cw, 0, t - 2 * cw, ch, cw - p, -p, mid(width, cw), ch],
        [
            cw,
            t - ch,
            t - 2 * cw,
            ch,
            cw - p,
            height + p - ch,
            mid(width, cw),
            ch,
        ],
        [0, ch, cw, t - 2 * ch, -p, ch - p, cw, mid(height, ch)],
        [
            t - cw,
            ch,
            cw,
            t - 2 * ch,
            width + p - cw,
            ch - p,
            cw,
            mid(height, ch),
        ],
    ];
    for [sx, sy, sw, sh, dx, dy, dw, dh] in slices {
        if sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0 {
            continue;
        }
        let src = Rectangle::new((sx as f64, sy as f64).into(), (sw as f64, sh as f64).into());
        mem(
            &mut out,
            &shadow,
            (dx, dy).into(),
            alpha,
            Some(src),
            Some((dw, dh).into()),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KWin with Breeze and Noto Sans 10 (13.33 px at 96 dpi): grid unit
    /// 10, so a 28 px title bar and a 10 px resize band.
    #[test]
    fn breeze_sizes_for_noto_sans_10() {
        let want = BreezeSizes { titlebar: 28, band: 10 };
        assert_eq!(BreezeSizes::fallback(&Config::default()), want);
        let path = "/usr/share/fonts/google-noto/NotoSans-Regular.ttf";
        if let Ok(bytes) = std::fs::read(path) {
            let font = wisp::text::Font::from_bytes(bytes, 0).unwrap();
            assert_eq!(BreezeSizes::of_font(&font, 10.0 * 96.0 / 72.0), want);
            // 12 pt: 'M' 11.4 px high, grid unit 12, small spacing 3.
            let sizes = BreezeSizes::of_font(&font, 16.0);
            assert_eq!(sizes, BreezeSizes { titlebar: 36, band: 12 });
        }
        // A font taller than the buttons sets the title bar's height.
        assert_eq!(BreezeSizes::from_metrics(0.0, 9.5, 20.0, 5.0).titlebar, 25 + 8);
    }

    #[test]
    fn set_sizes_are_kept() {
        let mut config = Config::default();
        config.windows.decorations.titlebar_height = Some(40);
        BreezeSizes::fill_in(&mut config);
        let d = &config.windows.decorations;
        assert_eq!((d.titlebar_height, d.resize_border.is_some()), (Some(40), true));
    }

    #[test]
    fn qt_lighter_darker() {
        // Qt works in 16-bit HSV; this float version may differ by one.
        let near = |a: Color, b: Color| {
            [(a.r, b.r), (a.g, b.g), (a.b, b.b)]
                .iter()
                .all(|(x, y)| x.abs_diff(*y) <= 1)
        };
        let red = Color::rgb(218, 68, 83);
        assert!(near(hsv_scale(red, 1.5), Color::rgb(255, 152, 162)));
        assert!(near(hsv_scale(red, 0.5), Color::rgb(109, 34, 42)));
    }

    #[test]
    fn outline_colour() {
        let c = mix(Color::rgb(32, 35, 38), Color::rgb(252, 252, 252), 0.2);
        assert_eq!(c, Color::rgb(76, 78, 81));
    }
}
