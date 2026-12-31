//! KWin's stacking layers.
//!
//! `Wm::stack` is the raise order (KWin's unconstrained stacking order).
//! The order shown is its stable sort by layer: each window's own layer
//! (normal; below when kept below; above when kept above; fullscreen while
//! fullscreen and active),
//! then a forced layer rule. As in KWin the layer is cached and recomputed
//! only where KWin calls `updateLayer` (activation, a move to another
//! output, keep above or below, fullscreen, rules, mapping). Panels (layer-shell `Top`) are in the above
//! layer too, each in its own place: KWin puts a layer surface at the top
//! of the raise order when it appears and when it is left-clicked. Every
//! move to the top of the raise order takes a fresh stamp, windows and
//! layer surfaces alike; each restack gives every shown window a key (0
//! below the above layer, its stamp in it, the maximum above it), and a
//! panel lies above exactly the windows whose key is below its stamp
//! ([`panel_key`], [`layer_stamp`]).

use std::cell::Cell;

use caelum_config::StackLayer;
use smithay::desktop::{LayerSurface, Window, layer_map_for_output};
use smithay::output::Output;
use smithay::utils::Serial;
use smithay::wayland::shell::wlr_layer::Layer;

use super::WmData;
use crate::input::Under;
use crate::state::State;

/// The stacking state in `Wm`.
#[derive(Default)]
pub struct Stacking {
    /// The last stamp handed out.
    clock: u64,
}

/// A window's place in the raise order and relative to the panels.
#[derive(Default)]
struct Place {
    stamp: Cell<u64>,
    key: Cell<u64>,
    /// KWin's `m_layer`; `None` until first read.
    layer: Cell<Option<StackLayer>>,
}

fn place(w: &Window) -> &Place {
    w.user_data().insert_if_missing(Place::default);
    w.user_data().get::<Place>().expect("inserted just above")
}

/// A layer surface's place in the raise order.
#[derive(Default)]
struct LayerPlace(Cell<u64>);

fn layer_place(l: &LayerSurface) -> &LayerPlace {
    l.user_data().insert_if_missing(LayerPlace::default);
    l.user_data().get::<LayerPlace>().expect("inserted just above")
}

/// A layer surface's stamp: when it appeared or was last left-clicked.
pub fn layer_stamp(l: &LayerSurface) -> u64 {
    layer_place(l).0.get()
}

/// `w`'s key as of the last restack: a panel whose stamp is greater lies
/// above it. X11 override-redirect windows (menus, tooltips) are above
/// every panel, but for one left open (`wm_x11_popups_follow`).
pub fn panel_key(w: &Window) -> u64 {
    if w.x11_surface().is_some_and(|x| x.is_override_redirect()) && !WmData::get(w).left_open.get()
    {
        return u64::MAX;
    }
    place(w).key.get()
}

impl State {
    /// `w` went to the top of the raise order: a fresh stamp.
    pub fn wm_stamp(&mut self, w: &Window) {
        self.wm.stacking.clock += 1;
        place(w).stamp.set(self.wm.stacking.clock);
    }

    /// `w` went to the bottom of the raise order.
    pub fn wm_unstamp(&mut self, w: &Window) {
        place(w).stamp.set(0);
    }

    /// Layer surface `l` went to the top of the raise order (it appeared,
    /// or was left-clicked).
    pub fn wm_stamp_layer(&mut self, l: &LayerSurface) {
        self.wm.stacking.clock += 1;
        layer_place(l).0.set(self.wm.stacking.clock);
    }

    /// The window's layer as cached (KWin's `layer`).
    pub fn wm_layer(&self, w: &Window) -> StackLayer {
        let p = place(w);
        p.layer.get().unwrap_or_else(|| {
            let l = self.wm_layer_now(w);
            p.layer.set(Some(l));
            l
        })
    }

    /// KWin's `updateLayer`: the cached layer recomputed.
    pub fn wm_update_layer(&self, w: &Window) {
        place(w).layer.set(Some(self.wm_layer_now(w)));
    }

    /// KWin's layer updates when the active window changes: `setActive` on
    /// the old and the new one updates each and its fullscreen main
    /// window; with several outputs the windows in the fullscreen layer on
    /// the new active window's output are updated too (`activation.cpp`).
    pub fn wm_layers_on_activation(&self, old: Option<&Window>, new: Option<&Window>) {
        for w in [old, new].into_iter().flatten() {
            self.wm_update_layer(w);
            if let Some(main) = self.wm_parent(w)
                && WmData::get(&main).fullscreen.get()
            {
                self.wm_update_layer(&main);
            }
        }
        if let Some(a) = new
            && self.space.outputs().nth(1).is_some()
        {
            let o = self.wm_output_of(a);
            for w in &self.wm.stack {
                if w != a
                    && place(w).layer.get() == Some(StackLayer::Fullscreen)
                    && self.wm_output_of(w) == o
                {
                    self.wm_update_layer(w);
                }
            }
        }
    }

    /// KWin's `sendToOutput`, for the layers: when the active window goes
    /// to `target`, the fullscreen windows there are updated (before it
    /// moves, so for "Window to Screen" the active window still counts as
    /// elsewhere, as in KWin).
    pub fn wm_layers_on_send_to_output(&self, w: &Window, target: &Output) {
        if self.active_window.as_ref() != Some(w) {
            return;
        }
        for x in &self.wm.stack {
            if WmData::get(x).fullscreen.get() && self.wm_output_of(x).as_ref() == Some(target) {
                self.wm_update_layer(x);
            }
        }
    }

    /// The window's layer now: KWin's `belongsToLayer`, then the rules'
    /// `checkLayer`.
    fn wm_layer_now(&self, w: &Window) -> StackLayer {
        let own = if let Some(l) =
            crate::protocols::plasma_shell::layer(w).or_else(|| crate::xwayland::x11_layer(w))
        {
            l
        } else if WmData::get(w).keep_below.get() {
            StackLayer::Below
        } else if self.wm_active_fullscreen(w) {
            StackLayer::Fullscreen
        } else if WmData::get(w).keep_above.get() {
            StackLayer::Above
        } else {
            StackLayer::Normal
        };
        self.wm_rules_layer(w, own)
    }

    /// KWin's `isActiveFullScreen`: fullscreen, and the active window is
    /// this one, one of its transients, or on another output.
    fn wm_active_fullscreen(&self, w: &Window) -> bool {
        if !WmData::get(w).fullscreen.get() {
            return false;
        }
        let Some(active) = &self.active_window else {
            return false;
        };
        if active == w {
            return true;
        }
        // KWin's `!ac->isOnOutput(output())`. Its output is the one it is
        // going to (one moved off an output that left may not have taken
        // its new size yet, `rearrange`), and the active window's frame
        // meets that output's rectangle (the space's per-element outputs
        // lag until its next refresh).
        if let Some(o) = self.wm_requested_output(w)
            && !self
                .space
                .output_geometry(&o)
                .is_some_and(|g| g.overlaps(self.wm_frame(active)))
        {
            return true;
        }
        let mut p = self.wm_parent(active);
        for _ in 0..64 {
            match p {
                Some(x) if x == *w => return true,
                Some(x) => p = self.wm_parent(&x),
                None => break,
            }
        }
        false
    }

    /// The shown order, bottom first: the raise order sorted by layer
    /// (stable: KWin's per-layer buckets, `stable_sort_is_kwin`), each
    /// transient then lifted above its main window ([`constrain_transients`],
    /// over every managed window as KWin's stacking order holds hidden ones
    /// too), the shown windows of that, then X11 override-redirect windows.
    /// Sets each window's key against the panels; true if any changed.
    pub(super) fn wm_shown_order(&self) -> (Vec<Window>, bool) {
        let mut keyed: Vec<(StackLayer, Window)> = self
            .wm
            .stack
            .iter()
            .map(|w| (self.wm_layer(w), w.clone()))
            .collect();
        keyed.sort_by_key(|(l, _)| *l);
        let mut order: Vec<Window> = keyed.into_iter().map(|(_, w)| w).collect();
        constrain_transients(&mut order, |w| self.wm_parent(w));
        order.retain(|w| self.wm_is_shown(w));
        // Keys rise along the order (the panels merge on that): a transient
        // lifted above its main window takes its main window's key when that
        // is higher than its own.
        let mut moved = false;
        let mut floor = 0;
        for w in &order {
            let p = place(w);
            let own = match self.wm_layer(w).cmp(&StackLayer::Above) {
                std::cmp::Ordering::Less => 0,
                std::cmp::Ordering::Equal => p.stamp.get(),
                std::cmp::Ordering::Greater => u64::MAX,
            };
            let key = own.max(floor);
            floor = key;
            moved |= p.key.replace(key) != key;
        }
        for p in &self.wm.xwayland.override_redirect {
            if !WmData::get(p).left_open.get() {
                order.push(p.clone());
                continue;
            }
            // Above its app's windows, or below all if none is shown.
            let app = order
                .iter()
                .rposition(|w| crate::xwayland::x11_popup_of(p, w));
            let key = app.map_or(0, |i| panel_key(&order[i]));
            moved |= place(p).key.replace(key) != key;
            order.insert(app.map_or(0, |i| i + 1), p.clone());
        }
        (order, moved)
    }

    /// A press in an inactive window's client area: KWin's `commandWindow1`
    /// to 3 (`kwin.kcfg`; `Window::performMousePressCommand`). It is
    /// activated and the click passed on; a left press raises it on its
    /// release ("activate, pass click and raise on release"), so a drag out
    /// of a window behind others can drop onto them; the other buttons
    /// leave it where it is ("activate and pass click").
    pub fn wm_click_activate(&mut self, w: &Window, button: u32, serial: Serial) {
        if self.active_window.as_ref() == Some(w) {
            return self.focus_window(w, serial);
        }
        if button == crate::input::BTN_LEFT {
            self.wm.delayed_raise = Some(w.clone());
        }
        self.focus_window_raising(w, serial, false);
    }

    /// The left release over `w`, or `w` starting to move or resize:
    /// raised if a press left it to be (`Window::performDelayedRaise`),
    /// when it is active or its modal dialog is.
    pub fn wm_delayed_raise(&mut self, w: &Window) {
        if self.wm.delayed_raise.as_ref() != Some(w) {
            return;
        }
        self.wm.delayed_raise = None;
        let active = self.active_window.clone();
        if active.as_ref() == Some(w)
            || active.is_some_and(|a| self.wm_find_modal(w).as_ref() == Some(&a))
        {
            self.wm_raise(w);
        }
    }

    /// Hook (button press, before clients see it): a left press on a
    /// layer surface raises that surface alone (KWin's `commandWindow1`;
    /// a layer surface is never activated); a press on the active window
    /// raises it unless it is the most recently raised, layer surfaces
    /// included (KWin's "click raises active window").
    pub fn wm_click_raise(&mut self, under: &Under, button: u32) {
        match under {
            Under::Layer(l) if button == crate::input::BTN_LEFT => {
                self.wm_stamp_layer(l);
                if l.layer() == Layer::Top {
                    self.queue_redraw_all();
                }
            }
            Under::Window(w) | Under::Titlebar(w, _) if self.active_window.as_ref() == Some(w) => {
                let top = self.wm.stack.iter().rev().find(|x| self.wm_is_shown(x));
                let layers = self
                    .space
                    .outputs()
                    .filter_map(|o| layer_map_for_output(o).layers().map(layer_stamp).max())
                    .max()
                    .unwrap_or(0);
                let most_recent = top == Some(w) && place(w).stamp.get() > layers;
                if !most_recent {
                    self.wm_raise(&w.clone());
                }
            }
            _ => {}
        }
    }
}

/// KWin's `constrainedStackingOrder`: a transient shown below its main
/// window goes directly above it; one already above it (in its own layer or
/// a higher one) stays. Main windows are placed before their transients,
/// breadth first from the windows that are no one's transient, and
/// siblings topmost first, so each later one lands below the earlier ones
/// and siblings keep their order. A loop of parents is left as it is.
fn constrain_transients<T: Clone + PartialEq>(order: &mut Vec<T>, parent: impl Fn(&T) -> Option<T>) {
    // (main window, transient) for the transients in `order`.
    let pairs: Vec<(T, T)> = order
        .iter()
        .filter_map(|t| parent(t).map(|p| (p, t.clone())))
        .collect();
    let pos = |order: &[T], t: &T| order.iter().position(|x| x == t);
    let topmost_first = |order: &[T], v: &mut Vec<usize>| {
        v.sort_by_key(|&i| std::cmp::Reverse(pos(order, &pairs[i].1)));
    };
    let mut queued = vec![false; pairs.len()];
    let mut roots: Vec<usize> = (0..pairs.len())
        .filter(|&i| !pairs.iter().any(|(_, t)| *t == pairs[i].0))
        .collect();
    topmost_first(order, &mut roots);
    for &i in &roots {
        queued[i] = true;
    }
    let mut queue: std::collections::VecDeque<usize> = roots.into();
    while let Some(i) = queue.pop_front() {
        let (main, t) = &pairs[i];
        let (Some(below), Some(above)) = (pos(order, main), pos(order, t)) else {
            continue;
        };
        if above < below {
            let t = order.remove(above);
            order.insert(below, t);
        }
        let mut children: Vec<usize> = (0..pairs.len()).filter(|&j| pairs[j].0 == *t).collect();
        topmost_first(order, &mut children);
        for j in children {
            if !queued[j] {
                queued[j] = true;
                queue.push_back(j);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::constrain_transients;

    /// `order` constrained, with `parents` as (transient, main) pairs.
    fn constrained(order: &[char], parents: &[(char, char)]) -> String {
        let mut v = order.to_vec();
        constrain_transients(&mut v, |c| parents.iter().find(|(t, _)| t == c).map(|(_, p)| *p));
        v.into_iter().collect()
    }

    #[test]
    fn a_transient_below_its_main_window_goes_directly_above_it() {
        assert_eq!(constrained(&['d', 'x', 'p', 'y'], &[('d', 'p')]), "xpdy");
        // Above already: it stays, as do the others.
        assert_eq!(constrained(&['p', 'x', 'd'], &[('d', 'p')]), "pxd");
        assert_eq!(constrained(&['p', 'd'], &[('d', 'p')]), "pd");
    }

    #[test]
    fn transient_siblings_keep_their_order() {
        assert_eq!(constrained(&['a', 'b', 'p', 'x'], &[('a', 'p'), ('b', 'p')]), "pabx");
        assert_eq!(constrained(&['b', 'a', 'p'], &[('a', 'p'), ('b', 'p')]), "pba");
    }

    #[test]
    fn chains_are_placed_from_the_main_window_up() {
        // c is a transient of p, which is a transient of g.
        assert_eq!(constrained(&['c', 'p', 'g', 'x'], &[('c', 'p'), ('p', 'g')]), "gpcx");
        assert_eq!(constrained(&['p', 'c', 'x', 'g'], &[('c', 'p'), ('p', 'g')]), "xgpc");
    }

    #[test]
    fn a_main_window_in_a_higher_layer_lifts_its_transient_into_it() {
        // `n` normal, `k` kept above with its dialog `d` in the normal layer.
        assert_eq!(constrained(&['d', 'n', 'k'], &[('d', 'k')]), "nkd");
    }

    #[test]
    fn a_loop_of_parents_is_left_alone() {
        assert_eq!(constrained(&['a', 'b', 'x'], &[('a', 'b'), ('b', 'a')]), "abx");
    }
}
