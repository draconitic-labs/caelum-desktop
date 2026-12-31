//! The visible bell of KWin's `systembell` effect (`plugins/systembell`,
//! KWin 6.8.4; kaccessrc `[Bell]`, `effects.systembell`). With
//! `VisibleBell` on, a ring flashes the ringing window: filled with
//! `VisibleBellColor` (`color.frag`), or with `VisibleBellInvert` its
//! colours turned over in gamma 2.2 (`invert.frag`), for
//! `VisibleBellPause` ms. A flash starts at most every 700 ms (the WCAG
//! limit of three flashes a second, doubled for the way back). A window
//! flashing takes no other ring, sound included. `triggerScreen` on
//! `/org/kde/KWin/Effect/SystemBell1` flashes every window, and
//! `triggerWindow` the active one. The flash is on or off, not animated;
//! the animation speed leaves it alone, as in KWin.
//!
//! KWin paints the redirected window's whole texture with the colour; here
//! its frame (title bar and surfaces) is filled.

use std::time::{Duration, Instant};

use caelum_ipc::Event;
use smithay::backend::renderer::Color32F;
use smithay::desktop::Window;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use crate::state::State;

/// `m_visualThrottleTimer`.
const THROTTLE: Duration = Duration::from_millis(700);

/// How a flashing window shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flash {
    Invert,
    /// Premultiplied.
    Fill(Color32F),
}

/// The windows flashing (part of `wm::fx::Fx`).
#[derive(Debug, Default)]
pub struct VisibleBell {
    windows: Vec<Window>,
    /// `triggerScreen`: every window.
    all: bool,
    /// When the last flash started.
    last: Option<Instant>,
    /// Which end timers still count.
    generation: u64,
}

impl VisibleBell {
    pub fn shows(&self, w: &Window) -> bool {
        self.all || self.windows.contains(w)
    }

    /// No window flashes (the effect went off).
    pub fn clear(&mut self) {
        self.windows.clear();
        self.all = false;
        self.generation += 1;
    }

    /// Whether a flash may start at `now`.
    fn admit(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < THROTTLE)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// The flash `w` shows now under `config`, if any.
pub fn flash(config: &caelum_config::Config, bell: &VisibleBell, w: &Window) -> Option<Flash> {
    if !bell.shows(w) {
        return None;
    }
    let b = &config.effects.systembell;
    Some(if b.invert {
        Flash::Invert
    } else {
        Flash::Fill(super::render::premul(b.color, 1.0))
    })
}

impl State {
    /// `triggerWindow`: `w` rang. False when it flashes already (KWin then
    /// neither sounds nor flashes again).
    pub fn fx_bell_window(&mut self, w: &Window) -> bool {
        if self.wm.fx.bell.windows.contains(w) {
            return false;
        }
        let b = &self.config.effects.systembell;
        let (visible, pause) = (b.visible, b.pause_ms);
        if visible && self.wm.fx.bell.admit(Instant::now()) {
            self.wm.fx.bell.windows.push(w.clone());
            let w = w.clone();
            self.fx_bell_until(pause, move |bell| bell.windows.retain(|x| *x != w));
        }
        true
    }

    /// `triggerScreen`: every window flashes. False while they do.
    pub fn fx_bell_screen(&mut self) -> bool {
        if self.wm.fx.bell.all {
            return false;
        }
        let b = &self.config.effects.systembell;
        let (visible, pause) = (b.visible, b.pause_ms);
        if visible && self.wm.fx.bell.admit(Instant::now()) {
            self.wm.fx.bell.all = true;
            self.fx_bell_until(pause, |bell| bell.all = false);
        }
        true
    }

    /// `/org/kde/KWin/Effect/SystemBell1`: `triggerScreen` (`screen`) or
    /// `triggerWindow` (the active window), with the sound.
    pub fn fx_bell_trigger(&mut self, screen: bool) {
        if !self.config.effects.systembell.enabled {
            return;
        }
        let rang = if screen {
            self.fx_bell_screen()
        } else {
            match self.active_window.clone() {
                Some(w) => self.fx_bell_window(&w),
                None => false,
            }
        };
        if rang && self.protocols.system_bell.admit(Instant::now()) {
            self.ipc_broadcast(&Event::Bell);
        }
    }

    /// Draws the flash now and ends it with `end` after `ms`.
    fn fx_bell_until(&mut self, ms: u32, end: impl FnOnce(&mut VisibleBell) + 'static) {
        let generation = self.wm.fx.bell.generation;
        let mut end = Some(end);
        let timer = Timer::from_duration(Duration::from_millis(ms as u64));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            if state.wm.fx.bell.generation == generation
                && let Some(end) = end.take()
            {
                end(&mut state.wm.fx.bell);
                state.queue_redraw_all();
            }
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("visible bell timer: {e}");
        }
        self.queue_redraw_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flashes_start_at_most_every_700_ms() {
        let mut b = VisibleBell::default();
        let t = Instant::now();
        assert!(b.admit(t));
        assert!(!b.admit(t + Duration::from_millis(699)));
        assert!(b.admit(t + Duration::from_millis(700)));
    }
}
