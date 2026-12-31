//! The Alt+Tab switcher's picture: KWin's "Thumbnail Grid" (the user's
//! TabBox layout: `kwinrc` has no `[TabBox]` group, so KWin's defaults
//! apply), drawn by the compositor with live window thumbnails.
//!
//! `wm/focus.rs` keeps the logic (list, selection, modifiers) and the IPC
//! events; this module adds the view. It appears `DelayTime` (90 ms by
//! default) after the switcher opens, so a quick Alt+Tab shows nothing.
//! Each cell is the window's thumbnail (`wm::thumb`, box-filtered from its
//! own textures), the app icon overlapping the thumbnail's bottom edge,
//! the caption below; the current cell has the Plasma `viewitem` hover
//! frame, and the current and hovered cells a close button. A click on a
//! cell activates it, on a close button closes that window. With
//! `HighlightWindows` (KWin's highlightwindow effect) the selected window
//! shows in place, hidden or not, and every other normal window fades out
//! over 150 ms, linearly, while the switcher shows.
//!
//! Cost: nothing while closed but one `Option` test per frame. While open,
//! the card and captions are rasterized once per list (or title) change,
//! icons once per app; per frame the thumbnails cost their box filter.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use caelum_config::Color;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point, Rectangle, Scale, Size};

use super::WmData;
use super::fx::{Curve, Tween};
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration::{self, Text, paint, upload};
use crate::state::State;

/// The highlightwindow effect's fade (`animationTime(150ms)`, linear).
const FADE: Duration = Duration::from_millis(150);
/// The opacity of windows that are not highlighted (`m_ghostOpacity`).
const GHOST: f64 = 0.0;
/// The Plasma `widgets/viewitem` hover frame's corner size, which is
/// `hoverItem.margins` in the layout's QML.
const HOVER_MARGIN: f64 = 5.0;
/// The Plasma dialog background's margin hints.
const DIALOG_MARGIN: f64 = 4.0;
/// `Kirigami.Units.iconSizes.huge`.
pub const ICON: i32 = 64;
/// A Plasma icon-only button: a 16 px icon and its padding.
const CLOSE: i32 = 28;
pub const CLOSE_ICON: i32 = 16;

/// Where everything goes, in global logical coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// The dialog, its margins included.
    pub card: Rectangle<f64, Logical>,
    /// The grid's top-left (inside the dialog's margins).
    pub grid: Point<f64, Logical>,
    pub cell: Size<f64, Logical>,
    pub cols: usize,
    /// Whole rows that fit under the height limit.
    pub rows_shown: usize,
    /// `Kirigami.Units.gridUnit`: the font's height.
    pub unit: f64,
    /// The caption's line height.
    pub line: f64,
}

/// KWin's greedy column count (`gridColumns` and `columnCountRecursion` in
/// `thumbnail_grid/contents/ui/main.qml`): start from as many columns as
/// fit, walk down while that leaves fewer empty slots, never taller than
/// wide and never over `max_h`. `max_cols` is clamped to 1, so no division
/// by zero.
pub fn columns(count: usize, max_cols: usize, cell_h: f64, max_h: f64) -> usize {
    let c = count.min(max_cols.max(1));
    if c == 0 {
        return 1;
    }
    let residue = count % c;
    if residue == 0 {
        return c;
    }
    let (mut prev_c, mut best, mut prev_diff) = (c, c, c - residue);
    loop {
        // Short-circuit as in QML: past this guard prev_c ≥ 2 (T5).
        if prev_c * prev_c <= count + prev_diff
            || max_h < count.div_ceil(prev_c - 1) as f64 * cell_h
        {
            return best;
        }
        let c = prev_c - 1;
        let residue = count % c;
        if residue == 0 {
            return c;
        }
        let diff = c - residue;
        if diff < prev_diff {
            best = c;
        }
        prev_c = c;
        prev_diff = diff;
    }
}

/// The grid for `n` windows on an output whose geometry is `screen`, with a
/// font `unit` (grid unit) and caption `line` height.
pub fn layout(n: usize, screen: Rectangle<i32, Logical>, unit: f64, line: f64) -> Layout {
    let (sw, sh) = (screen.size.w.max(1) as f64, screen.size.h.max(1) as f64);
    let thumb_w = 16.0 * unit;
    let thumb_h = thumb_w * sh / sw;
    let cell = Size::from((
        2.0 * HOVER_MARGIN + thumb_w,
        2.0 * HOVER_MARGIN + 2.0 * unit + thumb_h,
    ));
    let (max_w, max_h) = (sw * 0.9, sh * 0.7);
    let max_cols = (max_w / cell.w).floor() as usize;
    let cols = columns(n, max_cols, cell.h, max_h);
    let rows = n.div_ceil(cols).max(1);
    let rows_shown = rows.min(((max_h / cell.h).floor() as usize).max(1));
    let (w, h) = (cols as f64 * cell.w, rows_shown as f64 * cell.h);
    let grid = Point::from((
        screen.loc.x as f64 + (sw - w) / 2.0,
        screen.loc.y as f64 + (sh - h) / 2.0,
    ));
    let card = Rectangle::new(
        grid - Point::from((DIALOG_MARGIN, DIALOG_MARGIN)),
        (w + 2.0 * DIALOG_MARGIN, h + 2.0 * DIALOG_MARGIN).into(),
    );
    Layout {
        card,
        grid,
        cell,
        cols,
        rows_shown,
        unit,
        line,
    }
}

impl Layout {
    /// The cell in grid slot `slot` (row-major from the first shown row).
    pub fn cell_rect(&self, slot: usize) -> Rectangle<f64, Logical> {
        let (row, col) = (slot / self.cols, slot % self.cols);
        Rectangle::new(
            self.grid + Point::from((col as f64 * self.cell.w, row as f64 * self.cell.h)),
            self.cell,
        )
    }

    /// The cell's content: inside twice the hover margins (the QML's
    /// `ColumnLayout` margins).
    fn inner(&self, cell: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        let m = 2.0 * HOVER_MARGIN;
        Rectangle::new(
            cell.loc + Point::from((m, m)),
            (cell.size.w - 2.0 * m, cell.size.h - 2.0 * m).into(),
        )
    }

    /// The thumbnail's area: the content above the caption and the spacing.
    pub fn thumb_area(&self, cell: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        let i = self.inner(cell);
        Rectangle::new(
            i.loc,
            (i.size.w, (i.size.h - self.unit - self.line).max(1.0)).into(),
        )
    }

    pub fn caption(&self, cell: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        let i = self.inner(cell);
        Rectangle::new(
            i.loc + Point::from((0.0, i.size.h - self.line)),
            (i.size.w, self.line).into(),
        )
    }

    /// The icon: centred, its centre a quarter icon above the thumbnail
    /// area's bottom edge.
    pub fn icon(&self, cell: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        let t = self.thumb_area(cell);
        let s = ICON as f64;
        let cx = t.loc.x + t.size.w / 2.0;
        let cy = t.loc.y + t.size.h - (s / 4.0).round();
        Rectangle::new((cx - s / 2.0, cy - s / 2.0).into(), (s, s).into())
    }

    /// The close button, touching the cell's top-right corner.
    pub fn close(&self, cell: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        let s = CLOSE as f64;
        Rectangle::new(
            (cell.loc.x + cell.size.w - s, cell.loc.y).into(),
            (s, s).into(),
        )
    }

    /// The grid slot under `p`, if any.
    pub fn slot_at(&self, p: Point<f64, Logical>) -> Option<usize> {
        let (x, y) = (p.x - self.grid.x, p.y - self.grid.y);
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let (col, row) = (
            (x / self.cell.w).floor() as usize,
            (y / self.cell.h).floor() as usize,
        );
        (col < self.cols && row < self.rows_shown).then_some(row * self.cols + col)
    }
}

/// The switcher's view state, in `Wm`.
#[derive(Default)]
pub struct View {
    /// Drawn: the delay has passed and the switcher is still open.
    pub shown: bool,
    timer: Option<RegistrationToken>,
    output: Option<Output>,
    layout: Option<Layout>,
    /// The first grid row shown (the selection is kept in view).
    first_row: usize,
    /// The window index under the pointer.
    hover: Option<usize>,
    cache: RefCell<Cache>,
    /// HighlightWindows: each window's opacity tween. `held` ones stay at
    /// their end value (KWin's `set`); the others are the fades back after
    /// the switcher closes and are dropped when done (KWin's `animate`).
    highlight: Vec<(Window, Tween, bool)>,
    /// The window the highlight shows (KWin's `m_highlightedWindows`).
    highlighted: Option<Window>,
}

impl View {
    /// The highlight's opacity for `w`, if it has one.
    pub fn highlight_alpha(&self, w: &Window, now: Instant) -> Option<f64> {
        self.highlight
            .iter()
            .find(|(x, t, held)| x == w && (*held || !t.done(now)))
            .map(|(_, t, _)| t.value(now))
    }

    /// Whether the highlight draws `w` although it is hidden.
    pub fn highlight_shows(&self, w: &Window, now: Instant) -> bool {
        self.highlight_alpha(w, now).is_some_and(|a| a > 0.0)
    }

    /// Whether a highlight fade is still moving.
    pub fn animating(&self, now: Instant) -> bool {
        self.highlight.iter().any(|(_, t, _)| !t.done(now))
    }

    /// The box-filter program (`wm::thumb`), compiled on first use; `None`
    /// if it failed (plain scaling then). The overview shares it.
    pub fn thumb_program(
        &self,
        renderer: &mut GlesRenderer,
    ) -> Option<super::thumb::ThumbPrograms> {
        self.cache
            .borrow_mut()
            .program
            .get_or_insert_with(|| super::thumb::compile(renderer))
            .clone()
    }

    /// Drops the fades back that have ended and windows that are gone.
    pub fn prune(&mut self, now: Instant, stack: &[Window]) {
        self.highlight
            .retain(|(w, t, held)| (*held || !t.done(now)) && stack.contains(w));
    }
}

#[derive(Default)]
struct Cache {
    /// The box-filter program, compiled on first use (`None` inside: it
    /// failed, plain scaling is used).
    program: Option<Option<super::thumb::ThumbPrograms>>,
    text: Text,
    card: Option<(CardKey, MemoryRenderBuffer)>,
    frame: Option<((i32, i32, i32, u32), MemoryRenderBuffer)>,
    button: Option<((i32, u32, u32), MemoryRenderBuffer)>,
}

/// What the card raster shows.
#[derive(Clone, PartialEq)]
struct CardKey {
    size: (i32, i32),
    scale: i32,
    colors: (u32, u32),
    /// Captions of the shown cells, with their grid slots.
    captions: Vec<String>,
}

fn rgba(c: Color) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

fn w8(c: Color, alpha: f32) -> wisp::Color {
    wisp::Color::rgba(c.r, c.g, c.b, (c.a as f32 * alpha).round() as u8)
}

fn text_style(font_size: f32) -> wisp::text::TextStyle {
    wisp::text::TextStyle {
        size: font_size * 96.0 / 72.0,
        line_height: 1.0,
        ..Default::default()
    }
}

/// `text` cut at the right with an ellipsis to fit `avail` px.
fn elide_right(
    fonts: &mut wisp::text::Fonts,
    style: &wisp::text::TextStyle,
    text: &str,
    avail: f32,
) -> String {
    if fonts.measure(text, style, None).w <= avail {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let make = |k: usize| -> String {
        let mut s: String = chars[..k].iter().collect();
        s.push('…');
        s
    };
    // Invariant: make(lo) fits (or lo == 0); make(hi + 1) does not.
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fonts.measure(&make(mid), style, None).w <= avail {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    make(lo)
}

impl State {
    /// Hook (`wm_switcher_send`): the switcher opened, moved or changed.
    /// Arms the delay on open; when shown, lays it out again and redraws.
    pub fn wm_switcher_view_update(&mut self) {
        if self.wm.switcher.is_none() {
            return;
        }
        if self.wm.switcher_view.shown {
            self.wm_switcher_view_layout();
            return;
        }
        if self.wm.switcher_view.timer.is_some() {
            return;
        }
        let delay = self.config.windows.switcher.delay_ms;
        if delay == 0 {
            self.wm_switcher_view_show();
            return;
        }
        let token = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(delay.into())),
            |_, _, state| {
                state.wm.switcher_view.timer = None;
                state.wm_switcher_view_show();
                TimeoutAction::Drop
            },
        );
        match token {
            Ok(t) => self.wm.switcher_view.timer = Some(t),
            Err(e) => {
                tracing::warn!("switcher delay timer: {e}");
                self.wm_switcher_view_show();
            }
        }
    }

    /// The delay passed: show the switcher on the pointer's output.
    fn wm_switcher_view_show(&mut self) {
        if self.wm.switcher.is_none() {
            return;
        }
        let output = self
            .cursor
            .output
            .clone()
            .or_else(|| self.space.outputs().next().cloned());
        self.wm.switcher_view.output = output;
        self.wm.switcher_view.shown = true;
        self.wm_switcher_view_layout();
    }

    /// Lays the shown switcher out for its current list and selection.
    fn wm_switcher_view_layout(&mut self) {
        let Some(s) = &self.wm.switcher else {
            return;
        };
        let (n, selected) = (s.windows.len(), s.selected);
        let view = &mut self.wm.switcher_view;
        let Some(output) = view.output.clone() else {
            return;
        };
        let Some(screen) = self.space.output_geometry(&output) else {
            return;
        };
        let (unit, line) = {
            let cache = view.cache.borrow();
            let t = cache.text.family(&self.config.theme.font);
            let lh = t
                .fonts
                .line_height(&text_style(self.config.theme.font_size))
                .round() as f64;
            (lh.max(1.0), lh.max(1.0))
        };
        let l = layout(n, screen, unit, line);
        let row = selected / l.cols;
        if row < view.first_row {
            view.first_row = row;
        } else if row >= view.first_row + l.rows_shown {
            view.first_row = row + 1 - l.rows_shown;
        }
        view.first_row = view
            .first_row
            .min(n.div_ceil(l.cols).saturating_sub(l.rows_shown));
        if view.hover.is_some_and(|h| h >= n) {
            view.hover = None;
        }
        view.layout = Some(l);
        self.queue_redraw(&output);
        self.wm_switcher_highlight();
    }

    /// HighlightWindows, KWin's `prepareHighlighting`: the selected window
    /// fades in (from nothing if it was hidden), the other shown normal
    /// windows fade out, and a hidden one that was highlighted fades back.
    fn wm_switcher_highlight(&mut self) {
        let Some(s) = &self.wm.switcher else {
            return;
        };
        // The switcher asks the highlightwindow effect, which must be on.
        if !self.config.windows.switcher.highlight_windows || !self.config.effects.highlightwindow {
            return;
        }
        let selected = s.windows.get(s.selected).cloned();
        self.wm.switcher_view.highlighted = selected.clone();
        let now = Instant::now();
        let stack = self.wm.stack.clone();
        for w in &stack {
            if !WmData::get(w).managed.get() {
                continue;
            }
            let hidden = !self.space.elements().any(|x| x == w);
            let target = if selected.as_ref() == Some(w) {
                1.0
            } else if !hidden {
                GHOST
            } else {
                self.wm_switcher_revert(w, now);
                continue;
            };
            let view = &mut self.wm.switcher_view;
            match view
                .highlight
                .iter_mut()
                .find(|(x, _, held)| x == w && *held)
            {
                Some((_, t, _)) => t.retarget(now, target, FADE),
                None => {
                    view.highlight.retain(|(x, _, _)| x != w);
                    let from = if hidden { 0.0 } else { 1.0 };
                    let t = Tween::new(from, target, now, FADE, Curve::Linear);
                    view.highlight.push((w.clone(), t, true));
                }
            }
        }
        self.queue_redraw_all();
    }

    /// KWin's `startRevertAnimation`: a held tween becomes a fade from the
    /// highlight's value to the window's own state.
    fn wm_switcher_revert(&mut self, w: &Window, now: Instant) {
        let shown = self.space.elements().any(|x| x == w);
        let view = &mut self.wm.switcher_view;
        let selected = view.highlighted.as_ref() == Some(w);
        let Some(i) = view
            .highlight
            .iter()
            .position(|(x, _, held)| x == w && *held)
        else {
            return;
        };
        let start = if selected { 1.0 } else { GHOST };
        let end = if shown { 1.0 } else { 0.0 };
        let t = Tween::new(start, end, now, FADE, Curve::Linear);
        view.highlight[i] = (w.clone(), t, false);
    }

    /// KWin's `finishHighlighting`, when the switcher closes.
    fn wm_switcher_unhighlight(&mut self) {
        let now = Instant::now();
        let held: Vec<Window> = self
            .wm
            .switcher_view
            .highlight
            .iter()
            .filter(|(_, _, held)| *held)
            .map(|(w, _, _)| w.clone())
            .collect();
        for w in &held {
            self.wm_switcher_revert(w, now);
        }
        self.wm.switcher_view.highlighted = None;
        self.queue_redraw_all();
    }

    /// A window opened while the switcher highlights: it starts faded out
    /// (KWin's `slotWindowAdded` completes a ghost animation at once).
    pub fn wm_switcher_window_added(&mut self, w: &Window) {
        let view = &mut self.wm.switcher_view;
        if !view.shown || !view.highlight.iter().any(|(_, _, held)| *held) {
            return;
        }
        let now = Instant::now();
        view.highlight.retain(|(x, _, _)| x != w);
        let t = Tween::new(GHOST, GHOST, now, Duration::ZERO, Curve::Linear);
        view.highlight.push((w.clone(), t, true));
    }

    /// Hook (`wm_switcher_close`, after the selection is activated): hide
    /// and forget the view; highlighted windows fade back.
    pub fn wm_switcher_view_close(&mut self) {
        self.wm_switcher_unhighlight();
        let view = &mut self.wm.switcher_view;
        if let Some(t) = view.timer.take() {
            self.loop_handle.remove(t);
        }
        let output = view.output.take();
        view.shown = false;
        view.layout = None;
        view.hover = None;
        view.first_row = 0;
        if let Some(o) = output {
            self.queue_redraw(&o);
        }
    }

    /// Hook (`wm_commit`): a window in the shown switcher committed. Hidden
    /// windows (minimized, other output) redraw nothing on their own.
    pub fn wm_switcher_view_commit(&mut self, w: &Window) {
        let view = &self.wm.switcher_view;
        if !view.shown {
            return;
        }
        if let (Some(s), Some(o)) = (&self.wm.switcher, view.output.clone())
            && s.windows.contains(w)
        {
            self.queue_redraw(&o);
        }
    }

    /// The window index under `p` in the shown switcher, and whether `p`
    /// is on the card at all.
    fn wm_switcher_view_at(&self, p: Point<f64, Logical>) -> (bool, Option<usize>) {
        let view = &self.wm.switcher_view;
        let (Some(l), Some(s)) = (&view.layout, &self.wm.switcher) else {
            return (false, None);
        };
        if !view.shown || !self.config.windows.switcher.show || !l.card.contains(p) {
            return (false, None);
        }
        let i = l
            .slot_at(p)
            .map(|slot| slot + view.first_row * l.cols)
            .filter(|&i| i < s.windows.len());
        (true, i)
    }

    /// Whether the pointer at `p` is over the shown switcher (kept from
    /// clients, `input.rs` `under`).
    pub fn wm_switcher_contains(&self, p: Point<f64, Logical>) -> bool {
        self.wm_switcher_view_at(p).0
    }

    /// Pointer motion: the hovered cell shows its close button.
    pub fn wm_switcher_hover(&mut self, p: Point<f64, Logical>) {
        let (_, i) = self.wm_switcher_view_at(p);
        let view = &mut self.wm.switcher_view;
        if view.shown && view.hover != i {
            view.hover = i;
            if let Some(o) = view.output.clone() {
                self.queue_redraw(&o);
            }
        }
    }

    /// A press at `p`: on a close button closes that window, on a cell
    /// activates it. Returns whether the switcher took the press.
    pub fn wm_switcher_click(&mut self, p: Point<f64, Logical>) -> bool {
        let (on_card, i) = self.wm_switcher_view_at(p);
        let Some(i) = i else {
            return on_card;
        };
        let view = &self.wm.switcher_view;
        let (Some(l), Some(s)) = (&view.layout, &self.wm.switcher) else {
            return on_card;
        };
        let cell = l.cell_rect(i - view.first_row * l.cols);
        let close_shown = view.hover == Some(i) || s.selected == i;
        let w = s.windows[i].clone();
        if close_shown && l.close(cell).contains(p) {
            self.wm_close(&w);
        } else {
            if let Some(s) = &mut self.wm.switcher {
                s.selected = i;
            }
            self.wm_switcher_close(true);
        }
        true
    }
}

/// Pushes a memory buffer at global logical `at`.
fn push_mem(
    renderer: &mut GlesRenderer,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
    buf: &MemoryRenderBuffer,
    at: Point<f64, Logical>,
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
        None,
        None,
        None,
        Kind::Unspecified,
    ) {
        Ok(e) => out.push(e.into()),
        Err(e) => tracing::warn!("switcher texture: {e:?}"),
    }
}

/// The switcher's elements on `output`, top first: close buttons, icons,
/// thumbnails, the selection frame, the card with the captions.
pub fn push_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let view = &scene.wm.switcher_view;
    let (Some(s), Some(l)) = (&scene.wm.switcher, &view.layout) else {
        return;
    };
    if !view.shown || !scene.config.windows.switcher.show || view.output.as_ref() != Some(output) {
        return;
    }
    let theme = &scene.config.theme;
    let bs = scale.x.ceil().max(1.0) as i32;
    let first = view.first_row * l.cols;
    let shown: Vec<(usize, &Window, Rectangle<f64, Logical>)> = s
        .windows
        .iter()
        .enumerate()
        .skip(first)
        .take(l.cols * l.rows_shown)
        .map(|(i, w)| (i, w, l.cell_rect(i - first)))
        .collect();

    // Close buttons: on the current cell and the hovered one.
    let mut with_close: Vec<usize> = vec![s.selected];
    if let Some(h) = view.hover.filter(|h| *h != s.selected) {
        with_close.push(h);
    }
    let close_icon = scene
        .wm
        .deco
        .borrow_mut()
        .icon("window-close-symbolic", &theme.icon_theme, CLOSE_ICON, bs)
        .cloned();
    let button = button_raster(&view.cache, theme, bs);
    for (_, _, cell) in shown.iter().filter(|(i, ..)| with_close.contains(i)) {
        let r = l.close(*cell);
        if let Some(icon) = &close_icon {
            let off = ((CLOSE - CLOSE_ICON) / 2) as f64;
            push_mem(
                renderer,
                out,
                icon,
                r.loc + Point::from((off, off)),
                out_geo,
                scale,
            );
        }
        push_mem(renderer, out, &button, r.loc, out_geo, scale);
    }

    // Icons, over the thumbnails' bottom edges.
    for (_, w, cell) in &shown {
        let icon = scene
            .wm
            .deco
            .borrow_mut()
            .window_icon(w, &theme.icon_theme, ICON, bs)
            .cloned();
        if let Some(icon) = icon {
            push_mem(renderer, out, &icon, l.icon(*cell).loc, out_geo, scale);
        }
    }

    // Thumbnails.
    let program = view.thumb_program(renderer);
    for (_, w, cell) in &shown {
        let th = decoration::titlebar_height(scene.config, w);
        let g = w.geometry().size;
        let frame = Size::from((g.w, g.h + th));
        let (target, s) = super::thumb::fit(frame, l.thumb_area(*cell));
        super::thumb::window_elements(
            renderer,
            scene,
            w,
            target.loc,
            s,
            1.0,
            out_geo,
            scale,
            program.as_ref(),
            out,
        );
    }

    // The selection frame, then the card.
    if let Some((_, _, cell)) = shown.iter().find(|(i, ..)| *i == s.selected) {
        let frame = frame_raster(&view.cache, l, theme.accent, bs);
        push_mem(renderer, out, &frame, cell.loc, out_geo, scale);
    }
    let captions: Vec<String> = shown.iter().map(|(_, w, _)| super::caption(w)).collect();
    let card = card_raster(&view.cache, l, theme, &captions, bs);
    push_mem(renderer, out, &card, l.card.loc, out_geo, scale);
}

fn button_raster(
    cache: &RefCell<Cache>,
    theme: &caelum_config::Theme,
    bs: i32,
) -> MemoryRenderBuffer {
    let mut cache = cache.borrow_mut();
    let key = (bs, rgba(theme.button), rgba(theme.text));
    if cache.button.as_ref().is_none_or(|(k, _)| *k != key) {
        let fonts = wisp::text::Fonts::empty();
        let n = CLOSE as f32;
        let (bg, fg) = (theme.button, theme.text);
        let px = paint(
            &mut cache.text.painter(),
            &fonts,
            CLOSE,
            CLOSE,
            bs,
            wisp::Color::rgba(0, 0, 0, 0),
            |p| {
                let r = wisp::Rect::new(0.0, 0.0, n, n);
                p.fill(r, wisp::Radii::all(3.0), w8(bg, 1.0));
                p.border(r, wisp::Radii::all(3.0), 1.0, w8(fg, 0.2));
            },
        );
        cache.button = Some((key, upload(&px, CLOSE * bs, CLOSE * bs, bs, false)));
    }
    cache.button.as_ref().expect("set above").1.clone()
}

/// The Plasma `viewitem` hover frame: the accent at 30 % with a 1 px ring.
fn frame_raster(cache: &RefCell<Cache>, l: &Layout, accent: Color, bs: i32) -> MemoryRenderBuffer {
    let mut cache = cache.borrow_mut();
    let (w, h) = (l.cell.w.round() as i32, l.cell.h.round() as i32);
    let key = (w, h, bs, rgba(accent));
    if cache.frame.as_ref().is_none_or(|(k, _)| *k != key) {
        let fonts = wisp::text::Fonts::empty();
        let px = paint(
            &mut cache.text.painter(),
            &fonts,
            w,
            h,
            bs,
            wisp::Color::rgba(0, 0, 0, 0),
            |p| {
                let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
                let radii = wisp::Radii::all(HOVER_MARGIN as f32);
                p.fill(r, radii, w8(accent, 0.3));
                p.border(r, radii, 1.0, w8(accent, 1.0));
            },
        );
        cache.frame = Some((key, upload(&px, w * bs, h * bs, bs, false)));
    }
    cache.frame.as_ref().expect("set above").1.clone()
}

/// The dialog: the theme's window colour, a faint border, rounded (the
/// shell's card style), with the captions centred under each cell.
fn card_raster(
    cache: &RefCell<Cache>,
    l: &Layout,
    theme: &caelum_config::Theme,
    captions: &[String],
    bs: i32,
) -> MemoryRenderBuffer {
    let mut cache = cache.borrow_mut();
    let (w, h) = (l.card.size.w.round() as i32, l.card.size.h.round() as i32);
    let key = CardKey {
        size: (w, h),
        scale: bs,
        colors: (rgba(theme.window), rgba(theme.text)),
        captions: captions.to_vec(),
    };
    if let Some((k, buf)) = &cache.card
        && *k == key
    {
        return buf.clone();
    }
    let style = text_style(theme.font_size);
    let cache = &mut *cache;
    let mut t = cache.text.family(&theme.font);
    let t = &mut *t;
    let fonts = &mut t.fonts;
    let lines: Vec<(wisp::text::TextLayout, wisp::Point)> = captions
        .iter()
        .enumerate()
        .map(|(slot, title)| {
            let r = l.caption(l.cell_rect(slot));
            let text = elide_right(fonts, &style, title, r.size.w as f32);
            let layout = fonts.layout(&text, &style, None);
            let x = r.loc.x - l.card.loc.x + (r.size.w - layout.size.w as f64) / 2.0;
            let y = r.loc.y - l.card.loc.y + (r.size.h - layout.size.h as f64) / 2.0;
            (layout, wisp::Point::new(x as f32, y as f32))
        })
        .collect();
    let (bg, fg) = (theme.window, theme.text);
    let radius = theme.corner_radius;
    let px = paint(
        &mut t.painter,
        fonts,
        w,
        h,
        bs,
        wisp::Color::rgba(0, 0, 0, 0),
        |p| {
            let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
            p.fill(r, wisp::Radii::all(radius), w8(bg, 1.0));
            p.border(r, wisp::Radii::all(radius), 1.0, w8(fg, 0.15));
            for (layout, at) in &lines {
                p.text(layout, *at, w8(fg, 1.0));
            }
        },
    );
    let buf = upload(&px, w * bs, h * bs, bs, false);
    cache.card = Some((key, buf.clone()));
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (1920, 1080).into())
    }

    #[test]
    fn cell_matches_kwin() {
        // Noto Sans 10 pt: grid unit 18 → 288×162 thumbnails, 298×208 cells.
        let l = layout(3, screen(), 18.0, 18.0);
        assert_eq!(l.cell, Size::from((298.0, 208.0)));
        assert_eq!(l.cols, 3);
        assert_eq!(l.rows_shown, 1);
        // Centred, dialog margins around the grid.
        assert!((l.card.loc.x + l.card.size.w / 2.0 - 960.0).abs() < 1e-9);
        assert_eq!(l.card.size.w, 3.0 * 298.0 + 8.0);
        // The content: 278 wide, 152 for the thumbnail over spacing and caption.
        let c = l.cell_rect(0);
        let t = l.thumb_area(c);
        assert_eq!((t.size.w, t.size.h), (278.0, 152.0));
        let cap = l.caption(c);
        assert_eq!(cap.loc.y + cap.size.h, c.loc.y + c.size.h - 10.0);
        // The icon straddles the thumbnail's bottom edge by a quarter.
        let i = l.icon(c);
        assert_eq!(i.loc.y + i.size.h - (t.loc.y + t.size.h), 16.0);
        assert_eq!(l.close(c).loc.x + 28.0, c.loc.x + c.size.w);
    }

    #[test]
    fn columns_follow_kwins_greedy_search() {
        // 1728 px wide: at most 5 columns of 298.
        let col = |n| columns(n, 5, 208.0, 756.0);
        assert_eq!(col(1), 1);
        assert_eq!(col(4), 4);
        assert_eq!(col(5), 5);
        // 6: 5 leaves 4 empty, 4 leaves 2, 3 leaves 0 → 3 (and 3² ≤ 6 + 0 stops).
        assert_eq!(col(6), 3);
        // 7: 5→3 empty, 4→1 empty; 3: 3² ≤ 7 + 1 stops → 4.
        assert_eq!(col(7), 4);
        assert_eq!(col(10), 5);
        // A screen narrower than one cell: no division by zero (T5).
        assert_eq!(columns(3, 0, 208.0, 756.0), 1);
        assert_eq!(columns(0, 5, 208.0, 756.0), 1);
        // The height limit stops the walk down.
        assert_eq!(columns(7, 5, 208.0, 300.0), 5);
    }

    #[test]
    fn many_windows_show_whole_rows() {
        let l = layout(30, screen(), 18.0, 18.0);
        assert_eq!(l.cols, 5);
        assert_eq!(l.rows_shown, 3);
        assert!(l.card.size.h <= 1080.0 * 0.7 + 2.0 * DIALOG_MARGIN);
        assert_eq!(l.slot_at(l.grid + Point::from((300.0, 210.0))), Some(6));
        assert_eq!(l.slot_at(l.grid + Point::from((-1.0, 0.0))), None);
        assert_eq!(
            l.slot_at(l.grid + Point::from((0.0, 3.0 * 208.0 + 1.0))),
            None
        );
    }
}
