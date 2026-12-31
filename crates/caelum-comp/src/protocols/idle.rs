//! Idle: ext-idle-notify v2 (Caelum's own, lazy), idle-inhibit, the
//! `[idle]` policy (lock, screens off, suspend) and `Request::InhibitIdle`.
//!
//! One `Instant` store per input event, and one timer armed at the earliest
//! pending deadline. When it fires it
//! declares idle what has been idle long enough and re-arms at the next
//! deadline counted from the newest activity; it is never early or late
//! and wakes at most every `θ − δ` while the user is active. Inhibitors
//! (a visible surface's idle inhibitor, the IPC toggle) are read only when
//! it fires, and count as activity then.
//!
//! D-Bus inhibitions (`power/`) act per stage, as powerdevil's policies do: a screen inhibition blocks the lock
//! and, while unlocked, screens off; a sleep inhibition blocks suspend. A
//! blocked stage has no deadline, so it costs no wakeups, and it counts
//! from the moment it is freed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use smithay::delegate_idle_inhibit;
use smithay::desktop::utils::surface_primary_scanout_output;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notification_v1::{
    self, ExtIdleNotificationV1,
};
use smithay::reexports::wayland_protocols::ext::idle_notify::v1::server::ext_idle_notifier_v1::{
    self, ExtIdleNotifierV1,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::with_states;
use smithay::wayland::idle_inhibit::IdleInhibitHandler;

use crate::power::registry::Summary;
use crate::state::State;

/// What a notification object carries.
#[derive(Debug)]
pub struct NoteData {
    timeout: Duration,
    /// `get_input_idle_notification`: counts input only, ignores inhibitors.
    input_only: bool,
    /// Counting starts no earlier than the request (as KWin and wlroots
    /// do), so a client started after a long idle spell is not told at once.
    created: Instant,
    idle: AtomicBool,
}

impl NoteData {
    /// When this notification's idle time started counting.
    fn base(&self, last_input: Instant, last_effective: Instant) -> Instant {
        let last = if self.input_only {
            last_input
        } else {
            last_effective
        };
        last.max(self.created)
    }
}

/// A policy stage of `[idle]` (its index in `Idle::freed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Lock = 0,
    ScreensOff = 1,
    Suspend = 2,
}

const STAGES: [Stage; 3] = [Stage::Lock, Stage::ScreensOff, Stage::Suspend];

/// How long `Request::ScreensOff` waits for the held keys to come up.
const OFF_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct Idle {
    /// The newest input on the seat.
    last_input: Instant,
    /// The first input since the last frame began (`stats.rs`).
    pub unshown: Option<Instant>,
    /// The newest input, inhibition seen at a deadline, or inhibitor
    /// removal: what inhibitor-respecting thresholds count from.
    last_effective: Instant,
    notes: Vec<ExtIdleNotificationV1>,
    inhibitors: Vec<WlSurface>,
    /// IPC clients holding `InhibitIdle { inhibit: true }`.
    ipc_inhibit: Vec<u64>,
    /// Policy stages that fired since the last input.
    fired: Vec<Stage>,
    /// The armed timer and its deadline.
    timer: Option<(RegistrationToken, Instant)>,
    /// Something is in its idle state; the next input resumes it.
    any_idle: bool,
    pub(crate) screens_off: bool,
    /// `Request::ScreensOff` waits for the keys to come up (since when).
    off_when_released: Option<Instant>,
    /// Suspend once the lock the suspend stage started is confirmed.
    pub suspend_when_locked: bool,
    /// What the D-Bus inhibitions block.
    dbus: Summary,
    /// Per stage: whether it was blocked, and when it was last freed (its
    /// count restarts there).
    was_blocked: [bool; 3],
    freed: [Instant; 3],
}

impl Idle {
    pub fn new(dh: &DisplayHandle) -> Idle {
        dh.create_global::<State, ExtIdleNotifierV1, ()>(2, ());
        let now = Instant::now();
        Idle {
            last_input: now,
            unshown: None,
            last_effective: now,
            notes: Vec::new(),
            inhibitors: Vec::new(),
            ipc_inhibit: Vec::new(),
            fired: Vec::new(),
            timer: None,
            any_idle: false,
            screens_off: false,
            off_when_released: None,
            suspend_when_locked: false,
            dbus: Summary::default(),
            was_blocked: [false; 3],
            freed: [now; 3],
        }
    }
}

fn minutes(m: Option<u32>) -> Option<Duration> {
    m.map(|m| Duration::from_secs(u64::from(m) * 60))
}

impl State {
    /// Hook: an input event happened (keyboard, pointer, touch, tablet,
    /// gesture). The whole per-event cost is this store, plus a resume when
    /// something was idle.
    pub fn idle_activity(&mut self) {
        let now = Instant::now();
        let idle = &mut self.protocols.idle;
        idle.unshown.get_or_insert(now);
        idle.last_input = now;
        idle.last_effective = now;
        if idle.any_idle {
            self.idle_resume();
        }
        if self.protocols.idle.off_when_released.is_some() {
            // After this event is handled, when the seat knows the key is up.
            self.loop_handle
                .insert_idle(|state| state.idle_off_if_released());
        }
    }

    /// `Request::ScreensOff`: every screen off as soon as no key is held.
    /// The locker asks on Escape's press (wisp reports presses only), and
    /// the release must not count as the input that wakes them.
    pub fn screens_off_when_released(&mut self) {
        self.protocols.idle.off_when_released = Some(Instant::now());
        self.idle_off_if_released();
    }

    fn idle_off_if_released(&mut self) {
        let Some(asked) = self.protocols.idle.off_when_released else {
            return;
        };
        // A release that never came (a VT switch) must not blank the
        // screens at some later key.
        if asked.elapsed() > OFF_WAIT {
            self.protocols.idle.off_when_released = None;
            return;
        }
        let held = self
            .seat
            .get_keyboard()
            .is_some_and(|k| !k.pressed_keys().is_empty());
        if held {
            return;
        }
        self.protocols.idle.off_when_released = None;
        self.set_screens_power(false);
        // The next input resumes, which turns them on.
        self.protocols.idle.any_idle = true;
    }

    fn stage_after(&self, stage: Stage) -> Option<Duration> {
        let c = &self.config.idle;
        match stage {
            Stage::Lock => minutes(c.lock_after_minutes),
            Stage::ScreensOff => minutes(c.screen_off_after_minutes),
            Stage::Suspend => minutes(c.suspend_after_minutes),
        }
    }

    /// Whether the D-Bus inhibitions block `stage` now. Screen settings
    /// stop mattering on the lock screen (powerdevil's unavailable
    /// policies), so a video playing behind it does not keep the screens on.
    fn stage_blocked(&self, stage: Stage) -> bool {
        let d = self.protocols.idle.dbus;
        match stage {
            Stage::Lock => d.lock_hold,
            Stage::ScreensOff => d.screen && !self.is_locked(),
            Stage::Suspend => d.sleep,
        }
    }

    /// When `stage` started counting: the newest activity, or its freeing.
    fn stage_base(&self, stage: Stage) -> Instant {
        let idle = &self.protocols.idle;
        idle.last_effective.max(idle.freed[stage as usize])
    }

    /// Hook: the D-Bus inhibitions or the lock changed what is blocked. A
    /// stage freed now counts from now; the others keep their counts.
    pub fn idle_blocks_changed(&mut self, now: Instant) {
        for stage in STAGES {
            let blocked = self.stage_blocked(stage);
            let idle = &mut self.protocols.idle;
            let k = stage as usize;
            if idle.was_blocked[k] && !blocked {
                idle.freed[k] = now;
            }
            idle.was_blocked[k] = blocked;
        }
        self.idle_rearm();
    }

    /// The D-Bus inhibitions block `now`. A screen inhibition that starts
    /// while the screens are off and the session unlocked (a call rings, a
    /// video starts) wakes them, as powerdevil does.
    pub fn idle_dbus_policies(&mut self, now: Summary) {
        let before = std::mem::replace(&mut self.protocols.idle.dbus, now);
        if now.screen && !before.screen && self.protocols.idle.screens_off && !self.is_locked() {
            self.idle_activity();
        }
        self.idle_blocks_changed(Instant::now());
    }

    /// Seconds since the last input (`ScreenSaver.GetSessionIdleTime`).
    pub fn idle_seconds(&self) -> u32 {
        u32::try_from(self.protocols.idle.last_input.elapsed().as_secs()).unwrap_or(u32::MAX)
    }

    /// The earliest pending deadline (P3), or `None` when nothing waits.
    fn idle_next_deadline(&self) -> Option<Instant> {
        let idle = &self.protocols.idle;
        let notes = idle.notes.iter().filter_map(|n| {
            let d = n.data::<NoteData>()?;
            if d.idle.load(Ordering::Relaxed) {
                return None;
            }
            Some(d.base(idle.last_input, idle.last_effective) + d.timeout)
        });
        let stages = STAGES
            .iter()
            .filter(|s| !idle.fired.contains(s) && !self.stage_blocked(**s))
            .filter_map(|&s| self.stage_after(s).map(|after| self.stage_base(s) + after));
        notes.chain(stages).min()
    }

    /// Arms the timer at the earliest pending deadline. An armed timer that
    /// is no later is kept: it fires early and re-arms (P1), which costs one
    /// wakeup instead of a re-registration per event.
    pub fn idle_rearm(&mut self) {
        let next = self.idle_next_deadline();
        let idle = &mut self.protocols.idle;
        match (next, idle.timer) {
            (None, Some((token, _))) => {
                self.loop_handle.remove(token);
                self.protocols.idle.timer = None;
            }
            (Some(next), Some((_, armed))) if armed <= next => {}
            (Some(next), current) => {
                if let Some((token, _)) = current {
                    self.loop_handle.remove(token);
                }
                let res =
                    self.loop_handle
                        .insert_source(Timer::from_deadline(next), |_, _, state| {
                            state.protocols.idle.timer = None;
                            state.idle_fire(Instant::now());
                            TimeoutAction::Drop
                        });
                self.protocols.idle.timer = match res {
                    Ok(token) => Some((token, next)),
                    Err(e) => {
                        tracing::warn!("idle timer: {e}");
                        None
                    }
                };
            }
            (None, None) => {}
        }
    }

    /// Whether idle is inhibited now: by the IPC toggle or by an idle
    /// inhibitor on a surface that is shown on some output.
    fn idle_inhibited(&mut self) -> bool {
        let idle = &mut self.protocols.idle;
        idle.inhibitors.retain(|s| s.is_alive());
        !idle.ipc_inhibit.is_empty()
            || idle
                .inhibitors
                .iter()
                .any(|s| with_states(s, |st| surface_primary_scanout_output(s, st).is_some()))
    }

    /// The timer fired at `now`: declare idle what is due, then re-arm.
    fn idle_fire(&mut self, now: Instant) {
        if self.idle_inhibited() {
            self.protocols.idle.last_effective = now;
        }
        let (last_input, last_effective) = {
            let i = &self.protocols.idle;
            (i.last_input, i.last_effective)
        };
        for n in &self.protocols.idle.notes {
            let Some(d) = n.data::<NoteData>() else {
                continue;
            };
            if !d.idle.load(Ordering::Relaxed)
                && d.base(last_input, last_effective) + d.timeout <= now
            {
                d.idle.store(true, Ordering::Relaxed);
                n.idled();
                self.protocols.idle.any_idle = true;
            }
        }
        for stage in STAGES {
            if self.protocols.idle.fired.contains(&stage) || self.stage_blocked(stage) {
                continue;
            }
            if let Some(after) = self.stage_after(stage)
                && self.stage_base(stage) + after <= now
            {
                self.protocols.idle.fired.push(stage);
                self.protocols.idle.any_idle = true;
                self.idle_stage(stage);
            }
        }
        self.idle_rearm();
    }

    fn idle_stage(&mut self, stage: Stage) {
        tracing::info!(?stage, "idle");
        match stage {
            Stage::Lock => self.lock_session(true),
            Stage::ScreensOff => self.set_screens_power(false),
            Stage::Suspend => {
                // Under caelum-session the session locks before sleep itself
                // (logind PrepareForSleep, delay inhibitor).
                if self.config.idle.lock_before_sleep && !self.is_locked() && !self.under_session()
                {
                    self.protocols.idle.suspend_when_locked = true;
                    self.lock_session(false);
                } else {
                    self.suspend();
                }
            }
        }
    }

    /// The first input after anything went idle.
    fn idle_resume(&mut self) {
        let idle = &mut self.protocols.idle;
        idle.any_idle = false;
        idle.fired.clear();
        idle.suspend_when_locked = false;
        for n in &idle.notes {
            if let Some(d) = n.data::<NoteData>()
                && d.idle.swap(false, Ordering::Relaxed)
            {
                n.resumed();
            }
        }
        if self.protocols.idle.screens_off {
            self.set_screens_power(true);
        }
        self.idle_rearm();
    }

    /// Turns every output's display off or on (DPMS through the core's
    /// `State::set_output_power`, which also stops frames while off).
    /// Off, the screens first fade to black (KWin's `kscreen` effect,
    /// `wm/kscreen.rs`) and blank when it ends; on, they fade back in.
    pub fn set_screens_power(&mut self, on: bool) {
        tracing::info!(on, "screens");
        self.protocols.idle.screens_off = !on;
        if !on && self.fx_screens_fade_out() {
            return;
        }
        self.set_outputs_power(on);
        if on {
            self.fx_screens_fade_in();
        }
    }

    /// Every output's display off or on, now.
    pub fn set_outputs_power(&mut self, on: bool) {
        let outputs: Vec<_> = self.outputs.iter().map(|o| o.output.clone()).collect();
        for o in &outputs {
            self.set_output_power(o, on);
        }
    }

    /// Suspends through logind (`systemctl suspend` asks logind, which
    /// honours inhibitors such as a running download's).
    pub fn suspend(&mut self) {
        if let Err(e) = self.spawn(&["systemctl".into(), "suspend".into()]) {
            tracing::warn!("suspend: {e}");
        }
    }

    /// `Request::InhibitIdle` from IPC client `client`.
    pub fn ipc_inhibit_idle(&mut self, client: u64, inhibit: bool) {
        let list = &mut self.protocols.idle.ipc_inhibit;
        list.retain(|&c| c != client);
        if inhibit {
            list.push(client);
        } else {
            self.protocols.idle.last_effective = Instant::now();
        }
    }

    /// An IPC client went away: it no longer inhibits idle.
    pub fn idle_ipc_client_gone(&mut self, client: u64) {
        if self.protocols.idle.ipc_inhibit.contains(&client) {
            self.ipc_inhibit_idle(client, false);
        }
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.protocols.idle.inhibitors.push(surface);
    }

    /// Ending an inhibition counts as activity for the thresholds that
    /// respect inhibitors, so the idle count starts now (not at the last
    /// input, which may be long ago while a video played).
    fn uninhibit(&mut self, surface: WlSurface) {
        let idle = &mut self.protocols.idle;
        idle.inhibitors.retain(|s| s != &surface);
        idle.last_effective = Instant::now();
    }
}
delegate_idle_inhibit!(State);

impl GlobalDispatch<ExtIdleNotifierV1, ()> for State {
    fn bind(
        _state: &mut State,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtIdleNotifierV1>,
        _data: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for State {
    fn request(
        state: &mut State,
        _client: &Client,
        _resource: &ExtIdleNotifierV1,
        request: ext_idle_notifier_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let (id, timeout, input_only) = match request {
            ext_idle_notifier_v1::Request::GetIdleNotification { id, timeout, .. } => {
                (id, timeout, false)
            }
            ext_idle_notifier_v1::Request::GetInputIdleNotification { id, timeout, .. } => {
                (id, timeout, true)
            }
            _ => return,
        };
        let note = data_init.init(
            id,
            NoteData {
                timeout: Duration::from_millis(u64::from(timeout)),
                input_only,
                created: Instant::now(),
                idle: AtomicBool::new(false),
            },
        );
        state.protocols.idle.notes.push(note);
        state.idle_rearm();
    }
}

impl Dispatch<ExtIdleNotificationV1, NoteData> for State {
    fn request(
        _state: &mut State,
        _client: &Client,
        _resource: &ExtIdleNotificationV1,
        _request: ext_idle_notification_v1::Request,
        _data: &NoteData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        // `destroy` is the only request; `destroyed` cleans up.
    }

    fn destroyed(
        state: &mut State,
        _client: ClientId,
        resource: &ExtIdleNotificationV1,
        _data: &NoteData,
    ) {
        state.protocols.idle.notes.retain(|n| n != resource);
        // The timer may now be early for what is left; it re-arms when it fires.
    }
}
