//! The overview (Meta+W): an exposé of the current desktop's windows, each
//! drawn from its own textures scaled into a grid (D8). No offscreen pass
//! and no copies: every element of a window is drawn as a `wm::thumb`
//! thumbnail (box-filtered, as the switcher's) about the window's target
//! corner. The layout is computed when the overview opens and when windows
//! come or go, never per frame.
//!
//! Like KWin's Overview: minimized windows are shown too, panels are not,
//! the desktop behind is dimmed; a click (or Enter on the selection)
//! activates a window and closes, a click on empty space or Escape closes.
//! The pointer and keyboard go to the overview, not to clients.
//!
//! It opens and closes as KWin's does: the
//! windows move between where they are and their slots with InOutCubic,
//! the dim follows OutCubic, both over 300 ms; minimized windows fade in.
//! Closing runs the same motion backward from wherever it is, with the
//! overview already gone for input (`wm::fx` keeps it until it ends).
//!
//! Across its top it has KWin's desktop bar, and Meta+G shows it as the
//! desktop grid (`wm::overview_desktops`).
//!
//! It is also KWin's window view (Present Windows): the same heap of
//! another `PresentScope`, every desktop's windows or the active
//! application's. Windows of other desktops come at full opacity from
//! where they would be, below this desktop's (KWin's `z · 0.001`). Shown
//! windows the scope leaves out (other applications, `skipSwitcher` ones)
//! stay where they are, under the heap, as KWin's delegates that are not
//! laid out; windows the search leaves out go, as there.

use std::cell::RefCell;

use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Scale, Size};

use caelum_config::PresentScope;

use super::fx::{Curve, Timeline, animation_time};
use super::render::premul;
use super::{WmData, close};
use crate::render::{CaelumElement, Scene};
use crate::state::State;

/// Space between windows and around the grid (logical px).
const GAP: f64 = 32.0;
/// The selection outline's width.
const OUTLINE: i32 = 3;
/// KWin's `QuickSceneEffect` animation duration.
const MOTION_MS: u32 = 300;
/// The dim over the desktop when fully open.
const DIM: f32 = 0.55;

/// One window's place in the overview.
pub struct Slot {
    pub window: Window,
    pub output: Output,
    /// Where its frame (title bar included) is drawn, global logical.
    pub target: Rectangle<f64, Logical>,
    pub scale: f64,
}

/// A window held with the left button (KWin's `DragManager`): a tap
/// activates it; moved past Qt's drag distance, it follows the pointer
/// and drops onto a desktop of the bar or the grid.
pub struct Drag {
    pub slot: usize,
    pub window: Window,
    pub press: Point<f64, Logical>,
    pub at: Point<f64, Logical>,
    pub active: bool,
    /// The heap's top, toward which the overview shrinks it (its
    /// `targetScale`); none in the grid.
    pub top: Option<f64>,
}

/// KWin's `targetScale` of a window dragged from `press` to `at` (heights):
/// the share of the way from the heap's `top` to the press that is left,
/// at least a tenth.
fn drag_shrink(top: Option<f64>, press: f64, at: f64) -> f64 {
    let Some(top) = top else {
        return 1.0;
    };
    let from = press - top;
    if from <= 0.0 {
        return 0.1;
    }
    ((at - top) / from).clamp(0.1, 1.0)
}

/// `QStyleHints::startDragDistance`'s default.
const DRAG_DISTANCE: f64 = 10.0;

/// The overview while it is open (or closing, in `wm::fx`).
pub struct Overview {
    /// Bottom of the stack first.
    pub slots: Vec<Slot>,
    /// The slot under the pointer or chosen with the arrows.
    pub selected: Option<usize>,
    bufs: RefCell<Vec<SolidColorBuffer>>,
    /// The windows' way from their places to their slots.
    pub motion: Timeline,
    /// The dim's.
    pub dim: Timeline,
    /// The search field's text and the launcher's matches.
    pub search: super::overview_search::Search,
    /// Which windows it lays out.
    pub scope: PresentScope,
    /// Opened as the window view (Present Windows: `effects.windowview`'s
    /// settings), not the overview (Meta+W: `effects.overview`'s).
    pub view: bool,
    /// The application of the window active when the scope was chosen.
    app: Option<String>,
    /// Shown windows of this desktop it leaves where they are, bottom
    /// first.
    pub kept: Vec<Window>,
    /// Opened as the desktop grid (Meta+G).
    pub grid: bool,
    /// The desktop bar's thumbnails, or the grid's desktops.
    pub desktops: super::overview_desktops::Desktops,
    pub drag: Option<Drag>,
}

impl Overview {
    fn new(ms: u32) -> Overview {
        Overview {
            slots: Vec::new(),
            selected: None,
            bufs: RefCell::default(),
            motion: Timeline::new(ms, Curve::InOutCubic),
            dim: Timeline::new(ms, Curve::OutCubic),
            search: Default::default(),
            scope: PresentScope::Desktop,
            view: false,
            app: None,
            kept: Vec::new(),
            grid: false,
            desktops: Default::default(),
            drag: None,
        }
    }

    /// The dragged window's slot, and where its frame is drawn at what
    /// scale, while it follows the pointer (the point held under it).
    pub fn dragged(&self) -> Option<(usize, Point<f64, Logical>, f64)> {
        let d = self.drag.as_ref().filter(|d| d.active)?;
        let slot = self.slots.get(d.slot).filter(|s| s.window == d.window)?;
        let f = drag_shrink(d.top, d.press.y, d.at.y);
        let held = d.press - slot.target.loc;
        let loc = d.at - Point::from((held.x * f, held.y * f));
        Some((d.slot, loc, slot.scale * f))
    }

    /// The desktop bar is shown: in the overview, not the window view or
    /// the grid.
    pub fn bar_shown(&self) -> bool {
        !self.view && !self.grid
    }

    /// What the search field and the windows have of the output at `out`:
    /// below the desktop bar when it is shown.
    pub fn search_area(&self, out: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        if !self.bar_shown() {
            return out;
        }
        let top = super::overview_desktops::BAR_ROOM;
        Rectangle::new(
            (out.loc.x, out.loc.y + top).into(),
            (out.size.w, (out.size.h - top).max(1.0)).into(),
        )
    }

    /// Runs the opening (`false`) or closing motion from where it is.
    fn run_backward(&mut self, backward: bool) {
        self.motion.set_backward(backward);
        self.dim.set_backward(backward);
    }

    /// The closing motion has ended.
    pub fn closed(&self) -> bool {
        self.motion.backward() && self.motion.done() && self.dim.done()
    }

    pub fn moving(&self) -> bool {
        !self.motion.done() || !self.dim.done()
    }
}

/// The grid: frames (sizes and centres) laid out in `area`, returned in the
/// input order. Rows r ∈ 1..=n with ⌈n/r⌉ columns; the r with the largest
/// total shown area Σ s²·w·h wins, s = min(1, cell_w/w, cell_h/h). Windows
/// keep their spatial order (by centre, row-major) so each moves least, and
/// a short last row is centred.
pub fn layout(
    frames: &[Rectangle<i32, Logical>],
    area: Rectangle<i32, Logical>,
) -> Vec<(Rectangle<f64, Logical>, f64)> {
    let n = frames.len();
    if n == 0 {
        return Vec::new();
    }
    let (aw, ah) = (area.size.w as f64, area.size.h as f64);
    let fit = |w: i32, h: i32, cw: f64, ch: f64| {
        (cw / w.max(1) as f64).min(ch / h.max(1) as f64).min(1.0)
    };
    let grid = |cols: usize| {
        let rows = n.div_ceil(cols);
        let cw = (aw - GAP * (cols as f64 + 1.0)) / cols as f64;
        let ch = (ah - GAP * (rows as f64 + 1.0)) / rows as f64;
        (rows, cw.max(1.0), ch.max(1.0))
    };
    let shown = |cols: usize| {
        let (_, cw, ch) = grid(cols);
        frames
            .iter()
            .map(|f| {
                let s = fit(f.size.w, f.size.h, cw, ch);
                s * s * f.size.w as f64 * f.size.h as f64
            })
            .sum::<f64>()
    };
    let cols = (1..=n)
        .map(|r| n.div_ceil(r))
        .fold((0usize, f64::MIN), |best, c| {
            let a = shown(c);
            if a > best.1 { (c, a) } else { best }
        })
        .0;
    let (rows, cw, ch) = grid(cols);
    let centre = |f: &Rectangle<i32, Logical>| {
        (
            f.loc.x as f64 + f.size.w as f64 / 2.0,
            f.loc.y as f64 + f.size.h as f64 / 2.0,
        )
    };
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| centre(&frames[a]).1.total_cmp(&centre(&frames[b]).1));
    let mut out = vec![(Rectangle::default(), 1.0); n];
    for (row, chunk) in order.chunks_mut(cols).enumerate() {
        chunk.sort_by(|&a, &b| centre(&frames[a]).0.total_cmp(&centre(&frames[b]).0));
        let shift = (cols - chunk.len()) as f64 * (cw + GAP) / 2.0;
        for (col, &i) in chunk.iter().enumerate() {
            let f = frames[i];
            let s = fit(f.size.w, f.size.h, cw, ch);
            let (w, h) = (f.size.w as f64 * s, f.size.h as f64 * s);
            let cx = area.loc.x as f64 + GAP + col as f64 * (cw + GAP) + shift;
            let cy = area.loc.y as f64 + GAP + row as f64 * (ch + GAP);
            let loc = Point::from((cx + (cw - w) / 2.0, cy + (ch - h) / 2.0));
            out[i] = (Rectangle::new(loc, Size::from((w, h))), s);
        }
    }
    debug_assert!(order.len().div_ceil(cols) == rows);
    out
}

impl State {
    /// The overview (Meta+W), while Plasma has it on.
    pub fn wm_toggle_overview(&mut self) {
        if self.config.effects.overview.enabled {
            self.wm_present(false, false, PresentScope::Desktop);
        }
    }

    /// The desktop grid (Meta+G), the overview's other mode.
    pub fn wm_toggle_grid(&mut self) {
        if self.config.effects.overview.enabled {
            self.wm_present(false, true, PresentScope::AllDesktops);
        }
    }

    /// The window view's Present Windows, while Plasma has it on.
    pub fn wm_present_windows(&mut self, scope: PresentScope) {
        if self.config.effects.windowview.enabled {
            self.wm_present(true, false, scope);
        }
    }

    /// KWin's `toggleMode`: opens on `scope`; open on another scope (or as
    /// the other effect or mode), it switches to it; on the same one, it
    /// closes.
    fn wm_present(&mut self, view: bool, grid: bool, scope: PresentScope) {
        let app = self.active_window.as_ref().map(super::app_id);
        if let Some(ov) = &mut self.wm.overview {
            if (ov.view, ov.grid, ov.scope) == (view, grid, scope) {
                self.wm_overview_close(None);
            } else {
                ov.scope = scope;
                ov.view = view;
                ov.grid = grid;
                ov.app = app;
                // The grid's search field takes no text.
                if grid {
                    ov.search = Default::default();
                }
                self.wm_overview_refresh();
            }
            return;
        }
        // Reopened while closing: back from where it is.
        let mut ov = match self.wm.fx.overview_out.take() {
            Some(mut ov) => {
                ov.run_backward(false);
                ov
            }
            None => Overview::new(animation_time(
                self.config.windows.animation_factor,
                MOTION_MS,
            )),
        };
        // KWin's overview opens with an empty search.
        ov.search = Default::default();
        ov.scope = scope;
        ov.view = view;
        ov.grid = grid;
        ov.app = app;
        self.wm.overview = Some(ov);
        self.wm_overview_refresh();
        self.queue_redraw_all();
    }

    /// Lays the windows out again (opened, or windows came or went).
    pub fn wm_overview_refresh(&mut self) {
        let Some(mut old) = self.wm.overview.take() else {
            return;
        };
        let selected = old
            .selected
            .and_then(|i| old.slots.get(i))
            .map(|s| s.window.clone());
        // `IgnoreMinimized` of the effect that opened it; the overview's
        // `FilterWindows` off leaves the search to the launcher.
        let fx = &self.config.effects;
        let (ignore_minimized, filter) = if old.view {
            (fx.windowview.ignore_minimized, true)
        } else {
            (fx.overview.ignore_minimized, fx.overview.filter_windows)
        };
        let query = if filter {
            old.search.text.to_lowercase()
        } else {
            String::new()
        };
        let (scope, app) = (old.scope, old.app.as_deref());
        let mut windows = Vec::new();
        let mut kept = Vec::new();
        for w in &self.wm.stack {
            let here = self.wm.on_current_desktop(w);
            let minimized = WmData::get(w).minimized.get();
            // The search takes windows out altogether.
            if !self.wm.on_current_activity(w)
                || !super::overview_search::matches_window(w, &query)
                || (ignore_minimized && minimized)
            {
                continue;
            }
            // KWin's window heap leaves `skipSwitcher` windows out (and
            // keeps out every type but normal and dialog).
            let laid = in_scope(scope, here, app == Some(super::app_id(w).as_str()))
                && !super::focus::skips_switcher(w);
            if laid {
                windows.push(w.clone());
            } else if here && !minimized {
                kept.push(w.clone());
            }
        }
        // Other desktops' windows under this one's, each set in its order.
        windows.sort_by_key(|w| self.wm.on_current_desktop(w));
        let mut slots = Vec::new();
        let mut desktops = std::mem::take(&mut old.desktops);
        desktops.cells.clear();
        desktops.add.clear();
        let count = self.wm_desktop_count();
        for output in self.space.outputs().cloned().collect::<Vec<_>>() {
            let Some(geo) = self.space.output_geometry(&output) else {
                continue;
            };
            let mine: Vec<Window> = windows
                .iter()
                .filter(|w| self.wm_output_of(w).as_ref() == Some(&output))
                .cloned()
                .collect();
            if old.grid {
                // Each desktop's windows laid out on it, then the desktop
                // scaled into its cell.
                let cells = super::overview_desktops::grid_layout(
                    geo.to_f64(),
                    count,
                    self.config.windows.desktop_rows,
                );
                let area = super::overview_desktops::grid_heap_area(geo);
                for (index, (rect, scale)) in (0..count).zip(cells) {
                    let on: Vec<Window> = mine
                        .iter()
                        .filter(|w| WmData::get(w).desktop.get().is_none_or(|d| d == index))
                        .cloned()
                        .collect();
                    let frames: Vec<_> = on.iter().map(|w| self.wm_frame(w)).collect();
                    for (w, (target, s)) in on.into_iter().zip(layout(&frames, area)) {
                        slots.push(Slot {
                            window: w,
                            output: output.clone(),
                            target: super::overview_desktops::into_cell(
                                target,
                                geo.to_f64(),
                                rect,
                                scale,
                            ),
                            scale: s * scale,
                        });
                    }
                    desktops.cells.push(super::overview_desktops::Cell {
                        output: output.clone(),
                        index,
                        rect,
                        scale,
                    });
                }
                continue;
            }
            if old.bar_shown() {
                let (thumbs, add) = super::overview_desktops::bar_layout(geo.to_f64(), count);
                for (index, rect) in (0..count).zip(thumbs) {
                    desktops.cells.push(super::overview_desktops::Cell {
                        output: output.clone(),
                        index,
                        rect,
                        scale: rect.size.h / geo.size.h.max(1) as f64,
                    });
                }
                desktops.add.push((output.clone(), add));
            }
            let frames: Vec<_> = mine.iter().map(|w| self.wm_frame(w)).collect();
            // Below the search field.
            let area =
                super::overview_search::heap_area(old.search_area(geo.to_f64()).to_i32_round());
            for (w, (target, scale)) in mine.into_iter().zip(layout(&frames, area)) {
                slots.push(Slot {
                    window: w,
                    output: output.clone(),
                    target,
                    scale,
                });
            }
        }
        let selected = selected.and_then(|s| slots.iter().position(|x| x.window == s));
        self.wm.overview = Some(Overview {
            slots,
            selected,
            kept,
            desktops,
            ..old
        });
        self.queue_redraw_all();
    }

    /// The slot under `p` (topmost first).
    fn wm_overview_slot_at(&self, p: Point<f64, Logical>) -> Option<usize> {
        let ov = self.wm.overview.as_ref()?;
        ov.slots.iter().rposition(|s| s.target.contains(p))
    }

    /// Pointer motion while the overview is open: select what is under it.
    pub fn wm_overview_hover(&mut self, p: Point<f64, Logical>) {
        self.wm_overview_result_hover(p);
        let at = self.wm_overview_slot_at(p);
        if let Some(ov) = &mut self.wm.overview {
            if let Some(d) = &mut ov.drag {
                d.at = p;
                let (dx, dy) = (p.x - d.press.x, p.y - d.press.y);
                d.active |= dx.hypot(dy) >= DRAG_DISTANCE;
                if d.active {
                    ov.desktops.hovered = ov.desktops.hit(p);
                    self.queue_redraw_all();
                    return;
                }
            }
            let hit = ov.desktops.hit(p);
            if ov.selected != at || ov.desktops.hovered != hit {
                ov.selected = at;
                ov.desktops.hovered = hit;
                self.queue_redraw_all();
            }
        }
    }

    /// A press while the overview is open: hold the window under the
    /// pointer (left button), activate it, switch to a desktop or add one,
    /// or just close.
    pub fn wm_overview_click(&mut self, p: Point<f64, Logical>, button: u32) {
        if self.wm_overview_result_click(p) {
            return;
        }
        let slot = self.wm_overview_slot_at(p);
        let w = slot.and_then(|i| self.wm.overview.as_ref().map(|o| o.slots[i].window.clone()));
        let view = self.wm.overview.as_ref().is_none_or(|o| o.view);
        match (slot, &w, button) {
            (Some(i), _, crate::input::BTN_LEFT) => {
                let top = self.wm.overview.as_ref().and_then(|o| {
                    let geo = self.space.output_geometry(&o.slots[i].output)?;
                    let area = o.search_area(geo.to_f64()).to_i32_round();
                    o.bar_shown()
                        .then(|| super::overview_search::heap_area(area).loc.y as f64)
                });
                if let Some(ov) = self.wm.overview.as_mut() {
                    ov.drag = Some(Drag {
                        slot: i,
                        window: ov.slots[i].window.clone(),
                        press: p,
                        at: p,
                        active: false,
                        top,
                    });
                }
                return;
            }
            // The overview's middle click closes the window, the right one
            // puts it on every desktop or back on this one only.
            (_, Some(w), super::pointer::BTN_MIDDLE) if !view => return close(w),
            (_, Some(w), super::pointer::BTN_RIGHT) if !view => {
                let on = WmData::get(w).desktop.get();
                let to = if on.is_some() {
                    None
                } else {
                    Some(self.wm.desktop)
                };
                self.wm_window_to_desktop(&w.clone(), to);
                return self.wm_overview_refresh();
            }
            _ => {}
        }
        let hit = self.wm.overview.as_ref().and_then(|o| o.desktops.hit(p));
        let grid = self.wm.overview.as_ref().is_some_and(|o| o.grid);
        use super::overview_desktops::Hit;
        match (w, hit) {
            (Some(w), _) => self.wm_overview_close(Some(w)),
            (None, Some(Hit::Add)) => {
                self.wm_overview_add_desktop();
            }
            // KWin's `activate`: the current desktop's thumbnail closes.
            (None, Some(Hit::Desktop(i))) if grid || i == self.wm.desktop => {
                self.wm_switch_desktop(i);
                self.wm_overview_close(None);
            }
            (None, Some(Hit::Desktop(i))) => {
                self.wm_switch_desktop(i);
                self.wm_overview_refresh();
            }
            (None, None) => self.wm_overview_close(None),
        }
    }

    /// The release of a press in the overview: a held window is activated
    /// (a tap) or dropped where the pointer is.
    pub fn wm_overview_release(&mut self, p: Point<f64, Logical>) {
        let Some(d) = self.wm.overview.as_mut().and_then(|o| o.drag.take()) else {
            return;
        };
        if !d.active {
            return self.wm_overview_close(Some(d.window));
        }
        use super::overview_desktops::Hit;
        let hit = self.wm.overview.as_ref().and_then(|o| o.desktops.hit(p));
        let on = WmData::get(&d.window).desktop.get();
        match hit {
            // A window on every desktop, or on this one already, stays.
            Some(Hit::Desktop(i)) if on.is_some_and(|x| x != i) => {
                self.wm_window_to_desktop(&d.window, Some(i));
            }
            Some(Hit::Add) => {
                if let Some(i) = self.wm_overview_add_desktop() {
                    self.wm_window_to_desktop(&d.window, Some(i));
                }
            }
            _ => {}
        }
        self.wm_overview_refresh();
    }

    /// The bar's "+": a desktop added after the others, named as KWin
    /// names it (`Desktop n`); its index.
    fn wm_overview_add_desktop(&mut self) -> Option<u32> {
        let mut names: Vec<String> = self
            .wm_desktop_infos()
            .into_iter()
            .map(|d| d.name)
            .collect();
        let index = names.len() as u32;
        if index >= super::overview_desktops::MAX_DESKTOPS {
            return None;
        }
        names.push(format!("Desktop {}", index + 1));
        let change = crate::kwin::sync::Change {
            path: vec!["windows".into(), "desktops".into()],
            value: Some(toml::Value::Array(
                names.into_iter().map(toml::Value::String).collect(),
            )),
        };
        let file = self.kwin_config_file();
        let added = crate::kwin::sync::apply_file(&file, &[change])
            .and_then(|_| self.wm_desktops_edit(super::desktops::DesktopEdit::Insert { index }));
        self.wm_overview_refresh();
        match added {
            Ok(()) => Some(index),
            Err(e) => {
                tracing::warn!("adding a desktop: {e}");
                None
            }
        }
    }

    /// Closes the overview, activating `w` if given.
    pub fn wm_overview_close(&mut self, w: Option<Window>) {
        if let Some(mut ov) = self.wm.overview.take() {
            ov.run_backward(true);
            self.wm.fx.overview_out = Some(ov);
        }
        if let Some(w) = w {
            self.wm_activate(&w);
        }
        self.queue_redraw_all();
    }

    /// A key while the overview is open (not a shortcut).
    pub fn wm_overview_key(&mut self, sym: u32) {
        use smithay::input::keyboard::keysyms as k;
        let Some(ov) = &mut self.wm.overview else {
            return;
        };
        let n = ov.slots.len();
        match sym {
            // The text goes first, then the overview.
            k::KEY_Escape => {
                if !self.wm_overview_clear() {
                    self.wm_overview_close(None);
                }
            }
            k::KEY_BackSpace => {
                self.wm_overview_backspace();
            }
            // No window left: the selected launcher match runs.
            k::KEY_Return | k::KEY_KP_Enter if n == 0 => {
                self.wm_overview_run();
            }
            k::KEY_Up | k::KEY_Down if n == 0 => {
                self.wm_overview_result_step(sym == k::KEY_Up);
            }
            k::KEY_Return | k::KEY_KP_Enter | k::KEY_space => {
                let w = ov
                    .selected
                    .and_then(|i| ov.slots.get(i))
                    .map(|s| s.window.clone());
                self.wm_overview_close(w);
            }
            k::KEY_Left | k::KEY_Up | k::KEY_Right | k::KEY_Down if n > 0 => {
                let back = matches!(sym, k::KEY_Left | k::KEY_Up);
                ov.selected = Some(match (ov.selected, back) {
                    (None, _) => 0,
                    (Some(i), true) => (i + n - 1) % n,
                    (Some(i), false) => (i + 1) % n,
                });
                self.queue_redraw_all();
            }
            _ => {}
        }
    }
}

/// The overview's elements on one output, top first: the windows in their
/// slots (stacking order kept), the selection outline, then the dim over
/// the desktop (the caller draws the desktop layers below).
#[allow(clippy::too_many_arguments)]
pub fn elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    ov: &Overview,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    wallpapers: &[(WlSurface, Rectangle<i32, Logical>)],
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let program = scene.wm.switcher_view.thumb_program(renderer);
    let dragged = ov.dragged();
    // A dragged window over everything.
    if let Some((i, loc, s)) = dragged {
        let slot = &ov.slots[i];
        if &slot.output == output {
            super::thumb::window_elements(
                renderer,
                scene,
                &slot.window,
                loc,
                s,
                1.0,
                out_geo,
                scale,
                program.as_ref(),
                out,
            );
        }
    }
    // The search field and the launcher's matches, over the windows (the
    // grid has none).
    if !ov.grid {
        super::overview_search::push_elements(renderer, scene, ov, output, out_geo, scale, out);
    }
    let mut bufs = ov.bufs.borrow_mut();
    bufs.resize_with(5, SolidColorBuffer::default);
    let accent = scene.config.theme.accent;
    let p = ov.motion.value();

    for (i, slot) in ov.slots.iter().enumerate().rev() {
        if &slot.output != output || dragged.is_some_and(|(d, ..)| d == i) {
            continue;
        }
        let w = &slot.window;
        // Between its place (a minimized one fades in there) and its slot.
        let (rect, s, alpha) = match natural(scene, w) {
            Some((n, shown)) if n.size.w > 0.0 => {
                let rect = lerp(n, slot.target, p);
                (rect, rect.size.w / n.size.w, if shown { 1.0 } else { p })
            }
            _ => (slot.target, slot.scale, p),
        };
        if alpha <= 0.0 {
            continue;
        }
        if ov.selected == Some(i) {
            let r = rect.to_i32_round::<i32>();
            let o = OUTLINE;
            let (x, y, ww, hh) = (r.loc.x - o, r.loc.y - o, r.size.w + 2 * o, r.size.h + 2 * o);
            let pieces = [
                Rectangle::new((x, y).into(), (ww, o).into()),
                Rectangle::new((x, y + hh - o).into(), (ww, o).into()),
                Rectangle::new((x, y + o).into(), (o, hh - 2 * o).into()),
                Rectangle::new((x + ww - o, y + o).into(), (o, hh - 2 * o).into()),
            ];
            for (buf, rect) in bufs.iter_mut().zip(pieces) {
                buf.update(rect.size, premul(accent, p as f32));
                let loc = (rect.loc - out_geo.loc).to_physical_precise_round(scale);
                out.push(
                    SolidColorRenderElement::from_buffer(buf, loc, scale, 1.0, Kind::Unspecified)
                        .into(),
                );
            }
        }
        super::thumb::window_elements(
            renderer,
            scene,
            w,
            rect.loc,
            s,
            alpha as f32,
            out_geo,
            scale,
            program.as_ref(),
            out,
        );
    }
    // The desktop bar or the grid's desktops, under the windows.
    super::overview_desktops::push_elements(
        renderer,
        scene,
        ov,
        output,
        out_geo,
        scale,
        program.as_ref(),
        wallpapers,
        out,
    );
    // What the scope leaves where it is, under the heap.
    for w in ov.kept.iter().rev() {
        let Some((rect, true)) = natural(scene, w) else {
            continue;
        };
        if !rect.overlaps(out_geo.to_f64()) {
            continue;
        }
        super::thumb::window_elements(
            renderer,
            scene,
            w,
            rect.loc,
            1.0,
            1.0,
            out_geo,
            scale,
            program.as_ref(),
            out,
        );
    }
    let dim = &mut bufs[4];
    dim.update(
        out_geo.size,
        Color32F::new(0.0, 0.0, 0.0, DIM * ov.dim.value() as f32),
    );
    out.push(
        SolidColorRenderElement::from_buffer(dim, (0, 0), scale, 1.0, Kind::Unspecified).into(),
    );
}

/// Where `w`'s frame is outside the overview, and whether it comes from
/// there at full opacity: not minimized (a window of another desktop
/// does, as in KWin's window heap).
pub(super) fn natural(scene: &Scene, w: &Window) -> Option<(Rectangle<f64, Logical>, bool)> {
    if let Some(geo) = scene.space.element_geometry(w) {
        return Some((super::fx::frame_of(scene, w, geo), true));
    }
    let loc = WmData::get(w).saved_loc.get()?;
    let geo = Rectangle::new(loc, w.geometry().size);
    Some((
        super::fx::frame_of(scene, w, geo),
        !WmData::get(w).minimized.get(),
    ))
}

/// Whether a window is laid out in `scope`: `here` on the current desktop,
/// `same_app` of the application chosen with the scope.
fn in_scope(scope: PresentScope, here: bool, same_app: bool) -> bool {
    match scope {
        PresentScope::Desktop => here,
        PresentScope::AllDesktops => true,
        PresentScope::App => same_app,
        PresentScope::AppOnDesktop => here && same_app,
    }
}

fn lerp(a: Rectangle<f64, Logical>, b: Rectangle<f64, Logical>, t: f64) -> Rectangle<f64, Logical> {
    let l = |x: f64, y: f64| x + (y - x) * t;
    Rectangle::new(
        (l(a.loc.x, b.loc.x), l(a.loc.y, b.loc.y)).into(),
        (l(a.size.w, b.size.w), l(a.size.h, b.size.h)).into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A window dragged up from the heap shrinks toward the desktop bar:
    /// half the way from the press to the heap's top, half its size; at
    /// the bar, a tenth; below the press and in the grid, its size.
    #[test]
    fn a_dragged_window_shrinks_toward_the_bar() {
        assert_eq!(drag_shrink(Some(170.0), 570.0, 370.0), 0.5);
        assert_eq!(drag_shrink(Some(170.0), 570.0, 60.0), 0.1);
        assert_eq!(drag_shrink(Some(170.0), 570.0, 700.0), 1.0);
        assert_eq!(drag_shrink(Some(170.0), 170.0, 100.0), 0.1);
        assert_eq!(drag_shrink(None, 570.0, 60.0), 1.0);
    }

    #[test]
    fn scopes_lay_out_kwins_window_view_modes() {
        use PresentScope as P;
        // (here, same app) for: this desktop's of the app, of another
        // app, another desktop's of the app, of another app.
        let cases = [(true, true), (true, false), (false, true), (false, false)];
        let laid = |s| cases.map(|(h, a)| in_scope(s, h, a));
        assert_eq!(laid(P::Desktop), [true, true, false, false]);
        assert_eq!(laid(P::AllDesktops), [true, true, true, true]);
        assert_eq!(laid(P::App), [true, false, true, false]);
        assert_eq!(laid(P::AppOnDesktop), [true, false, false, false]);
    }

    #[test]
    fn layout_fits_and_keeps_order() {
        let area = r(0, 0, 1600, 1000);
        // One window smaller than the area stays at its size, centred.
        let one = layout(&[r(100, 100, 400, 300)], area);
        assert_eq!(one[0].1, 1.0);
        assert_eq!(one[0].0.size, Size::from((400.0, 300.0)));
        // Two big windows side by side keep left/right order.
        let two = layout(&[r(900, 0, 1600, 1000), r(0, 0, 1600, 1000)], area);
        assert!(two[1].0.loc.x < two[0].0.loc.x);
        assert!((two[0].0.loc.y - two[1].0.loc.y).abs() < 1e-9);
        // Every slot is inside the area and none overlap.
        let many: Vec<_> = (0..7).map(|i| r(i * 50, i * 30, 800, 600)).collect();
        let slots = layout(&many, area);
        for (i, (a, s)) in slots.iter().enumerate() {
            assert!(*s <= 1.0 && *s > 0.0);
            assert!(a.loc.x >= 0.0 && a.loc.y >= 0.0);
            assert!(a.loc.x + a.size.w <= 1600.0 + 1e-6 && a.loc.y + a.size.h <= 1000.0 + 1e-6);
            for (b, _) in &slots[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} overlaps {b:?}");
            }
        }
    }
}
