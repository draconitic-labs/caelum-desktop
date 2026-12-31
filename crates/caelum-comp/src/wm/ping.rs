//! Pinging clients and KWin's `frozenapp` effect.
//!
//! KWin pings a Wayland window's client when it takes focus and when it is
//! asked to close (`XdgToplevelWindow::takeFocus`, `closeWindow`). Half the
//! kill timeout (`KillPingTimeout`, 5000 ms) without a pong marks the
//! client's windows unresponsive (`pingDelayed`); the pong marks them
//! responsive again. `frozenapp.js` greys an unresponsive window out
//! (saturation 0.1, brightness 1.5 over 1500 ms, held) and brings it back
//! over 250 ms when it answers.
//!
//! Smithay keeps one ping in flight per client: a ping asked for while one
//! is pending joins it, since the pending ping's pong is the first sign of
//! life either would get (M11 `joined_ping_same_pong`).
//!
//! The whole timeout without a pong after a close asks whether to kill the
//! client (`pingTimeout` with `CloseWindow`; [`super::kill`]); its pong
//! ends the question. X11 windows are pinged when asked to close
//! (`X11Window::pingWindow`, EWMH `_NET_WM_PING`), one ping at a time per
//! window: half the timeout greys the window, the other half asks. Smithay
//! keeps an unanswered X11 ping too; a close after the question pings again
//! with that ping's timestamp, which the client's first answer carries.

use std::time::Duration;

use smithay::desktop::{Window, WindowSurface};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{SERIAL_COUNTER, Serial};
use smithay::wayland::shell::PingError;
use smithay::wayland::shell::xdg::ShellClient;
use smithay::xwayland::xwm::PingError as X11PingError;

use super::fx::{Anim, Attr, Curve, Key, Tag, Timeline};
use crate::input::Under;
use crate::state::State;

/// `XdgShellInterface`'s `pingDelayed`: half of `KillPingTimeout` (5000).
pub const PING_DELAY_MS: u64 = 2500;
/// `pingTimeout`: the whole `KillPingTimeout`.
pub const PING_TIMEOUT_MS: u64 = 5000;

/// `frozenapp.js`: in 1500 ms (held), out 250 ms, both `animationTime`.
pub const FROZEN_IN_MS: u32 = 1500;
pub const FROZEN_OUT_MS: u32 = 250;
pub const FROZEN_SATURATION: f64 = 0.1;
pub const FROZEN_BRIGHTNESS: f64 = 1.5;

/// How many motions go by before the client under the pointer is pinged,
/// and how many it is sent while a ping goes unanswered
/// (`State::wm_takes_motion`).
const MOTIONS_PER_PING: u32 = 1024;
const MOTIONS_UNANSWERED: u32 = 4096;

/// The pings in flight and the clients that have not answered in time.
#[derive(Default)]
pub struct Pings {
    pending: Vec<Pending>,
    /// Motions sent since the last ping for them.
    motions: u32,
    frozen: Vec<ShellClient>,
    /// Wayland windows asked to close and not answered since, each with
    /// its close's number.
    closing: Vec<(Window, u32)>,
    /// X11 windows pinged: the timestamp sent and how far it got.
    x11: Vec<X11Ping>,
    /// The last close or X11 ping number given (never 0).
    last: u32,
}

/// A ping a client has not answered yet.
struct Pending {
    client: ShellClient,
    serial: Serial,
    /// Whether its client becomes unresponsive when it goes unanswered.
    /// One sent for the pointer's motions tells nobody, until KWin would
    /// have pinged too.
    watched: bool,
    /// Motions the client was sent since.
    motions: u32,
}

/// An X11 window's ping (`X11Window::ping_timer`, `m_pingTimestamp`).
struct X11Ping {
    window: Window,
    timestamp: u32,
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Sent,
    /// Half the timeout passed: the window is unresponsive.
    Unresponsive,
    /// The whole timeout passed: the kill prompt was asked for. The pong
    /// still counts (`gotPing` compares the last timestamp sent).
    Asked,
}

impl Pings {
    fn next(&mut self) -> u32 {
        self.last = self.last.wrapping_add(1).max(1);
        self.last
    }
}

impl Pings {
    /// Whether `client` missed its last ping.
    pub fn is_frozen(&self, client: &ShellClient) -> bool {
        self.frozen.contains(client)
    }
}

/// The xdg client of a Wayland window (X11 windows are not pinged here).
fn client_of(w: &Window) -> Option<ShellClient> {
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => Some(t.client()),
        WindowSurface::X11(_) => None,
    }
}

impl State {
    /// Pings `w`'s client (`XdgSurfaceWindow::ping`); whether a ping is
    /// now in flight (sent, or one pending that answers this one too).
    pub fn wm_ping(&mut self, w: &Window) -> bool {
        let Some(client) = client_of(w).filter(|_| self.wm_ping_send(w)) else {
            return false;
        };
        let pending = &mut self.wm.fx.pings.pending;
        let ping = pending.iter_mut().find(|p| p.client == client);
        let Some(ping) = ping.filter(|p| !p.watched) else {
            return true;
        };
        ping.watched = true;
        let serial = ping.serial;
        // `ShellClient` is not `Clone`; the window leads back to it.
        let w = w.clone();
        let timer = Timer::from_duration(Duration::from_millis(PING_DELAY_MS));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            state.wm_ping_delayed(&w, serial);
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("ping timer: {e}");
        }
        true
    }

    /// Sends `w`'s client a ping, unless one is pending: that one's pong
    /// answers this one too. False if there is no such client.
    fn wm_ping_send(&mut self, w: &Window) -> bool {
        let Some(client) = client_of(w) else {
            return false;
        };
        let serial = SERIAL_COUNTER.next_serial();
        match client.send_ping(serial) {
            Ok(()) => {}
            Err(PingError::PingAlreadyPending(_)) => return true,
            Err(PingError::DeadSurface) => return false,
        }
        let pending = &mut self.wm.fx.pings.pending;
        pending.retain(|p| p.client != client);
        pending.push(Pending {
            client,
            serial,
            watched: false,
            motions: 0,
        });
        true
    }

    /// Whether what is under the pointer is to hear of its next motion. An
    /// app that reads nothing for minutes (it computes, a debugger or
    /// SIGSTOP holds it, a game loads) is cut off, and so ended, when
    /// `CLIENT_BUFFER` is full of events for it, and the mouse alone fills
    /// that in half a minute. So it is pinged every so many motions, and
    /// while it does not answer it hears of no more; where the pointer is
    /// by then, it is told after its pong (`pointer_refresh`).
    pub fn wm_takes_motion(&mut self, under: &Under) -> bool {
        let Under::Window(w) = under else {
            return true;
        };
        let Some(client) = client_of(w) else {
            return true;
        };
        let pings = &mut self.wm.fx.pings;
        if let Some(p) = pings.pending.iter_mut().find(|p| p.client == client) {
            p.motions = p.motions.saturating_add(1);
            return p.motions <= MOTIONS_UNANSWERED;
        }
        pings.motions += 1;
        if pings.motions >= MOTIONS_PER_PING {
            pings.motions = 0;
            self.wm_ping_send(w);
        }
        true
    }

    /// Asks `w` to close, pinging it as KWin does (`closeWindow`).
    pub fn wm_close(&mut self, w: &Window) {
        if super::is_x11(w) {
            super::close(w);
            self.wm_ping_x11(w);
            return;
        }
        if self.wm_ping(w) {
            self.wm_ping_close(w);
        }
        super::close(w);
    }

    /// A close ping (`PingReason::CloseWindow`): unanswered for the whole
    /// timeout, it asks whether to kill. The first close counts; another
    /// close before an answer changes nothing.
    fn wm_ping_close(&mut self, w: &Window) {
        let pings = &mut self.wm.fx.pings;
        if pings.closing.iter().any(|(x, _)| x == w) {
            return;
        }
        let n = pings.next();
        pings.closing.push((w.clone(), n));
        let w = w.clone();
        let timer = Timer::from_duration(Duration::from_millis(PING_TIMEOUT_MS));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            let closing = &mut state.wm.fx.pings.closing;
            let before = closing.len();
            closing.retain(|(x, m)| !(*x == w && *m == n));
            if closing.len() != before && state.wm.stack.contains(&w) {
                state.wm_kill_prompt(&w);
            }
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("close ping timer: {e}");
        }
    }

    /// `X11Window::pingWindow`: one ping at a time (a new one once the
    /// last has asked to kill), if the window lists `_NET_WM_PING`.
    fn wm_ping_x11(&mut self, w: &Window) {
        let Some(x) = w.x11_surface() else {
            return;
        };
        let pings = &mut self.wm.fx.pings;
        if pings
            .x11
            .iter()
            .any(|p| p.window == *w && p.stage != Stage::Asked)
        {
            return;
        }
        let sent = pings.next();
        let timestamp = match x.send_ping(sent) {
            Ok(()) => sent,
            // Unanswered since an earlier close: its answer counts.
            Err(X11PingError::PingAlreadyPending(old)) => old,
            Err(X11PingError::NotSupported) => return,
            Err(e) => {
                tracing::warn!("pinging X11 window: {e}");
                return;
            }
        };
        let pings = &mut self.wm.fx.pings;
        pings.x11.retain(|p| p.window != *w);
        pings.x11.push(X11Ping {
            window: w.clone(),
            timestamp,
            stage: Stage::Sent,
        });
        self.wm_ping_x11_timer(w, timestamp);
    }

    /// The ping timer: runs twice (`ping_timer`, half the timeout each).
    fn wm_ping_x11_timer(&mut self, w: &Window, timestamp: u32) {
        let w = w.clone();
        let timer = Timer::from_duration(Duration::from_millis(PING_DELAY_MS));
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            state.wm_ping_x11_expired(&w, timestamp);
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("ping timer: {e}");
        }
    }

    fn wm_ping_x11_expired(&mut self, w: &Window, timestamp: u32) {
        let Some(p) = self
            .wm
            .fx
            .pings
            .x11
            .iter_mut()
            .find(|p| p.window == *w && p.timestamp == timestamp)
        else {
            return;
        };
        match p.stage {
            Stage::Sent => {
                p.stage = Stage::Unresponsive;
                self.fx_frozen(w, true);
                self.wm_ping_x11_timer(w, timestamp);
            }
            Stage::Unresponsive => {
                p.stage = Stage::Asked;
                self.wm_kill_prompt(w);
            }
            Stage::Asked => {}
        }
    }

    /// Hook (`XwmHandler::ping_acked`): `X11Window::gotPing`.
    pub fn wm_pong_x11(&mut self, w: &Window, timestamp: u32) {
        let pings = &mut self.wm.fx.pings;
        let Some(i) = pings
            .x11
            .iter()
            .position(|p| p.window == *w && p.timestamp == timestamp)
        else {
            return;
        };
        let p = pings.x11.remove(i);
        if p.stage != Stage::Sent {
            self.fx_frozen(w, false);
        }
        self.wm_kill_prompt_quit(w);
    }

    /// Hook (a window is unmanaged): its pings and prompt end with it.
    pub fn wm_ping_window_gone(&mut self, w: &Window) {
        let pings = &mut self.wm.fx.pings;
        pings.closing.retain(|(x, _)| x != w);
        pings.x11.retain(|p| p.window != *w);
        pings.pending.retain(|p| p.client.alive());
        self.wm_kill_prompt_quit(w);
    }

    /// `pingDelayed`: no pong yet; the client's windows are unresponsive.
    fn wm_ping_delayed(&mut self, w: &Window, serial: Serial) {
        let Some(client) = client_of(w) else {
            return;
        };
        let pings = &mut self.wm.fx.pings;
        let pending = pings
            .pending
            .iter()
            .any(|p| p.client == client && p.serial == serial);
        if !pending || pings.frozen.contains(&client) {
            return;
        }
        if !client.alive() {
            pings.pending.retain(|p| p.client != client);
            return;
        }
        let windows = self.wm_client_windows(&client);
        self.wm.fx.pings.frozen.push(client);
        for w in windows {
            self.fx_frozen(&w, true);
        }
    }

    /// Hook (`XdgShellHandler::client_pong`).
    pub fn wm_pong(&mut self, client: &ShellClient) {
        let windows = self.wm_client_windows(client);
        let pings = &mut self.wm.fx.pings;
        let held = |p: &Pending| p.client == *client && p.motions > MOTIONS_UNANSWERED;
        if pings.pending.iter().any(held) {
            // It missed motions: it is told where the pointer is now.
            self.pointer_hit = None;
            self.pointer_stale = true;
        }
        let pings = &mut self.wm.fx.pings;
        pings.pending.retain(|p| p.client != *client);
        pings.closing.retain(|(w, _)| !windows.contains(w));
        let was = pings.frozen.len();
        pings.frozen.retain(|c| c != client && c.alive());
        let thawed = pings.frozen.len() != was;
        for w in &windows {
            if thawed {
                self.fx_frozen(w, false);
            }
            self.wm_kill_prompt_quit(w);
        }
    }

    /// The managed windows of `client`.
    fn wm_client_windows(&self, client: &ShellClient) -> Vec<Window> {
        self.wm
            .stack
            .iter()
            .filter(|w| client_of(w).as_ref() == Some(client))
            .cloned()
            .collect()
    }

    /// Whether `w` (its client, for Wayland) is unresponsive.
    pub fn wm_frozen(&self, w: &Window) -> bool {
        let pings = &self.wm.fx.pings;
        client_of(w).is_some_and(|c| pings.is_frozen(&c))
            || pings
                .x11
                .iter()
                .any(|p| p.window == *w && p.stage != Stage::Sent)
    }

    /// `frozenapp.js` `windowBecameUnresponsive` / `windowBecameResponsive`.
    pub fn fx_frozen(&mut self, w: &Window, unresponsive: bool) {
        let key = Key::Window(w.clone());
        let held = self.wm.fx.has(&key, Tag::Frozen);
        if unresponsive {
            if !held {
                self.fx_frozen_start(w, FROZEN_IN_MS);
            }
            return;
        }
        if !held {
            return;
        }
        // `cancel` then `animate` from the held values (a cut-short grey
        // jumps to them first, as the script does).
        self.wm.fx.cancel(&key, Tag::Frozen);
        let tl = Timeline::new(self.fx_ms(FROZEN_OUT_MS), Curve::Linear);
        self.wm.fx.animate(
            key,
            vec![
                Anim::new(
                    Tag::Frozen,
                    Attr::Saturation,
                    [FROZEN_SATURATION; 2],
                    [1.0; 2],
                    tl.clone(),
                ),
                Anim::new(
                    Tag::Frozen,
                    Attr::Brightness,
                    [FROZEN_BRIGHTNESS; 2],
                    [1.0; 2],
                    tl,
                ),
            ],
        );
        self.fx_started();
    }

    /// `startAnimation(window, duration)`: a held grey, if `w` is shown.
    /// `duration` 1 is the script's restart (after a minimize or a desktop
    /// change), done at once.
    pub fn fx_frozen_start(&mut self, w: &Window, duration: u32) {
        if !self.wm_is_shown(w) || !self.config.effects.frozenapp {
            return;
        }
        let key = Key::Window(w.clone());
        self.wm.fx.cancel(&key, Tag::Frozen);
        let ms = if duration <= 1 {
            1
        } else {
            self.fx_ms(duration)
        };
        let tl = Timeline::new(ms, Curve::Linear);
        let mut anims = vec![
            Anim::new(
                Tag::Frozen,
                Attr::Saturation,
                [1.0; 2],
                [FROZEN_SATURATION; 2],
                tl.clone(),
            ),
            Anim::new(
                Tag::Frozen,
                Attr::Brightness,
                [1.0; 2],
                [FROZEN_BRIGHTNESS; 2],
                tl,
            ),
        ];
        for a in &mut anims {
            a.keep = true;
        }
        self.wm.fx.animate(key.clone(), anims);
        if duration <= 1 {
            self.wm.fx.complete(&key, Tag::Frozen);
        }
        self.fx_started();
    }
}
