//! Screen edges and hot corners, as KWin 6.8's `ScreenEdges`
//! (`screenedge.cpp`).
//!
//! Each output has its four corners (one pixel each to trigger) and an
//! edge on each side no other output touches (a line from 40 px past one
//! corner to 40 px before the next). Only reserved ones act: the overview's
//! (`[Effect-overview] BorderActivate`, by default the top-left corner) and
//! those with an `[ElectricBorders]` action. Pushing the pointer onto a
//! reserved trigger starts an attempt and pushes the pointer back by
//! `pushback` px; a later push between `delay_ms` and `cooldown_ms` after the
//! attempt began acts (KWin's `check` / `canActivate`, driven by motion
//! alone, no timer). Approaching within 40 px shows KWin's glow (the
//! `widgets/glowbar` gradient in the accent colour, opacity growing to
//! the edge).

use std::collections::HashMap;
use std::time::Duration;

use caelum_config::{Action, Config, ScreenEdge};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::utils::{Logical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::pointer_constraints::with_pointer_constraint;

use crate::render::CaelumElement;
use crate::state::State;

/// KWin's `cornerOffset`: a corner's approach square, and how far side
/// edges keep from the corners.
const OFFSET: i32 = 40;
/// KWin's `touchTarget`: the depth of an edge's rectangle.
const TARGET: i32 = 8;
/// KWin's `DISTANCE_RESET`: moving this far (Manhattan) ends an attempt.
const DISTANCE_RESET: i64 = 30;
/// The depth of a side's glow (the glowbar element's size).
const GLOW_DEPTH: i32 = 12;

use caelum_config::ScreenEdge as B;

fn is_corner(b: ScreenEdge) -> bool {
    matches!(b, B::TopLeft | B::TopRight | B::BottomRight | B::BottomLeft)
}
fn is_left(b: ScreenEdge) -> bool {
    matches!(b, B::Left | B::TopLeft | B::BottomLeft)
}
fn is_right(b: ScreenEdge) -> bool {
    matches!(b, B::Right | B::TopRight | B::BottomRight)
}
fn is_top(b: ScreenEdge) -> bool {
    matches!(b, B::Top | B::TopLeft | B::TopRight)
}
fn is_bottom(b: ScreenEdge) -> bool {
    matches!(b, B::Bottom | B::BottomLeft | B::BottomRight)
}

/// One edge of one output (KWin's `Edge`).
#[derive(Clone, Debug, PartialEq)]
struct Edge {
    output: String,
    border: ScreenEdge,
    rect: Rectangle<i32, Logical>,
}

impl Edge {
    /// KWin's `approachGeometry`.
    fn approach(&self) -> Rectangle<i32, Logical> {
        let (mut x, mut y) = (self.rect.loc.x, self.rect.loc.y);
        let (mut w, mut h) = (self.rect.size.w, self.rect.size.h);
        if is_corner(self.border) {
            if is_right(self.border) {
                x += w - OFFSET;
            }
            if is_bottom(self.border) {
                y += h - OFFSET;
            }
            (w, h) = (OFFSET, OFFSET);
        } else if is_left(self.border) {
            w = OFFSET;
        } else if is_right(self.border) {
            x += w - OFFSET;
            w = OFFSET;
        } else if is_top(self.border) {
            h = OFFSET;
        } else {
            y += h - OFFSET;
            h = OFFSET;
        }
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// KWin's `triggersFor` (blocking aside): inside, on the outermost line.
    fn triggers(&self, p: Point<i32, Logical>) -> bool {
        let r = self.rect;
        r.contains(p)
            && (!is_left(self.border) || p.x == r.loc.x)
            && (!is_right(self.border) || p.x == r.loc.x + r.size.w - 1)
            && (!is_top(self.border) || p.y == r.loc.y)
            && (!is_bottom(self.border) || p.y == r.loc.y + r.size.h - 1)
    }

    /// KWin's `updateApproaching`: 256 at the edge down to 0 at 40 px.
    fn approach_factor(&self, p: Point<f64, Logical>) -> i32 {
        let a = self.approach().to_f64();
        let (l, t) = (a.loc.x, a.loc.y);
        let (r, b) = (a.loc.x + a.size.w, a.loc.y + a.size.h);
        let corner = |cx: f64, cy: f64| (cx - p.x).abs().max((cy - p.y).abs());
        let d = match self.border {
            B::TopLeft => corner(l, t),
            B::TopRight => corner(r, t),
            B::BottomRight => corner(r, b),
            B::BottomLeft => corner(l, b),
            B::Top => (p.y - t).abs(),
            B::Right => (p.x - r).abs(),
            B::Bottom => (p.y - b).abs(),
            B::Left => (p.x - l).abs(),
        };
        256 - (d * 256.0 / OFFSET as f64) as i32
    }
}

/// The edges of `outputs` (name, geometry) whose border is in `reserved`
/// (KWin's `recreateEdges`; overlapping outputs are not cut apart).
fn edges(
    outputs: &[(String, Rectangle<i32, Logical>)],
    all_corners: bool,
    reserved: &[ScreenEdge],
) -> Vec<Edge> {
    let full = outputs.iter().map(|(_, g)| *g).reduce(|a, b| a.merge(b)).unwrap_or_default();
    let single = outputs.len() == 1;
    let others = |g: Rectangle<i32, Logical>| outputs.iter().map(|(_, o)| *o).filter(move |o| *o != g);
    let v_overlap = |a: &Rectangle<i32, Logical>, b: &Rectangle<i32, Logical>| {
        a.loc.y < b.loc.y + b.size.h && a.loc.y + a.size.h > b.loc.y
    };
    let h_overlap = |a: &Rectangle<i32, Logical>, b: &Rectangle<i32, Logical>| {
        a.loc.x < b.loc.x + b.size.w && a.loc.x + a.size.w > b.loc.x
    };
    // `isLeftScreen` and the rest.
    let left = |g: &Rectangle<i32, Logical>| {
        single || g.loc.x == full.loc.x || !others(*g).any(|o| g.loc.x == o.loc.x + o.size.w && v_overlap(g, &o))
    };
    let right = |g: &Rectangle<i32, Logical>| {
        single
            || g.loc.x + g.size.w == full.loc.x + full.size.w
            || !others(*g).any(|o| g.loc.x + g.size.w == o.loc.x && v_overlap(g, &o))
    };
    let top = |g: &Rectangle<i32, Logical>| {
        single || g.loc.y == full.loc.y || !others(*g).any(|o| g.loc.y == o.loc.y + o.size.h && h_overlap(g, &o))
    };
    let bottom = |g: &Rectangle<i32, Logical>| {
        single
            || g.loc.y + g.size.h == full.loc.y + full.size.h
            || !others(*g).any(|o| g.loc.y + g.size.h == o.loc.y && h_overlap(g, &o))
    };
    let mut out = Vec::new();
    for (name, g) in outputs {
        let mut push = |border, x, y, w, h| {
            if reserved.contains(&border) {
                out.push(Edge {
                    output: name.clone(),
                    border,
                    rect: Rectangle::new((x, y).into(), (w, h).into()),
                });
            }
        };
        let (x, y, w, h) = (g.loc.x, g.loc.y, g.size.w, g.size.h);
        // `createVerticalEdge`.
        for (side, on, ex) in [(B::Left, left(g), x), (B::Right, right(g), x + w - TARGET)] {
            if !on {
                continue;
            }
            let (mut ey, mut eh) = (y, h);
            if !all_corners && top(g) {
                eh -= OFFSET;
                ey += OFFSET;
                push(if side == B::Left { B::TopLeft } else { B::TopRight }, ex, y, TARGET, TARGET);
            }
            if !all_corners && bottom(g) {
                eh -= OFFSET;
                let c = if side == B::Left { B::BottomLeft } else { B::BottomRight };
                push(c, ex, y + h - TARGET, TARGET, TARGET);
            }
            if eh <= OFFSET {
                continue;
            }
            if all_corners {
                eh -= 2 * OFFSET;
                ey += OFFSET;
            }
            push(side, ex, ey, TARGET, eh);
        }
        // `createHorizontalEdge`.
        for (side, on, ey) in [(B::Top, top(g), y), (B::Bottom, bottom(g), y + h - TARGET)] {
            if !on {
                continue;
            }
            let (mut ex, mut ew) = (x, w);
            if !all_corners && left(g) {
                ex += OFFSET;
                ew -= OFFSET;
            }
            if !all_corners && right(g) {
                ew -= OFFSET;
            }
            if ew <= OFFSET {
                continue;
            }
            if all_corners {
                ew -= 2 * OFFSET;
                ex += OFFSET;
            }
            push(side, ex, ey, ew, TARGET);
        }
        if all_corners {
            push(B::TopLeft, x, y, TARGET, TARGET);
            push(B::TopRight, x + w - TARGET, y, TARGET, TARGET);
            push(B::BottomLeft, x, y + h - TARGET, TARGET, TARGET);
            push(B::BottomRight, x + w - TARGET, y + h - TARGET, TARGET, TARGET);
        }
    }
    out
}

/// One edge's attempt state (KWin's `m_lastTrigger`, `m_lastReset`,
/// `m_triggeredPoint`, approach).
#[derive(Default)]
struct Attempt {
    last_trigger: Option<Duration>,
    last_reset: Option<Duration>,
    triggered: Point<i32, Logical>,
    approaching: bool,
    factor: i32,
}

/// What a glow image depends on: size, buffer scale, colour.
type GlowKey = (Size<i32, Logical>, i32, [u8; 4]);

/// The glow of one border (KWin's one glow item per border).
pub struct Glow {
    rect: Rectangle<i32, Logical>,
    opacity: f32,
    image: Option<(GlowKey, MemoryRenderBuffer)>,
}

/// The screen edges' state in `Wm`.
#[derive(Default)]
pub struct ScreenEdges {
    attempts: HashMap<(String, ScreenEdge), Attempt>,
    glows: HashMap<ScreenEdge, Glow>,
    /// A client's drag and drop is under way.
    pub dragging: bool,
    /// Pointer buttons held (KWin's `areButtonsPressed`).
    buttons: u32,
}

impl ScreenEdges {
    pub fn held(&mut self, pressed: bool) {
        self.buttons = if pressed { self.buttons + 1 } else { self.buttons.saturating_sub(1) };
    }
}

/// The reserved borders and their actions: `[ElectricBorders]` first
/// (KWin's `handlePointerAction` precedes the callbacks), then the
/// effects': the window view's, then the overview's, which run their
/// actions like their shortcuts. An effect Plasma has off reserves none,
/// as an unloaded effect in KWin.
fn reserved(config: &Config) -> Vec<(ScreenEdge, Action)> {
    let e = &config.screen_edges;
    let fx = &config.effects;
    let view = |a: &Action| !matches!(a, Action::PresentWindows { .. }) || fx.windowview.enabled;
    let mut out: Vec<(ScreenEdge, Action)> = e.actions.iter().filter(|a| view(&a.action)).map(|a| (a.edge, a.action.clone())).collect();
    if fx.overview.enabled {
        out.extend(e.overview.iter().map(|b| (*b, Action::Overview)));
    }
    out
}

impl State {
    /// KWin's `ScreenEdges::handlePointerMotion`, after every pointer
    /// motion (warps included).
    pub fn wm_screen_edges_motion(&mut self, pos: Point<f64, Logical>) {
        let uses = reserved(&self.config);
        if uses.is_empty() || self.protocols.lock.is_active() {
            return;
        }
        let borders: Vec<ScreenEdge> = uses.iter().map(|(b, _)| *b).collect();
        let outputs: Vec<(String, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|o| Some((o.name(), self.space.output_geometry(o)?)))
            .collect();
        let cfg = self.config.screen_edges.clone();
        let now: Duration = self.clock.now().into();
        let p = pos.to_i32_round();
        let mut fired = None;
        for edge in edges(&outputs, cfg.all_screen_corners, &borders) {
            // Blocked edges and those the pointer cannot use now stop
            // approaching and see nothing (`checkBlocking`, the loop).
            let off = self.wm_edge_blocked(&edge) || !self.wm_edge_activates_for_pointer(edge.border, &uses);
            let key = (edge.output.clone(), edge.border);
            let a = self.wm.screen_edges.attempts.entry(key).or_default();
            if off {
                if std::mem::take(&mut a.approaching) {
                    a.factor = 0;
                    self.wm_edge_glow(&edge, 0);
                }
                continue;
            }
            // Approach (`startApproaching` reports 0, later motion the factor).
            let factor = if edge.approach().contains(p) {
                if std::mem::replace(&mut a.approaching, true) {
                    edge.approach_factor(pos)
                } else {
                    0
                }
            } else {
                a.approaching = false;
                0
            };
            if factor != a.factor {
                a.factor = factor;
                self.wm_edge_glow(&edge, factor);
            }
            let a = self.wm.screen_edges.attempts.entry((edge.output.clone(), edge.border)).or_default();
            let result = check(a, &edge, p, now, &cfg);
            if result != Check::Nothing {
                tracing::debug!("screen edge {:?} on {}: {result:?} at {p:?}, {now:?}", edge.border, edge.output);
            }
            match result {
                Check::Nothing => {}
                Check::PushBack => self.wm_edge_push_back(&edge, p, &cfg),
                Check::Act => {
                    if fired.is_none() {
                        fired = Some(edge.clone());
                    }
                }
            }
        }
        if let Some(edge) = fired {
            self.wm_edge_handle(&edge, p, &uses, &cfg);
        }
    }

    /// KWin's `activatesForPointer`: not while a client holds the pointer
    /// locked or confined; during drag and drop only the overview, show
    /// desktop and launcher edges; with a button held only while a window
    /// is being moved.
    fn wm_edge_activates_for_pointer(&self, border: ScreenEdge, uses: &[(ScreenEdge, Action)]) -> bool {
        let pointer = &self.pointer;
        let constrained = pointer.current_focus().is_some_and(|s| {
            with_pointer_constraint(&s, pointer, |c| c.is_some_and(|c| c.is_active()))
        });
        if constrained {
            return false;
        }
        if self.wm.screen_edges.dragging {
            return uses
                .iter()
                .find(|(b, _)| *b == border)
                .is_some_and(|(_, a)| matches!(a, Action::Overview | Action::ShowDesktop | Action::ToggleLauncher));
        }
        self.wm.screen_edges.buttons == 0 || self.wm_moving()
    }

    /// KWin's `checkBlocking`: an active fullscreen window over the edge
    /// blocks it, unless `remain_active_on_fullscreen` or the overview is
    /// open.
    fn wm_edge_blocked(&self, edge: &Edge) -> bool {
        if self.config.screen_edges.remain_active_on_fullscreen || self.wm.overview.is_some() {
            return false;
        }
        let Some(w) = &self.active_window else {
            return false;
        };
        if !super::WmData::get(w).fullscreen.get() {
            return false;
        }
        let c = edge.rect.loc + Point::from((edge.rect.size.w / 2, edge.rect.size.h / 2));
        self.space.element_geometry(w).is_some_and(|g| g.contains(c))
    }

    /// KWin's `pushCursorBack`: the pointer moves inwards, after this event
    /// (KWin queues the warp).
    fn wm_edge_push_back(&mut self, edge: &Edge, p: Point<i32, Logical>, cfg: &caelum_config::ScreenEdges) {
        let d = cfg.pushback as i32;
        if d == 0 {
            return;
        }
        let mut to = p;
        if is_left(edge.border) {
            to.x += d;
        }
        if is_right(edge.border) {
            to.x -= d;
        }
        if is_top(edge.border) {
            to.y += d;
        }
        if is_bottom(edge.border) {
            to.y -= d;
        }
        self.loop_handle.insert_idle(move |state| state.wm_warp_pointer(to));
    }

    /// KWin's `Edge::handle`: nothing while a window is moved or resized;
    /// otherwise the edge's action, then the push back.
    fn wm_edge_handle(
        &mut self,
        edge: &Edge,
        p: Point<i32, Logical>,
        uses: &[(ScreenEdge, Action)],
        cfg: &caelum_config::ScreenEdges,
    ) {
        if self.wm_move_resizing() {
            return;
        }
        let Some((_, action)) = uses.iter().find(|(b, _)| *b == edge.border) else {
            return;
        };
        if let Err(e) = self.run_action(action.clone()) {
            tracing::warn!("screen edge {:?}: {e}", edge.border);
        }
        self.wm_edge_push_back(edge, p, cfg);
    }

    /// The glow of `edge`'s border follows its approach factor (KWin's
    /// screen edge effect: opacity = factor, at the approach rectangle).
    fn wm_edge_glow(&mut self, edge: &Edge, factor: i32) {
        if !self.config.screen_edges.glow {
            return;
        }
        let rect = edge.approach();
        let opacity = factor as f32 / 256.0;
        // The image at the scale of the edge's output.
        let scale = self
            .space
            .outputs()
            .find(|o| o.name() == edge.output)
            .map_or(1, |o| o.current_scale().integer_scale());
        let accent = self.config.theme.accent.to_f32();
        let color = accent.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
        let g = self.wm.screen_edges.glows.entry(edge.border).or_insert(Glow {
            rect,
            opacity: 0.0,
            image: None,
        });
        let old = g.rect;
        g.rect = rect;
        g.opacity = opacity;
        let key = (rect.size, scale, color);
        if opacity > 0.0 && g.image.as_ref().is_none_or(|(k, _)| *k != key) {
            g.image = Some((key, glow_image(edge.border, rect.size, scale, color)));
        }
        self.wm_edge_redraw(old.merge(rect));
    }

    /// Redraws the outputs meeting `area`.
    fn wm_edge_redraw(&mut self, area: Rectangle<i32, Logical>) {
        let outs: Vec<_> = self
            .space
            .outputs()
            .filter(|o| self.space.output_geometry(o).is_some_and(|g| g.overlaps(area)))
            .cloned()
            .collect();
        for o in outs {
            self.queue_redraw(&o);
        }
    }
}

/// The outcome of `check` for one motion event.
#[derive(Debug, PartialEq)]
enum Check {
    Nothing,
    PushBack,
    Act,
}

/// KWin's `Edge::check` and `canActivate`, with times from the
/// compositor's clock.
fn check(
    a: &mut Attempt,
    edge: &Edge,
    p: Point<i32, Logical>,
    t: Duration,
    cfg: &caelum_config::ScreenEdges,
) -> Check {
    let delay = Duration::from_millis(cfg.delay_ms.into());
    let again = Duration::from_millis(cfg.cooldown_ms.max(cfg.delay_ms.saturating_add(50)).into());
    // In i64: a client may put the pointer anywhere (a virtual pointer's
    // absolute motion is not clamped).
    let manhattan = |q: Point<i32, Logical>| {
        (i64::from(q.x) - i64::from(p.x)).abs() + (i64::from(q.y) - i64::from(p.y)).abs()
    };
    if !edge.triggers(p) {
        if manhattan(a.triggered) > DISTANCE_RESET {
            a.last_reset = None;
        }
        return Check::Nothing;
    }
    if let Some(last) = a.last_trigger
        && t.saturating_sub(last) < again - delay
    {
        // Still cooling down: the wait starts over.
        a.last_trigger = Some(t);
        return Check::Nothing;
    }
    let act = cfg.pushback == 0 || {
        match a.last_reset {
            Some(r) if t.saturating_sub(r) <= again => {
                t.saturating_sub(r) >= delay && manhattan(a.triggered) <= DISTANCE_RESET
            }
            _ => {
                // The first push of a new attempt.
                a.last_reset = Some(t);
                false
            }
        }
    };
    if act {
        a.last_trigger = Some(t);
        a.last_reset = None;
        a.triggered = p;
        Check::Act
    } else {
        a.triggered = p;
        Check::PushBack
    }
}

/// The glowbar's opacity at `t` (0 at the screen side, 1 at the far end):
/// stops 0.8745 at 0, 0.6275 at 0.5, 0 at 1.
fn glow_alpha(t: f64) -> f64 {
    const A0: f64 = 0.874_509_81;
    const A1: f64 = 0.627_451;
    if t <= 0.0 {
        A0
    } else if t < 0.5 {
        A0 + (A1 - A0) * t / 0.5
    } else if t < 1.0 {
        A1 * (1.0 - (t - 0.5) / 0.5)
    } else {
        0.0
    }
}

/// The glow of `border` at `size` (logical) and buffer `scale`: a corner
/// is the glowbar's radial quarter stretched over the approach square; a
/// side its 12 px strip with rounded ends (`ScreenEdgeEffect::glowImage`).
fn glow_image(border: ScreenEdge, size: Size<i32, Logical>, scale: i32, rgb: [u8; 4]) -> MemoryRenderBuffer {
    let (w, h) = (size.w * scale, size.h * scale);
    let s = scale as f64;
    let mut px = vec![0u32; (w.max(0) * h.max(0)) as usize];
    let depth = GLOW_DEPTH as f64 * s;
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f64 + 0.5, y as f64 + 0.5);
            let t = if is_corner(border) {
                // Centred on the screen's corner, radius the square's side.
                let cx = if is_left(border) { 0.0 } else { w as f64 };
                let cy = if is_top(border) { 0.0 } else { h as f64 };
                (fx - cx).hypot(fy - cy) / w as f64
            } else {
                // Distance from the screen side across the strip; within
                // `depth` of either end, from the end's inner corner.
                let horizontal = matches!(border, B::Top | B::Bottom);
                let (along, len) = if horizontal { (fx, w as f64) } else { (fy, h as f64) };
                let across = match border {
                    B::Top => fy,
                    B::Bottom => h as f64 - fy,
                    B::Left => fx,
                    _ => w as f64 - fx,
                };
                let end = if along < depth {
                    depth - along
                } else if along > len - depth {
                    along - (len - depth)
                } else {
                    0.0
                };
                end.hypot(across) / depth
            };
            let a = glow_alpha(t);
            if a <= 0.0 {
                continue;
            }
            let pm = |c: u8| ((c as f64) * a).round() as u32;
            let alpha = (a * 255.0).round() as u32;
            px[(y * w + x) as usize] = (alpha << 24) | (pm(rgb[0]) << 16) | (pm(rgb[1]) << 8) | pm(rgb[2]);
        }
    }
    let bytes: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
    MemoryRenderBuffer::from_slice(&bytes, Fourcc::Argb8888, (w, h), scale, Transform::Normal, None)
}

/// The glows meeting `out_geo`, as elements (top first, above everything
/// but the cursor: KWin's overlay item).
pub fn glow_elements(
    renderer: &mut GlesRenderer,
    edges: &ScreenEdges,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    for g in edges.glows.values() {
        let Some((_, buf)) = &g.image else { continue };
        if g.opacity <= 0.0 || !g.rect.overlaps(out_geo) {
            continue;
        }
        let loc = (g.rect.loc - out_geo.loc).to_f64().to_physical(scale);
        match MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            loc,
            buf,
            Some(g.opacity),
            None,
            Some(g.rect.size),
            Kind::Unspecified,
        ) {
            Ok(e) => out.push(e.into()),
            Err(e) => tracing::warn!("edge glow: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn cfg() -> caelum_config::ScreenEdges {
        caelum_config::ScreenEdges::default()
    }

    #[test]
    fn corners_on_every_output_sides_only_outside() {
        let outs = [("A".to_string(), r(0, 0, 1920, 1080)), ("B".to_string(), r(1920, 0, 1920, 1080))];
        let all = [B::Top, B::TopRight, B::Right, B::BottomRight, B::Bottom, B::BottomLeft, B::Left, B::TopLeft];
        let e = edges(&outs, true, &all);
        let of = |o: &str, b| e.iter().find(|x| x.output == o && x.border == b).map(|x| x.rect);
        assert_eq!(of("A", B::TopLeft), Some(r(0, 0, 8, 8)));
        assert_eq!(of("A", B::TopRight), Some(r(1912, 0, 8, 8)));
        assert_eq!(of("B", B::TopLeft), Some(r(1920, 0, 8, 8)));
        assert_eq!(of("A", B::Left), Some(r(0, 40, 8, 1000)));
        assert_eq!(of("A", B::Right), None);
        assert_eq!(of("B", B::Left), None);
        assert_eq!(of("A", B::Top), Some(r(40, 0, 1840, 8)));
        // Only the reserved ones.
        assert_eq!(edges(&outs, true, &[B::TopLeft]).len(), 2);
    }

    #[test]
    fn triggers_on_the_outer_pixel_only() {
        let e = Edge { output: "A".into(), border: B::TopLeft, rect: r(0, 0, 8, 8) };
        assert!(e.triggers((0, 0).into()));
        assert!(!e.triggers((1, 0).into()));
        let e = Edge { output: "A".into(), border: B::BottomRight, rect: r(1912, 1072, 8, 8) };
        assert!(e.triggers((1919, 1079).into()));
        assert_eq!(e.approach(), r(1880, 1040, 40, 40));
    }

    #[test]
    fn delay_then_act_then_cooldown() {
        let e = Edge { output: "A".into(), border: B::TopLeft, rect: r(0, 0, 8, 8) };
        let c = cfg();
        let mut a = Attempt::default();
        let ms = Duration::from_millis;
        let p = Point::from((0, 0));
        // First push: an attempt starts, pushed back.
        assert_eq!(check(&mut a, &e, p, ms(1000), &c), Check::PushBack);
        // Too early.
        assert_eq!(check(&mut a, &e, p, ms(1050), &c), Check::PushBack);
        // After the delay.
        assert_eq!(check(&mut a, &e, p, ms(1080), &c), Check::Act);
        // Pushing on keeps it cooling down.
        assert_eq!(check(&mut a, &e, p, ms(1200), &c), Check::Nothing);
        assert_eq!(check(&mut a, &e, p, ms(1400), &c), Check::Nothing);
        // A pause of 275 ms or more, then a fresh attempt.
        assert_eq!(check(&mut a, &e, p, ms(1700), &c), Check::PushBack);
        assert_eq!(check(&mut a, &e, p, ms(1780), &c), Check::Act);
        // Too late in an attempt: a new one starts.
        let mut a = Attempt::default();
        assert_eq!(check(&mut a, &e, p, ms(5000), &c), Check::PushBack);
        assert_eq!(check(&mut a, &e, p, ms(5400), &c), Check::PushBack);
        assert_eq!(check(&mut a, &e, p, ms(5480), &c), Check::Act);
    }

    #[test]
    fn approach_factor_is_kwins() {
        let e = Edge { output: "A".into(), border: B::TopLeft, rect: r(0, 0, 8, 8) };
        assert_eq!(e.approach_factor((0.0, 0.0).into()), 256);
        assert_eq!(e.approach_factor((1.0, 1.0).into()), 250);
        assert_eq!(e.approach_factor((20.0, 5.0).into()), 128);
        let e = Edge { output: "A".into(), border: B::TopRight, rect: r(1912, 0, 8, 8) };
        assert_eq!(e.approach_factor((1919.0, 0.0).into()), 250);
    }

    #[test]
    fn glow_alpha_stops() {
        assert!((glow_alpha(0.0) - 0.874_509_81).abs() < 1e-9);
        assert!((glow_alpha(0.5) - 0.627_451).abs() < 1e-9);
        assert_eq!(glow_alpha(1.0), 0.0);
    }
}
