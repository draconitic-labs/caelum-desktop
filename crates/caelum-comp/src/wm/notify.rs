//! KWin's `slidingnotifications` effect: a notification popup slides in from the
//! screen edge (or the panel) beside it while it fades in, slides back out
//! when it closes, and glides on springs when it moves.
//!
//! The shell cannot move a layer surface: it closes a popup and opens it
//! again at its new place, naming both `caelum-notification:<id>`. A popup
//! that closes is parked (drawn as it was) until the end of the dispatch
//! that closed it; a surface opened under the same id in that dispatch
//! claims it, and when it shows the popup moves from its old place to the
//! new one (`DisplaceNotificationAnimation`) instead of sliding out and in.

use std::time::{Duration, Instant};

use smithay::desktop::{LayerSurface, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle};

use super::fx::{Clock, Ghost, Key, Place, Visual, snapshot};
use super::slide::Spring;
use crate::state::State;

/// The namespace of the shell's notification popups (with `:<id>` after it
/// when the shell names the popup).
pub const NAMESPACE: &str = "caelum-notification";

/// A claimed popup whose new surface never shows slides out after this.
const CLAIM_WAIT: Duration = Duration::from_secs(1);

/// Whether a layer namespace is a notification popup's.
pub fn is_notification(namespace: &str) -> bool {
    namespace == NAMESPACE
        || namespace
            .strip_prefix(NAMESPACE)
            .is_some_and(|r| r.starts_with(':'))
}

/// The popup's id in its namespace, if the shell gave one.
pub fn note_id(namespace: &str) -> Option<&str> {
    namespace.strip_prefix(NAMESPACE)?.strip_prefix(':')
}

/// `springConstantFactor`: the animation speed factor, 0 (no effect) below
/// a quarter.
pub fn spring_factor(factor: f64) -> f64 {
    if factor < 0.25 { 0.0 } else { factor }
}

/// `makeSpring`: k = 900 / factor, critically damped.
fn spring(factor: f64) -> Spring {
    Spring::new(900.0 / factor, 1.0)
}

/// `makeFadeSpring`: stiffer, so the fade settles just before the slide;
/// it stops within 0.01 (opacity spans 0..1).
fn fade_spring(factor: f64) -> Spring {
    let mut s = Spring::new(2000.0 / factor, 1.0);
    s.set_epsilon(0.01);
    s
}

/// `SlideNotificationAnimation`.
struct Slide {
    x: Spring,
    y: Spring,
    fade: Spring,
    /// The slid-away offset.
    target: Point<f64, Logical>,
}

impl Slide {
    /// `intro`: from the slid-away offset to 0, fading in.
    fn intro(entry: Point<f64, Logical>, factor: f64) -> Slide {
        let (mut x, mut y, mut fade) = (spring(factor), spring(factor), fade_spring(factor));
        x.set_position(entry.x);
        y.set_position(entry.y);
        fade.set_position(0.0);
        fade.set_anchor(1.0);
        Slide {
            x,
            y,
            fade,
            target: entry,
        }
    }

    /// `outro`: from 0 to the slid-away offset, fading out.
    fn outro(exit: Point<f64, Logical>, factor: f64) -> Slide {
        let (mut x, mut y, mut fade) = (spring(factor), spring(factor), fade_spring(factor));
        x.set_anchor(exit.x);
        y.set_anchor(exit.y);
        fade.set_position(1.0);
        fade.set_anchor(0.0);
        Slide {
            x,
            y,
            fade,
            target: exit,
        }
    }

    /// `revert`: an intro cut short slides back out the way it came.
    fn revert(&mut self) {
        self.fade.set_anchor(0.0);
        self.x.set_anchor(self.target.x);
        self.y.set_anchor(self.target.y);
    }

    fn advance(&mut self, ms: u32) {
        self.x.advance(ms);
        self.y.advance(ms);
        self.fade.advance(ms);
    }

    fn moving(&self) -> bool {
        self.fade.moving() || self.x.moving() || self.y.moving()
    }
}

/// `DisplaceNotificationAnimation`: the popup's place on two springs.
struct Displace {
    x: Spring,
    y: Spring,
}

impl Displace {
    fn moving(&self) -> bool {
        self.x.moving() || self.y.moving()
    }
}

/// What a closed popup waits for.
#[derive(Clone, Debug, PartialEq)]
enum Park {
    /// Its slide out runs (or it is a live popup).
    None,
    /// Closed this dispatch: a surface of the same id may claim it.
    Closed,
    /// Claimed by this surface, which has not shown yet.
    Claimed(WlSurface, Instant),
}

/// One popup's motion (`NotificationAnimation`).
pub struct Note {
    key: Key,
    id: Option<String>,
    clock: Clock,
    slide: Option<Slide>,
    displace: Option<Displace>,
    /// Where the popup is (global logical), for the displacement.
    pos: Point<f64, Logical>,
    park: Park,
}

impl Note {
    fn new(key: Key, id: Option<String>, pos: Point<f64, Logical>) -> Note {
        Note {
            key,
            id,
            clock: Clock::default(),
            slide: None,
            displace: None,
            pos,
            park: Park::None,
        }
    }

    /// Still moving, or parked.
    pub fn alive(&self) -> bool {
        self.park != Park::None
            || self.slide.as_ref().is_some_and(Slide::moving)
            || self.displace.as_ref().is_some_and(Displace::moving)
    }

    pub fn moving(&self) -> bool {
        self.slide.as_ref().is_some_and(Slide::moving)
            || self.displace.as_ref().is_some_and(Displace::moving)
    }

    pub fn tick(&mut self, at: Duration, cap: u32) {
        let ms = self.clock.tick(at, cap);
        if let Some(s) = &mut self.slide {
            s.advance(ms);
        }
        if let Some(d) = &mut self.displace {
            d.x.advance(ms);
            d.y.advance(ms);
        }
    }

    /// `apply`: the slide's offset and fade, and the displacement.
    pub fn apply(&self, v: &mut Visual) {
        if let Some(s) = &self.slide {
            v.tx += s.x.position();
            v.ty += s.y.position();
            v.opacity *= s.fade.position().clamp(0.0, 1.0);
        }
        if let Some(d) = &self.displace {
            v.tx += d.x.position() - self.pos.x;
            v.ty += d.y.position() - self.pos.y;
        }
    }

    pub fn key(&self) -> &Key {
        &self.key
    }
}

/// `slideOffset`: where the popup slides from or to. A popup across the
/// screen's middle goes up or down (to the panel or another notification
/// in the way, else off the edge if near it); others go sideways, to the
/// panel beside them or off the nearer edge (half their width if the edge
/// is far).
pub fn slide_offset(
    note: Rectangle<f64, Logical>,
    screen: Rectangle<f64, Logical>,
    panels: &[Rectangle<f64, Logical>],
    others: &[Rectangle<f64, Logical>],
) -> Point<f64, Logical> {
    let (left, top) = (note.loc.x, note.loc.y);
    let (right, bottom) = (left + note.size.w, top + note.size.h);
    let (sl, st) = (screen.loc.x, screen.loc.y);
    let (sr, sb) = (sl + screen.size.w, st + screen.size.h);
    let (scx, scy) = (sl + screen.size.w / 2.0, st + screen.size.h / 2.0);
    let rect = |x0: f64, y0: f64, x1: f64, y1: f64| {
        (x1 > x0 && y1 > y0).then(|| Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()))
    };
    let hits = |a: &Rectangle<f64, Logical>, b: &Rectangle<f64, Logical>| a.overlaps(*b);
    let nearest = |zone: Rectangle<f64, Logical>, d: &dyn Fn(&Rectangle<f64, Logical>) -> f64| {
        panels
            .iter()
            .filter(|p| hits(p, &zone))
            .map(d)
            .reduce(f64::min)
    };
    if left < scx && scx < right {
        if top + note.size.h / 2.0 < scy {
            let Some(zone) = rect(left, st.max(top - note.size.h), right, top) else {
                let d = top - st;
                return (0.0, -if d < note.size.h { note.size.h } else { 0.0 }).into();
            };
            if others.iter().any(|o| hits(o, &zone)) {
                return (0.0, 0.0).into();
            }
            return match nearest(zone, &|p| top - (p.loc.y + p.size.h)) {
                Some(d) => (0.0, -d).into(),
                None => {
                    let d = top - st;
                    (0.0, -if d < note.size.h { note.size.h } else { 0.0 }).into()
                }
            };
        }
        let Some(zone) = rect(left, bottom, right, sb.min(bottom + note.size.h)) else {
            let d = sb - bottom;
            return (0.0, if d < note.size.h { note.size.h } else { 0.0 }).into();
        };
        if others.iter().any(|o| hits(o, &zone)) {
            return (0.0, 0.0).into();
        }
        return match nearest(zone, &|p| p.loc.y - bottom) {
            Some(d) => (0.0, d).into(),
            None => {
                let d = sb - bottom;
                (0.0, if d < note.size.h { note.size.h } else { 0.0 }).into()
            }
        };
    }
    let w = note.size.w;
    let away = |d: f64| if d < 0.5 * w { w } else { 0.5 * w };
    if left + w / 2.0 < scx {
        let panel = rect(sl.max(left - w), top, left, bottom)
            .and_then(|zone| nearest(zone, &|p| left - (p.loc.x + p.size.w)));
        let d = panel.unwrap_or_else(|| away(left - sl));
        (-d, 0.0).into()
    } else {
        let panel = rect(right, top, sr.min(right + w), bottom)
            .and_then(|zone| nearest(zone, &|p| p.loc.x - right));
        let d = panel.unwrap_or_else(|| away(sr - right));
        (d, 0.0).into()
    }
}

impl State {
    /// The effect's speed factor now (0: off, also while Plasma has
    /// `slidingnotifications` off).
    fn note_factor(&self) -> f64 {
        if !self.config.effects.slidingnotifications {
            return 0.0;
        }
        spring_factor(self.config.windows.animation_factor)
    }

    /// The slid-away offset of the popup at `frame` on `output`.
    fn note_offset(
        &self,
        frame: Rectangle<f64, Logical>,
        output: &Output,
        me: &WlSurface,
    ) -> Point<f64, Logical> {
        let Some(screen) = self.space.output_geometry(output) else {
            return (0.0, 0.0).into();
        };
        let at = screen.loc.to_f64();
        let map = layer_map_for_output(output);
        let mut panels = Vec::new();
        let mut others = Vec::new();
        for l in map.layers() {
            if l.wl_surface() == me {
                continue;
            }
            let Some(g) = map.layer_geometry(l) else {
                continue;
            };
            let g = Rectangle::new(g.loc.to_f64() + at, g.size.to_f64());
            if l.namespace() == "caelum-panel" {
                panels.push(g);
            } else if is_notification(l.namespace()) {
                others.push(g);
            }
        }
        slide_offset(frame, screen.to_f64(), &panels, &others)
    }

    /// Hook (`fx_layer_commit`, every commit): a popup's first commit
    /// claims the parked popup of its id.
    pub fn fx_note_commit(&mut self, layer: &LayerSurface) {
        let Some(id) = note_id(layer.namespace()) else {
            return;
        };
        let surface = layer.wl_surface();
        let fx = &mut self.wm.fx;
        if fx
            .notes
            .iter()
            .any(|n| matches!(&n.park, Park::Claimed(s, _) if s == surface))
        {
            return;
        }
        if let Some(n) = fx
            .notes
            .iter_mut()
            .find(|n| n.park == Park::Closed && n.id.as_deref() == Some(id))
        {
            n.park = Park::Claimed(surface.clone(), Instant::now());
        }
    }

    /// Hook (`fx_layer_shown`): `onWindowAdded`, or the end of a move.
    pub fn fx_note_shown(
        &mut self,
        layer: &LayerSurface,
        frame: Rectangle<f64, Logical>,
        output: &Output,
    ) {
        let surface = layer.wl_surface();
        let key = Key::Surface(surface.clone());
        let id = note_id(layer.namespace()).map(str::to_owned);
        let factor = self.note_factor();
        let claimed = self
            .wm
            .fx
            .notes
            .iter()
            .position(|n| matches!(&n.park, Park::Claimed(s, _) if s == surface));
        if let Some(i) = claimed {
            let mut note = self.wm.fx.notes.remove(i);
            let old_key = note.key.clone();
            let old = self
                .wm
                .fx
                .ghosts
                .iter()
                .position(|g| g.key == old_key)
                .map(|g| self.wm.fx.ghosts.remove(g).snap.frame);
            note.key = key;
            note.park = Park::None;
            let animating = note.moving();
            if let Some(old) = old
                && factor > 0.0
                && !self.fx_held()
                && old.loc != frame.loc
                && (old.size == frame.size || animating)
            {
                match &mut note.displace {
                    Some(d) => {
                        d.x.set_anchor(frame.loc.x);
                        d.y.set_anchor(frame.loc.y);
                    }
                    None => {
                        let (mut x, mut y) = (spring(factor), spring(factor));
                        x.set_position(old.loc.x);
                        y.set_position(old.loc.y);
                        x.set_anchor(frame.loc.x);
                        y.set_anchor(frame.loc.y);
                        note.displace = Some(Displace { x, y });
                    }
                }
            }
            note.pos = frame.loc;
            if note.alive() {
                self.wm.fx.notes.push(note);
            }
            self.fx_started();
            return;
        }
        if factor == 0.0 || self.fx_held() {
            return;
        }
        self.wm.fx.notes.retain(|n| n.key != key);
        let mut note = Note::new(key, id, frame.loc);
        note.slide = Some(Slide::intro(
            self.note_offset(frame, output, surface),
            factor,
        ));
        self.wm.fx.notes.push(note);
        self.fx_started();
    }

    /// Hook (`fx_layer_closed`): `onWindowClosed`. A named popup is parked
    /// until the end of this dispatch first. True when it took the popup.
    pub fn fx_note_closed(
        &mut self,
        layer: &LayerSurface,
        frame: Rectangle<f64, Logical>,
        output: &Output,
    ) -> bool {
        let surface = layer.wl_surface();
        let key = Key::Surface(surface.clone());
        let factor = self.note_factor();
        let mut note = match self.wm.fx.notes.iter().position(|n| n.key == key) {
            Some(i) => self.wm.fx.notes.remove(i),
            None => Note::new(key.clone(), None, frame.loc),
        };
        note.id = note_id(layer.namespace()).map(str::to_owned);
        if (factor == 0.0 && note.id.is_none()) || self.fx_held() {
            return false;
        }
        let Some(ctx) = self.wm.fx.context() else {
            return false;
        };
        let snap = snapshot(surface, &ctx, frame.loc, frame);
        if snap.surfaces.is_empty() {
            return false;
        }
        let clip = self.space.output_geometry(output).map(|g| g.to_f64());
        self.wm.fx.ghosts.push(Ghost {
            key: key.clone(),
            snap,
            deco: None,
            place: Place::Top,
            anims: Vec::new(),
            clip,
        });
        let offset = self.note_offset(frame, output, surface);
        if note.id.is_some() {
            // Its successor may already be there (opened before this one
            // closed), not shown yet: it claims it now.
            if let Some(next) = self.note_successor(layer.namespace(), surface) {
                note.park = Park::Claimed(next, Instant::now());
                self.wm.fx.notes.push(note);
                self.fx_started();
                return true;
            }
            note.park = Park::Closed;
            self.wm.fx.notes.push(note);
            // The end of this dispatch: unclaimed, it slides out.
            let output = output.clone();
            self.loop_handle.insert_idle(move |state| {
                state.fx_note_unclaimed(&key, offset, &output);
            });
        } else {
            Self::note_outro(&mut note, offset, factor);
            self.wm.fx.notes.push(note);
        }
        self.fx_started();
        true
    }

    /// Another surface of `namespace` that has not shown yet.
    fn note_successor(&self, namespace: &str, me: &WlSurface) -> Option<WlSurface> {
        self.outputs.iter().find_map(|o| {
            let map = layer_map_for_output(&o.output);
            map.layers()
                .find(|l| {
                    l.namespace() == namespace
                        && l.wl_surface() != me
                        && !smithay::backend::renderer::utils::with_renderer_surface_state(
                            l.wl_surface(),
                            |s| s.buffer().is_some(),
                        )
                        .unwrap_or(false)
                })
                .map(|l| l.wl_surface().clone())
        })
    }

    /// The outro, or the intro turned round (`revert`).
    fn note_outro(note: &mut Note, offset: Point<f64, Logical>, factor: f64) {
        note.park = Park::None;
        match &mut note.slide {
            Some(s) => s.revert(),
            None if factor > 0.0 => note.slide = Some(Slide::outro(offset, factor)),
            None => {}
        }
    }

    /// A parked popup nobody claimed slides out.
    fn fx_note_unclaimed(&mut self, key: &Key, offset: Point<f64, Logical>, _output: &Output) {
        let factor = self.note_factor();
        if let Some(n) = self
            .wm
            .fx
            .notes
            .iter_mut()
            .find(|n| n.key == *key && n.park == Park::Closed)
        {
            Self::note_outro(n, offset, factor);
            self.fx_started();
        }
    }

    /// Claims whose surface never showed: they slide out where they were.
    pub fn fx_note_expire(&mut self) {
        let factor = self.note_factor();
        let now = Instant::now();
        for n in &mut self.wm.fx.notes {
            if matches!(&n.park, Park::Claimed(_, t) if now - *t > CLAIM_WAIT) {
                // Where it would go is unknown now: it fades where it is.
                Self::note_outro(n, (0.0, 0.0).into(), factor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn namespaces() {
        assert!(is_notification("caelum-notification"));
        assert!(is_notification("caelum-notification:12"));
        assert!(!is_notification("caelum-notifications"));
        assert_eq!(note_id("caelum-notification:12"), Some("12"));
        assert_eq!(note_id("caelum-notification"), None);
    }

    #[test]
    fn corner_popup_slides_its_width_off_the_right_edge() {
        let screen = r(0.0, 0.0, 1920.0, 1080.0);
        // Caelum's popups: bottom right, a few pixels from the edge.
        let note = r(1920.0 - 8.0 - 360.0, 1080.0 - 44.0 - 120.0, 360.0, 120.0);
        assert_eq!(slide_offset(note, screen, &[], &[]), (360.0, 0.0).into());
        // Far from the edge: half its width.
        let mid = r(1000.0, 500.0, 360.0, 120.0);
        assert_eq!(slide_offset(mid, screen, &[], &[]), (180.0, 0.0).into());
        // A panel on the right edge: up to the panel.
        let panel = r(1880.0, 0.0, 40.0, 1080.0);
        let beside = r(1880.0 - 8.0 - 360.0, 900.0, 360.0, 120.0);
        assert_eq!(
            slide_offset(beside, screen, &[panel], &[]),
            (8.0, 0.0).into()
        );
    }

    #[test]
    fn centred_popup_slides_vertically() {
        let screen = r(0.0, 0.0, 1920.0, 1080.0);
        let top = r(780.0, 10.0, 360.0, 120.0);
        assert_eq!(slide_offset(top, screen, &[], &[]), (0.0, -120.0).into());
        // Another notification above it: it only fades.
        let low = r(780.0, 300.0, 360.0, 120.0);
        let above = r(780.0, 200.0, 360.0, 90.0);
        assert_eq!(slide_offset(low, screen, &[], &[above]), (0.0, 0.0).into());
    }

    #[test]
    fn intro_settles_at_rest_and_fade_first() {
        let mut s = Slide::intro((360.0, 0.0).into(), 1.0);
        let mut fade_done = None;
        for t in 1..200 {
            s.advance(16);
            if fade_done.is_none() && !s.fade.moving() {
                fade_done = Some(t);
            }
            if !s.moving() {
                assert!(s.x.position().abs() <= 1.0);
                assert!((s.fade.position() - 1.0).abs() <= 0.01);
                // The fade settles no later than the slide.
                assert!(fade_done.is_some_and(|f| f <= t));
                return;
            }
        }
        panic!("intro never settled");
    }
}
