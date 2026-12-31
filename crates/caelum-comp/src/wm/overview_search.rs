//! The overview's search field, as in
//! KWin's Overview (`Main.qml`): typing filters the windows (title or
//! application containing the text, case ignored); when none is left the
//! launcher's matches show instead under "No matching windows", and Enter
//! runs the selected one. Escape clears the text before it closes.
//!
//! The matches come from the shell's launcher search (KRunner's runners)
//! over IPC: each change of the text sends [`Event::OverviewSearch`] with a
//! new serial, the shell answers [`Request::OverviewResults`] with it, and
//! the newest answer is shown.
//! Choosing one sends [`Event::OverviewRun`]; the shell runs it.
//!
//! [`Request::OverviewResults`]: caelum_ipc::Request::OverviewResults

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use caelum_config::{Color, Theme};
use caelum_ipc::{Event, SearchMatch};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::{Window, WindowSurface};
use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point, Rectangle, Scale};

use super::overview::Overview;
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration::{Text, paint, upload};
use crate::state::State;

/// Kirigami's `gridUnit` and `largeSpacing` at the default font.
const GRID: f64 = 18.0;
const SPACING: f64 = 8.0;
/// The field: at most 20 grid units wide, a text field's height.
const FIELD_W: f64 = 20.0 * GRID;
const FIELD_H: f64 = 34.0;
/// A result row, and its icon.
const ROW_H: f64 = 2.0 * GRID;
const ICON: i32 = 22;
/// The "No matching windows" line.
const PLACEHOLDER_H: f64 = 3.0 * GRID;
/// How long Enter waits for runners still answering (Kickoff's
/// `launchMatchTimer`, `KickoffListView.qml`).
const ENTER_WAIT: Duration = Duration::from_millis(750);

/// What the search holds while the overview is open.
#[derive(Default)]
pub struct Search {
    pub text: String,
    /// The serial of the last query sent.
    pub serial: u64,
    /// The newest answer: its serial and matches.
    pub results: Option<(u64, Vec<SearchMatch>)>,
    /// The result chosen with the arrows or the pointer.
    pub selected: usize,
    /// The arrows or the pointer moved the selection since the text
    /// changed (else the first result is the one Enter runs).
    pub moved: bool,
    /// The answer shown says more will follow for its query.
    pub pending: bool,
    /// An Enter waiting for the runners: its timer's token.
    pub waiting: Option<u64>,
    cache: RefCell<Cache>,
}

#[derive(Default)]
struct Cache {
    text: Text,
    field: Option<(FieldKey, MemoryRenderBuffer)>,
    panel: Option<(PanelKey, MemoryRenderBuffer)>,
}

#[derive(Clone, PartialEq)]
struct FieldKey {
    text: String,
    w: i32,
    scale: i32,
    colors: (u32, u32, u32),
}

#[derive(Clone, PartialEq)]
struct PanelKey {
    rows: Vec<Row>,
    selected: Option<usize>,
    w: i32,
    scale: i32,
    colors: (u32, u32, u32),
}

/// A line of the results panel.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    /// A category's name over its matches (Milou's section).
    Header(String),
    /// Match `i`.
    Match(usize, String, String),
}

/// KWin's `WindowModel` filter: the caption, role, name or class contains
/// the text, case ignored (`query` lowercased).
pub fn matches_window(w: &Window, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut fields = vec![super::caption(w), super::app_id(w)];
    if let WindowSurface::X11(x) = w.underlying_surface() {
        fields.push(x.instance());
        fields.push(x.class());
    }
    fields.iter().any(|f| f.to_lowercase().contains(query))
}

/// The search field on an output (global logical).
pub fn field_rect(out: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
    let w = FIELD_W.min(out.size.w - 2.0 * SPACING).max(1.0);
    Rectangle::new(
        (out.loc.x + (out.size.w - w) / 2.0, out.loc.y + SPACING).into(),
        (w, FIELD_H).into(),
    )
}

/// Where the windows go: below the search bar.
pub fn heap_area(out: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    let top = (SPACING + FIELD_H) as i32;
    Rectangle::new(
        (out.loc.x, out.loc.y + top).into(),
        (out.size.w, (out.size.h - top).max(1)).into(),
    )
}

/// The rows of `matches`: grouped as the shell sent them, a header where
/// the category changes.
fn rows(matches: &[SearchMatch]) -> Vec<Row> {
    let mut out = Vec::new();
    let mut last: Option<&str> = None;
    for (i, m) in matches.iter().enumerate() {
        if !m.category.is_empty() && last != Some(m.category.as_str()) {
            out.push(Row::Header(m.category.clone()));
        }
        last = Some(m.category.as_str());
        out.push(Row::Match(i, m.text.clone(), m.subtext.clone()));
    }
    out
}

/// The results panel (half the output wide, centred) and how many rows fit.
fn panel_rect(out: Rectangle<f64, Logical>, rows: usize) -> (Rectangle<f64, Logical>, usize) {
    let top = out.loc.y + SPACING + FIELD_H + PLACEHOLDER_H;
    let room = ((out.loc.y + out.size.h - SPACING - top) / ROW_H)
        .floor()
        .max(0.0) as usize;
    let n = rows.min(room);
    let w = (out.size.w / 2.0).max(1.0);
    (
        Rectangle::new(
            (out.loc.x + (out.size.w - w) / 2.0, top).into(),
            (w, n as f64 * ROW_H).into(),
        ),
        n,
    )
}

/// A later answer to the query shown (runners that answer late): the rows
/// down to `anchor` (the row under the pointer, or the one the user chose)
/// stay where they are, each with the answer's newer text, so nothing the
/// user points at or has chosen moves; the answer's other matches follow
/// in its order. A match the answer no longer holds keeps its row there
/// (the shell still runs its id). Without an anchor the answer replaces
/// the list as it is.
fn keep_in_place(
    old: &[SearchMatch],
    new: Vec<SearchMatch>,
    anchor: Option<usize>,
) -> Vec<SearchMatch> {
    let Some(a) = anchor else {
        return new;
    };
    let mut rest = new;
    let mut out = Vec::with_capacity(rest.len() + a + 1);
    for m in old.iter().take(a + 1) {
        match rest.iter().position(|n| n.id == m.id) {
            Some(i) => out.push(rest.remove(i)),
            None => out.push(m.clone()),
        }
    }
    out.extend(rest);
    out
}

impl Search {
    /// `Request::OverviewResults` for `serial`, with the match under the
    /// pointer (`pointer`); false when it is not taken. The newest query's
    /// answer is kept (S2); a later answer to the same query is merged in
    /// place ([`keep_in_place`]).
    fn answer(
        &mut self,
        serial: u64,
        matches: Vec<SearchMatch>,
        pending: bool,
        pointer: Option<usize>,
    ) -> bool {
        // Answers to queries not yet sent are bogus; older ones are stale
        // unless nothing newer has come.
        if serial > self.serial || self.results.as_ref().is_some_and(|(r, _)| *r > serial) {
            return false;
        }
        if self.text.is_empty() {
            return false;
        }
        let matches = match self.results.take() {
            Some((r, old)) if r == serial => {
                let anchor = pointer.max(self.moved.then_some(self.selected));
                keep_in_place(&old, matches, anchor)
            }
            _ => {
                self.selected = 0;
                self.moved = false;
                matches
            }
        };
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        self.results = Some((serial, matches));
        self.pending = pending;
        true
    }

    /// Runners are still answering the newest query: its answer has not
    /// come, or the one shown says more will follow (Kickoff's
    /// `runnerModel.querying`).
    fn querying(&self) -> bool {
        self.results.as_ref().is_none_or(|(r, _)| *r != self.serial) || self.pending
    }

    /// The current match's text contains the query, case ignored.
    fn current_has_query(&self) -> bool {
        let q = self.text.trim().to_lowercase();
        self.results
            .as_ref()
            .and_then(|(_, m)| m.get(self.selected))
            .is_some_and(|m| m.text.to_lowercase().contains(&q))
    }

    /// Enter, as `KickoffListView`'s `Key_Return`: true to run the current
    /// match now (a second Enter while waiting, the runners done, or the
    /// current match containing the query); else it waits under `token`.
    fn enter(&mut self, token: u64) -> bool {
        if self.waiting.take().is_some() || !self.querying() || self.current_has_query() {
            return true;
        }
        self.waiting = Some(token);
        false
    }

    /// After an answer: a waiting Enter goes once the query has finished
    /// (`onQueryFinished`) or the current match contains the query
    /// (`onCurrentItemChanged`).
    fn enter_ready(&mut self) -> bool {
        let go = self.waiting.is_some() && (!self.querying() || self.current_has_query());
        if go {
            self.waiting = None;
        }
        go
    }

    /// The wait `token` ran out: the current match runs, whatever it is.
    fn enter_timeout(&mut self, token: u64) -> bool {
        let go = self.waiting == Some(token);
        if go {
            self.waiting = None;
        }
        go
    }

    /// The matches shown: the heap is empty and there is text.
    fn shown(&self, heap_empty: bool) -> Option<&[SearchMatch]> {
        if !heap_empty || self.text.is_empty() {
            return None;
        }
        self.results
            .as_ref()
            .map(|(_, m)| m.as_slice())
            .filter(|m| !m.is_empty())
    }
}

fn rgba(c: Color) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

fn w8(c: Color, alpha: f32) -> wisp::Color {
    wisp::Color::rgba(c.r, c.g, c.b, (c.a as f32 * alpha).round() as u8)
}

fn style(theme: &Theme, scale: f32) -> wisp::text::TextStyle {
    wisp::text::TextStyle {
        size: theme.font_size * 96.0 / 72.0 * scale,
        line_height: 1.0,
        ..Default::default()
    }
}

fn field_raster(
    cache: &mut Cache,
    theme: &Theme,
    text: &str,
    w: i32,
    bs: i32,
) -> MemoryRenderBuffer {
    let key = FieldKey {
        text: text.to_owned(),
        w,
        scale: bs,
        colors: (rgba(theme.window), rgba(theme.text), rgba(theme.accent)),
    };
    if let Some((k, b)) = &cache.field
        && *k == key
    {
        return b.clone();
    }
    let h = FIELD_H as i32;
    let st = style(theme, 1.0);
    let mut t = cache.text.family(&theme.font);
    let t = &mut *t;
    let fonts = &mut t.fonts;
    let (shown, alpha) = if text.is_empty() {
        ("Search…", 0.6)
    } else {
        (text, 1.0)
    };
    let layout = fonts.layout(shown, &st, None);
    let tw = layout.size.w;
    let ty = (h as f32 - layout.size.h) / 2.0;
    // The text keeps its end in view when it is longer than the field.
    let pad = 10.0_f32;
    let tx = pad.min(w as f32 - pad - tw - 2.0);
    let (bg, fg, accent) = (theme.window, theme.text, theme.accent);
    let radius = theme.corner_radius;
    let typed = !text.is_empty();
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
            p.border(r, wisp::Radii::all(radius), 1.0, w8(accent, 1.0));
            p.text(&layout, wisp::Point::new(tx, ty), w8(fg, alpha));
            // The caret, after the text (at the start for the placeholder).
            let cx = if typed { tx + tw + 1.0 } else { pad };
            p.fill(
                wisp::Rect::new(cx, ty, 1.0, layout.size.h),
                wisp::Radii::all(0.0),
                w8(fg, 1.0),
            );
        },
    );
    let buf = upload(&px, w * bs, h * bs, bs, false);
    cache.field = Some((key, buf.clone()));
    buf
}

/// The "No matching windows" line and the result rows (texts only; the
/// icons are drawn over it).
fn panel_raster(cache: &mut Cache, theme: &Theme, key: PanelKey, h: i32) -> MemoryRenderBuffer {
    if let Some((k, b)) = &cache.panel
        && *k == key
    {
        return b.clone();
    }
    let (w, bs) = (key.w, key.scale);
    let st = style(theme, 1.0);
    let small = style(theme, 0.85);
    let mut t = cache.text.family(&theme.font);
    let t = &mut *t;
    let fonts = &mut t.fonts;
    let placeholder = fonts.layout("No matching windows", &style(theme, 1.4), None);
    let text_x = 8.0 + ICON as f32 + 10.0;
    let mut lines = Vec::new();
    for (i, row) in key.rows.iter().enumerate() {
        let y = PLACEHOLDER_H as f32 + i as f32 * ROW_H as f32;
        match row {
            Row::Header(c) => {
                let l = fonts.layout(c, &small, None);
                lines.push((
                    l,
                    wisp::Point::new(8.0, y + (ROW_H as f32 - small.size) / 2.0),
                    0.7,
                ));
            }
            Row::Match(_, text, sub) => {
                let l = fonts.layout(text, &st, None);
                if sub.is_empty() {
                    lines.push((
                        l,
                        wisp::Point::new(text_x, y + (ROW_H as f32 - st.size) / 2.0),
                        1.0,
                    ));
                } else {
                    let s = fonts.layout(sub, &small, None);
                    lines.push((l, wisp::Point::new(text_x, y + 2.0), 1.0));
                    lines.push((
                        s,
                        wisp::Point::new(text_x, y + ROW_H as f32 / 2.0 + 1.0),
                        0.7,
                    ));
                }
            }
        }
    }
    let selected_y = key
        .selected
        .map(|i| PLACEHOLDER_H as f32 + i as f32 * ROW_H as f32);
    let (bg, fg, accent) = (theme.window, theme.text, theme.accent);
    let radius = theme.corner_radius;
    let rows_h = h as f32 - PLACEHOLDER_H as f32;
    let px = paint(
        &mut t.painter,
        fonts,
        w,
        h,
        bs,
        wisp::Color::rgba(0, 0, 0, 0),
        |p| {
            let px = (w as f32 - placeholder.size.w) / 2.0;
            let py = (PLACEHOLDER_H as f32 - placeholder.size.h) / 2.0;
            p.text(
                &placeholder,
                wisp::Point::new(px, py),
                w8(Color::rgb(255, 255, 255), 0.9),
            );
            if rows_h > 0.0 {
                let r = wisp::Rect::new(0.0, PLACEHOLDER_H as f32, w as f32, rows_h);
                p.fill(r, wisp::Radii::all(radius), w8(bg, 0.95));
            }
            if let Some(y) = selected_y {
                let r = wisp::Rect::new(2.0, y + 2.0, w as f32 - 4.0, ROW_H as f32 - 4.0);
                p.fill(r, wisp::Radii::all(radius), w8(accent, 0.35));
            }
            for (l, at, a) in &lines {
                p.text(l, *at, w8(fg, *a));
            }
        },
    );
    let buf = upload(&px, w * bs, h * bs, bs, false);
    cache.panel = Some((key, buf.clone()));
    buf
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
        Err(e) => tracing::warn!("overview search texture: {e:?}"),
    }
}

/// The field, and the results when no window matches, top first.
pub fn push_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    ov: &Overview,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let alpha = ov.motion.value() as f32;
    if alpha <= 0.0 {
        return;
    }
    let theme = &scene.config.theme;
    let bs = scale.x.ceil().max(1.0) as i32;
    let geo = ov.search_area(out_geo.to_f64());
    let s = &ov.search;
    let mut cache = s.cache.borrow_mut();
    let _ = output;
    let heap_empty = ov.slots.is_empty();
    if let Some(matches) = s.shown(heap_empty) {
        let all = rows(matches);
        let (rect, n) = panel_rect(geo, all.len());
        let shown: Vec<Row> = all.into_iter().take(n).collect();
        let selected = shown
            .iter()
            .position(|r| matches!(r, Row::Match(i, ..) if *i == s.selected));
        let w = rect.size.w.round() as i32;
        let h = (PLACEHOLDER_H + n as f64 * ROW_H) as i32;
        let key = PanelKey {
            rows: shown.clone(),
            selected,
            w,
            scale: bs,
            colors: (rgba(theme.window), rgba(theme.text), rgba(theme.accent)),
        };
        let at = Point::from((rect.loc.x, rect.loc.y - PLACEHOLDER_H));
        // Icons over the rows.
        {
            let mut deco = scene.wm.deco.borrow_mut();
            for (k, r) in shown.iter().enumerate() {
                let Row::Match(i, ..) = r else { continue };
                let icon = &matches[*i].icon;
                if icon.is_empty() {
                    continue;
                }
                if let Some(b) = deco.icon(icon, &theme.icon_theme, ICON, bs) {
                    let b = b.clone();
                    let y = rect.loc.y + k as f64 * ROW_H + (ROW_H - ICON as f64) / 2.0;
                    push_mem(
                        renderer,
                        out,
                        &b,
                        (rect.loc.x + 8.0, y).into(),
                        alpha,
                        out_geo,
                        scale,
                    );
                }
            }
        }
        let buf = panel_raster(&mut cache, theme, key, h);
        push_mem(renderer, out, &buf, at, alpha, out_geo, scale);
    } else if heap_empty && !s.text.is_empty() {
        let (rect, _) = panel_rect(geo, 0);
        let key = PanelKey {
            rows: Vec::new(),
            selected: None,
            w: rect.size.w.round() as i32,
            scale: bs,
            colors: (rgba(theme.window), rgba(theme.text), rgba(theme.accent)),
        };
        let buf = panel_raster(&mut cache, theme, key, PLACEHOLDER_H as i32);
        let at = Point::from((rect.loc.x, rect.loc.y - PLACEHOLDER_H));
        push_mem(renderer, out, &buf, at, alpha, out_geo, scale);
    }
    let f = field_rect(geo);
    let buf = field_raster(&mut cache, theme, &s.text, f.size.w.round() as i32, bs);
    push_mem(renderer, out, &buf, f.loc, alpha, out_geo, scale);
}

impl State {
    /// A typed character while the overview is open; false if it is not
    /// text (the key then works as usual).
    pub fn wm_overview_type(&mut self, ch: Option<char>, plain: bool) -> bool {
        let Some(ov) = &mut self.wm.overview else {
            return false;
        };
        match ch {
            // The grid's field is read-only (`readOnly: gridVal == 1`).
            Some(c) if plain && !c.is_control() && ov.grid => true,
            Some(c) if plain && !c.is_control() => {
                ov.search.text.push(c);
                self.wm_overview_text_changed();
                true
            }
            _ => false,
        }
    }

    /// BackSpace: one character less; false with nothing to delete.
    pub fn wm_overview_backspace(&mut self) -> bool {
        let Some(ov) = &mut self.wm.overview else {
            return false;
        };
        if ov.search.text.pop().is_none() {
            return false;
        }
        self.wm_overview_text_changed();
        true
    }

    /// Escape with text: the text goes, the overview stays.
    pub fn wm_overview_clear(&mut self) -> bool {
        let Some(ov) = &mut self.wm.overview else {
            return false;
        };
        if ov.search.text.is_empty() {
            return false;
        }
        ov.search.text.clear();
        self.wm_overview_text_changed();
        true
    }

    /// The text changed: windows filtered again, the first selected, the
    /// launcher asked (S1: each query from scratch).
    fn wm_overview_text_changed(&mut self) {
        let Some(ov) = &mut self.wm.overview else {
            return;
        };
        ov.search.serial += 1;
        ov.search.selected = 0;
        ov.search.moved = false;
        if ov.search.text.is_empty() {
            ov.search.results = None;
        }
        let event = Event::OverviewSearch {
            serial: ov.search.serial,
            query: ov.search.text.clone(),
        };
        ov.selected = None;
        self.wm_overview_refresh();
        if let Some(ov) = &mut self.wm.overview
            && !ov.search.text.is_empty()
            && !ov.slots.is_empty()
        {
            ov.selected = Some(0);
        }
        self.ipc_broadcast(&event);
        self.queue_redraw_all();
    }

    /// `Request::OverviewResults`: the newest query's answer is shown (S2),
    /// a later answer to it merged in place ([`Search::answer`]).
    pub fn wm_overview_results(&mut self, serial: u64, matches: Vec<SearchMatch>, pending: bool) {
        let pointer = self.wm_overview_result_at(self.pointer.current_location());
        let Some(ov) = &mut self.wm.overview else {
            return;
        };
        if !ov.search.answer(serial, matches, pending, pointer) {
            return;
        }
        let go = ov.search.enter_ready();
        self.queue_redraw_all();
        if go {
            self.wm_overview_run_now();
        }
    }

    /// Enter with no window left: the selected match runs now, or once the
    /// runners still answering have (at most [`ENTER_WAIT`]), so a fast
    /// "text, Enter" runs what KRunner would.
    pub fn wm_overview_run(&mut self) {
        static TOKEN: AtomicU64 = AtomicU64::new(0);
        let token = TOKEN.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(ov) = &mut self.wm.overview else {
            return;
        };
        if ov.search.text.is_empty() {
            return;
        }
        if ov.search.enter(token) {
            self.wm_overview_run_now();
            return;
        }
        let timer =
            self.loop_handle
                .insert_source(Timer::from_duration(ENTER_WAIT), move |_, _, state| {
                    if state
                        .wm
                        .overview
                        .as_mut()
                        .is_some_and(|ov| ov.search.enter_timeout(token))
                    {
                        state.wm_overview_run_now();
                    }
                    TimeoutAction::Drop
                });
        if let Err(e) = timer {
            tracing::warn!("overview Enter timer: {e}");
            if let Some(ov) = &mut self.wm.overview {
                ov.search.waiting = None;
            }
            self.wm_overview_run_now();
        }
    }

    /// The matches the results panel shows now (no window left).
    fn wm_overview_shown_results(&self) -> Option<usize> {
        let ov = self.wm.overview.as_ref()?;
        if !ov.slots.is_empty() {
            return None;
        }
        ov.search.shown(true).map(<[_]>::len)
    }

    /// Run the selected match now (a click, or Enter's turn).
    fn wm_overview_run_now(&mut self) -> bool {
        if self.wm_overview_shown_results().is_none() {
            return false;
        }
        let Some(ov) = &self.wm.overview else {
            return false;
        };
        let Some((serial, matches)) = &ov.search.results else {
            return false;
        };
        let Some(m) = matches.get(ov.search.selected) else {
            return false;
        };
        let event = Event::OverviewRun {
            serial: *serial,
            id: m.id.clone(),
        };
        self.ipc_broadcast(&event);
        self.wm_overview_close(None);
        true
    }

    /// Up and Down through the matches; false if none are shown.
    pub fn wm_overview_result_step(&mut self, back: bool) -> bool {
        let Some(n) = self.wm_overview_shown_results().filter(|&n| n > 0) else {
            return false;
        };
        if let Some(ov) = &mut self.wm.overview {
            let s = &mut ov.search;
            s.selected = if back {
                (s.selected + n - 1) % n
            } else {
                (s.selected + 1) % n
            };
            s.moved = true;
        }
        self.queue_redraw_all();
        true
    }

    /// The match under `p`, if the results show there.
    fn wm_overview_result_at(&self, p: Point<f64, Logical>) -> Option<usize> {
        let ov = self.wm.overview.as_ref()?;
        let n = self.wm_overview_shown_results()?;
        let matches = &ov.search.results.as_ref()?.1;
        let output = self.output_at(p)?;
        let geo = ov.search_area(self.space.output_geometry(&output)?.to_f64());
        let all = rows(&matches[..n]);
        let (rect, shown) = panel_rect(geo, all.len());
        if !rect.contains(p) {
            return None;
        }
        let k = ((p.y - rect.loc.y) / ROW_H) as usize;
        match all.get(k).filter(|_| k < shown)? {
            Row::Match(i, ..) => Some(*i),
            Row::Header(_) => None,
        }
    }

    /// Pointer motion: the match under it is selected.
    pub fn wm_overview_result_hover(&mut self, p: Point<f64, Logical>) {
        if let Some(i) = self.wm_overview_result_at(p)
            && let Some(ov) = &mut self.wm.overview
            && ov.search.selected != i
        {
            ov.search.selected = i;
            ov.search.moved = true;
            self.queue_redraw_all();
        }
    }

    /// A press on a match runs it; false elsewhere.
    pub fn wm_overview_result_click(&mut self, p: Point<f64, Logical>) -> bool {
        let Some(i) = self.wm_overview_result_at(p) else {
            return false;
        };
        if let Some(ov) = &mut self.wm.overview {
            ov.search.selected = i;
        }
        self.wm_overview_run_now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(text: &str, category: &str) -> SearchMatch {
        SearchMatch {
            id: text.into(),
            text: text.into(),
            category: category.into(),
            ..SearchMatch::default()
        }
    }

    #[test]
    fn field_is_centred_and_at_most_twenty_units() {
        let out = Rectangle::new((0.0, 0.0).into(), (1920.0, 1080.0).into());
        let f = field_rect(out);
        assert_eq!(f.size.w, 360.0);
        assert_eq!(f.loc.x, (1920.0 - 360.0) / 2.0);
        let narrow = Rectangle::new((0.0, 0.0).into(), (300.0, 600.0).into());
        assert_eq!(field_rect(narrow).size.w, 300.0 - 16.0);
        let heap = heap_area(Rectangle::new((0, 0).into(), (1920, 1080).into()));
        assert!(heap.loc.y as f64 >= f.loc.y + f.size.h);
    }

    #[test]
    fn rows_group_by_category() {
        let r = rows(&[
            m("Firefox", "Applications"),
            m("Files", "Applications"),
            m("2+2", "Calculator"),
        ]);
        assert_eq!(
            r,
            vec![
                Row::Header("Applications".into()),
                Row::Match(0, "Firefox".into(), String::new()),
                Row::Match(1, "Files".into(), String::new()),
                Row::Header("Calculator".into()),
                Row::Match(2, "2+2".into(), String::new()),
            ]
        );
    }

    #[test]
    fn panel_keeps_rows_on_screen() {
        let out = Rectangle::new((0.0, 0.0).into(), (1920.0, 400.0).into());
        let (rect, n) = panel_rect(out, 50);
        assert!(rect.loc.y + rect.size.h <= 400.0);
        assert_eq!(rect.size.w, 960.0);
        assert!(n < 50);
    }

    fn ids(s: &Search) -> Vec<&str> {
        s.results
            .as_ref()
            .map(|(_, m)| m.iter().map(|m| m.id.as_str()).collect())
            .unwrap_or_default()
    }

    /// Late runners' answers to the query shown: without the user on the
    /// list they replace it; with the pointer or a chosen row on it, the
    /// rows down to there stay (newer texts included) and the rest follow.
    #[test]
    fn late_answers_keep_the_rows_the_user_is_on() {
        let mut s = Search {
            text: "ko".into(),
            serial: 3,
            ..Search::default()
        };
        assert!(s.answer(3, vec![m("a", "A"), m("b", "A"), m("c", "B")], false, None));
        // Nobody on the list: the new order, the first selected.
        assert!(s.answer(
            3,
            vec![m("z", "Z"), m("a", "A"), m("b", "A"), m("c", "B")],
            false,
            None
        ));
        assert_eq!(ids(&s), ["z", "a", "b", "c"]);
        assert_eq!(s.selected, 0);
        // The arrows chose "b": "z", "a", "b" stay; "y" ranks first but
        // comes after them; "b"'s newer text replaces its old one.
        s.selected = 2;
        s.moved = true;
        let mut b = m("b", "A");
        b.text = "b, newer".into();
        assert!(s.answer(
            3,
            vec![m("y", "Y"), m("z", "Z"), m("a", "A"), b, m("c", "B")],
            false,
            None
        ));
        assert_eq!(ids(&s), ["z", "a", "b", "y", "c"]);
        assert_eq!(
            (s.selected, s.results.as_ref().unwrap().1[2].text.as_str()),
            (2, "b, newer")
        );
        // The pointer over the fourth row holds it too; a row gone from the
        // answer keeps its place.
        assert!(s.answer(
            3,
            vec![m("x", "X"), m("y", "Y"), m("c", "B")],
            false,
            Some(3)
        ));
        assert_eq!(ids(&s), ["z", "a", "b", "y", "x", "c"]);
        assert_eq!(s.selected, 2);
        // A new query starts over; a future answer is refused, and an older
        // one dropped once the new query's has come.
        s.serial = 4;
        assert!(!s.answer(5, vec![m("future", "")], false, None));
        assert!(s.answer(4, vec![m("q", "Q")], false, Some(0)));
        assert_eq!((ids(&s), s.selected, s.moved), (vec!["q"], 0, false));
        assert!(!s.answer(3, vec![m("old", "")], false, None));
    }

    /// Kickoff's Enter wait: while runners answer and the current match
    /// lacks the query, Enter waits; a later answer whose current match
    /// has it, or the last answer, lets Enter go; else the 750 ms run out
    /// and the current match runs.
    #[test]
    fn enter_waits_for_late_runners() {
        let mut s = Search {
            text: "fire".into(),
            serial: 1,
            ..Search::default()
        };
        let current = |s: &Search| s.results.as_ref().unwrap().1[s.selected].id.clone();
        // An answer within the window brings a match with the query first.
        assert!(s.answer(1, vec![m("Calculator", "C")], true, None));
        assert!(!s.enter(7));
        assert_eq!(s.waiting, Some(7));
        assert!(s.answer(1, vec![m("Firefox", "A"), m("Calculator", "C")], true, None));
        assert!(s.enter_ready());
        assert_eq!((current(&s), s.waiting), ("Firefox".to_owned(), None));
        assert!(!s.enter_timeout(7), "the timer then finds nothing to run");
        // The last answer lets it go, the query or not.
        s.serial = 2;
        assert!(s.answer(2, vec![m("Calculator", "C")], true, None));
        assert!(!s.enter(8));
        assert!(s.answer(2, vec![m("Calculator", "C")], true, None));
        assert!(!s.enter_ready(), "still answering, no query in it");
        assert!(s.answer(2, vec![m("Calculator", "C")], false, None));
        assert!(s.enter_ready());
        // No answer within the window: the timeout runs the current match.
        s.serial = 3;
        assert!(s.answer(3, vec![m("Calculator", "C")], true, None));
        assert!(!s.enter(9));
        assert!(!s.enter_timeout(8), "another wait's timer");
        assert!(s.enter_timeout(9));
        assert_eq!(s.waiting, None);
        // A second Enter while waiting runs at once.
        assert!(!s.enter(10));
        assert!(s.enter(11));
        // The newest query not answered yet (the older answer still shown):
        // Enter waits.
        s.serial = 4;
        assert!(!s.enter(12));
        assert!(s.enter_timeout(12));
        // Runners done, or the current match holding the query: at once.
        assert!(s.answer(4, vec![m("Calculator", "C")], false, None));
        assert!(s.enter(13));
        s.serial = 5;
        assert!(s.answer(5, vec![m("Firefox", "A")], true, None));
        assert!(s.enter(14));
    }

    #[test]
    fn keep_in_place_without_anchor_is_the_answer() {
        let new = vec![m("b", ""), m("a", "")];
        assert_eq!(
            keep_in_place(&[m("a", ""), m("b", "")], new.clone(), None),
            new
        );
        // An anchor past the old list keeps all of it.
        let kept = keep_in_place(&[m("a", "")], vec![m("b", ""), m("a", "")], Some(5));
        assert_eq!(
            kept.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn results_show_only_without_windows_and_with_text() {
        let mut s = Search {
            text: "fi".into(),
            serial: 2,
            results: Some((2, vec![m("Firefox", "Applications")])),
            ..Search::default()
        };
        assert!(s.shown(true).is_some());
        assert!(s.shown(false).is_none());
        s.text.clear();
        assert!(s.shown(true).is_none());
    }
}
