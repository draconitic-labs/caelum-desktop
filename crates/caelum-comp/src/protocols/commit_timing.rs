//! Commit timing (`wp_commit_timing_v1`): a content update may carry a
//! target time and is shown at the first vblank not before it.
//!
//! Smithay's managed mode holds a timed update behind a barrier, and a
//! held update never reaches `CompositorHandler::commit`, so on its own
//! nothing would ask for a frame for it. Here every timed commit wakes a
//! per-surface handler ([`State::commit_timing_wake`]) once the commit's
//! dispatch is over. The handler releases the surface's due barriers
//! ahead of the frame that shows them, at the frame clock's
//! `release_at` (CT4) and up to its `latch` (CT3); the applied update then
//! queues that frame through the ordinary `after_commit` path, which
//! still has the time it needs. Surfaces shown nowhere (or only on a
//! powered-off output) get their updates at the target, but at most one
//! every [`HIDDEN_PERIOD`] (CT7), as KWin paces hidden fifo clients.
//!
//! `set_timestamp` is checked before Smithay sees it: `tv_nsec ≥ 10⁹` is
//! the protocol's `invalid_timestamp`, and `tv_sec` is clamped to a
//! positive `i64` (a target in year 10¹¹ waits, as asked, instead of
//! wrapping into the past). `CAELUM_COMMIT_TIMING=0` leaves the global out.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use smithay::output::Output;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_protocols::wp::commit_timing::v1::server::{
    wp_commit_timer_v1::{self, WpCommitTimerV1},
    wp_commit_timing_manager_v1::{self, WpCommitTimingManagerV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use smithay::utils::{Monotonic, Time};
use smithay::wayland::commit_timing::{
    CommitTimerBarrierStateUserData, CommitTimerStateUserData, CommitTimingManagerState, Timestamp,
};
use smithay::wayland::compositor::{
    CompositorHandler, SurfaceData, add_pre_commit_hook, with_states,
};

use crate::state::State;

/// Hidden surfaces: at most one timed update released per period (30 a
/// second, KWin's floor for hidden fifo clients).
pub const HIDDEN_PERIOD: Duration = Duration::from_nanos(33_333_333);

/// Creates the global unless `CAELUM_COMMIT_TIMING=0`.
pub fn global(dh: &DisplayHandle) {
    if std::env::var_os("CAELUM_COMMIT_TIMING").is_some_and(|v| v == "0") {
        tracing::info!("commit timing off (CAELUM_COMMIT_TIMING=0)");
        return;
    }
    // The state only names the global; Caelum never removes it.
    let _ = CommitTimingManagerState::new::<State>(dh);
}

/// Per surface with a commit timer: the armed wake-up and the last hidden
/// release.
#[derive(Default)]
struct Wake {
    /// When the armed timer fires, and its token.
    timer: Option<(Duration, RegistrationToken)>,
    /// When an update was last released while the surface was hidden.
    hidden_release: Option<Duration>,
}

fn with_wake<R>(surface: &WlSurface, f: impl FnOnce(&mut Wake) -> R) -> Option<R> {
    with_states(surface, |s| {
        s.data_map
            .get::<RefCell<Wake>>()
            .map(|w| f(&mut w.borrow_mut()))
    })
}

/// The earliest target still held on a surface.
fn next_target(states: &SurfaceData) -> Option<Duration> {
    let barriers = states.data_map.get::<CommitTimerBarrierStateUserData>()?;
    let next = barriers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .next_deadline()?;
    Some(to_duration(next))
}

/// Every timestamp passed [`Dispatch`] below: `tv_sec` fits a positive
/// `i64` and `tv_nsec < 10⁹`, so the conversion cannot fail or panic.
fn to_duration(t: Timestamp) -> Duration {
    Duration::from(Time::<Monotonic>::from(t))
}

/// Watches `surface`'s commits once it has a timer. The hook is added
/// before Smithay's (which takes the pending timestamp), and also looks at
/// the barriers already held, so the order of the two does not matter.
fn watch(surface: &WlSurface) {
    let first = with_states(surface, |s| {
        s.data_map
            .insert_if_missing(|| RefCell::new(Wake::default()))
    });
    if !first {
        return;
    }
    add_pre_commit_hook::<State, _>(surface, |state, _, surface| {
        let timed = with_states(surface, |s| {
            s.data_map
                .get::<CommitTimerStateUserData>()
                .is_some_and(|t| t.borrow().timestamp.is_some())
                || next_target(s).is_some()
        });
        if timed {
            // After this dispatch, when Smithay's barrier is in place.
            let surface = surface.downgrade();
            state.loop_handle.insert_idle(move |state| {
                if let Ok(surface) = surface.upgrade() {
                    state.commit_timing_wake(&surface);
                }
            });
        }
    });
}

impl GlobalDispatch<WpCommitTimingManagerV1, bool> for State {
    fn bind(
        state: &mut State,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<WpCommitTimingManagerV1>,
        managed: &bool,
        data_init: &mut DataInit<'_, State>,
    ) {
        <CommitTimingManagerState as GlobalDispatch<WpCommitTimingManagerV1, bool, State>>::bind(
            state, dh, client, resource, managed, data_init,
        );
    }
}

impl Dispatch<WpCommitTimingManagerV1, bool> for State {
    fn request(
        state: &mut State,
        client: &Client,
        manager: &WpCommitTimingManagerV1,
        request: wp_commit_timing_manager_v1::Request,
        managed: &bool,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let wp_commit_timing_manager_v1::Request::GetTimer { surface, .. } = &request {
            watch(surface);
        }
        <CommitTimingManagerState as Dispatch<WpCommitTimingManagerV1, bool, State>>::request(
            state, client, manager, request, managed, dh, data_init,
        );
    }
}

impl Dispatch<WpCommitTimerV1, Weak<WlSurface>> for State {
    fn request(
        state: &mut State,
        client: &Client,
        timer: &WpCommitTimerV1,
        request: wp_commit_timer_v1::Request,
        surface: &Weak<WlSurface>,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let request = match request {
            wp_commit_timer_v1::Request::SetTimestamp {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                if tv_nsec >= 1_000_000_000 {
                    timer.post_error(
                        wp_commit_timer_v1::Error::InvalidTimestamp,
                        "tv_nsec must be less than 1000000000",
                    );
                    return;
                }
                wp_commit_timer_v1::Request::SetTimestamp {
                    tv_sec_hi: tv_sec_hi.min(i32::MAX as u32),
                    tv_sec_lo,
                    tv_nsec,
                }
            }
            other => other,
        };
        <CommitTimingManagerState as Dispatch<WpCommitTimerV1, Weak<WlSurface>, State>>::request(
            state, client, timer, request, surface, dh, data_init,
        );
    }
}

impl State {
    /// When to release `surface`'s update with target `t`: by its output's
    /// frame clock (CT4, CT6), or hidden, at `t` but one [`HIDDEN_PERIOD`]
    /// after the last hidden release (CT7).
    fn release_time(
        &self,
        surface: &WlSurface,
        output: Option<&Output>,
        t: Duration,
        now: Duration,
    ) -> Duration {
        let clock = output.and_then(|o| self.outputs.iter().find(|s| &s.output == o));
        match clock {
            Some(o) => o.frame_clock.release_at(t, now),
            None => {
                let prev = with_wake(surface, |w| w.hidden_release).flatten();
                t.max(prev.map_or(now, |p| p + HIDDEN_PERIOD)).max(now)
            }
        }
    }

    /// The handler: releases what is due on `surface` and arms a timer for
    /// what is not.
    pub fn commit_timing_wake(&mut self, surface: &WlSurface) {
        let now = self.monotonic_now();
        let Some(target) = with_states(surface, next_target) else {
            return;
        };
        let output = self.shown_on(surface);
        let at = self.release_time(surface, output.as_ref(), target, now);
        if at > now {
            self.arm_wake(surface, at, now);
            return;
        }
        // CT3: anything this release may carry. Hidden (CT7): the earliest
        // update only, so a client running ahead is paced one by one.
        let latch = output
            .as_ref()
            .and_then(|o| self.outputs.iter().find(|s| &s.output == o))
            .map_or(target, |o| o.frame_clock.latch(now));
        let signaled = with_states(surface, |s| {
            s.data_map
                .get::<CommitTimerBarrierStateUserData>()
                .is_some_and(|b| {
                    b.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .signal_until(Time::<Monotonic>::from(latch))
                })
        });
        tracing::trace!(
            ?target,
            ?latch,
            ?now,
            signaled,
            hidden = output.is_none(),
            "commit timing release"
        );
        if signaled {
            if output.is_none() {
                with_wake(surface, |w| w.hidden_release = Some(now));
            }
            if let Some(client) = surface.client() {
                let dh = self.display_handle.clone();
                self.client_compositor_state(&client)
                    .blocker_cleared(self, &dh);
            }
        }
        // CT5: what is left is due later, so this arms a timer.
        if let Some(next) = with_states(surface, next_target) {
            let output = self.shown_on(surface);
            let at = self.release_time(surface, output.as_ref(), next, now);
            self.arm_wake(surface, at, now);
        }
    }

    /// Arms `surface`'s wake-up for `at`, unless one is armed no later.
    fn arm_wake(&mut self, surface: &WlSurface, at: Duration, now: Duration) {
        // Beyond `Instant`'s range: the update waits forever, as asked.
        let Some(deadline) = Instant::now().checked_add(at.saturating_sub(now)) else {
            return;
        };
        let old = with_wake(surface, |w| match w.timer {
            Some((t, _)) if t <= at => None,
            _ => Some(w.timer.take()),
        })
        .flatten();
        let Some(old) = old else {
            return;
        };
        if let Some((_, token)) = old {
            self.loop_handle.remove(token);
        }
        let weak = surface.downgrade();
        let token =
            self.loop_handle
                .insert_source(Timer::from_deadline(deadline), move |_, _, state| {
                    if let Ok(surface) = weak.upgrade() {
                        with_wake(&surface, |w| w.timer = None);
                        state.commit_timing_wake(&surface);
                    }
                    TimeoutAction::Drop
                });
        match token {
            Ok(token) => {
                with_wake(surface, |w| w.timer = Some((at, token)));
            }
            Err(e) => tracing::warn!("commit timing timer: {e}"),
        }
    }
}
