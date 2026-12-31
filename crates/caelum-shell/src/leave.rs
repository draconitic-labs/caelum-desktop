//! The logout prompt's countdown, as in Plasma 6.8.
//!
//! Plasma counts down only on its single-choice prompts: the launcher's
//! Log Out, Restart and Shut Down, and the "LogOut", "Reboot" and
//! "Shut Down" session shortcuts. They show "Logging out in 30 seconds"
//! (or "Restarting" / "Shutting down") over "Log Out Now" and Cancel and
//! act when the count reaches 0. Any key press stops the count and leaves
//! the prompt open. Escape, Cancel, a click on the backdrop or a screen lock
//! cancels the prompt. Ctrl+Alt+Delete's prompt with every choice has no
//! countdown.
//!
//! The count runs against a deadline on the monotonic clock, so a suspend
//! pauses it as it pauses Qt's timers. The shell wakes only when the shown
//! number changes: 30 wakeups for 30 seconds, one timer for every output,
//! and a late wakeup never delays the action past the next one. Proofs:
//! `proofs/LogoutCountdown.lean`.

use crate::wm::Choice;
use caelum_config::Action;
use std::time::{Duration, Instant};
use wisp::event::{Event, Key, KeyEvent, Modifiers};
use wisp::prelude::*;
use wisp::ui::{Constraints, EventCx, LayoutCx, PaintCx, Widget as WispWidget};

/// Plasma's `Logout.qml`: `property real timeout: 30`.
pub const TIMEOUT: Duration = Duration::from_secs(30);
const SECOND: Duration = Duration::from_secs(1);

/// Which prompt is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// Every choice and no countdown (Ctrl+Alt+Delete, Plasma's `promptAll`).
    All,
    /// One choice and Cancel, counting down to that choice (Plasma's
    /// `promptLogout`, `promptReboot`, `promptShutDown`).
    Only(Choice),
}

impl Prompt {
    /// The prompt an action asks for, if it asks for one.
    pub fn for_action(action: &Action) -> Option<Prompt> {
        Some(match action {
            Action::LogoutPrompt => Prompt::All,
            Action::LogoutConfirm => Prompt::Only(Choice::LogOut),
            Action::RebootConfirm => Prompt::Only(Choice::Restart),
            Action::PowerOffConfirm => Prompt::Only(Choice::ShutDown),
            _ => return None,
        })
    }
}

/// A countdown to a deadline on the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Countdown {
    deadline: Instant,
}

impl Countdown {
    pub fn new(now: Instant, timeout: Duration) -> Self {
        Countdown {
            deadline: now + timeout,
        }
    }

    /// Whole seconds left, rounded up: 30 when it opens and 0 from the
    /// deadline on (`shown`, `shown_zero_iff`). Rounding down would show 0
    /// for the last second (`floor_shows_zero_early`).
    pub fn shown(&self, now: Instant) -> u64 {
        let left = self.deadline.saturating_duration_since(now);
        left.as_nanos().div_ceil(SECOND.as_nanos()) as u64
    }

    /// How long until the shown number drops, or `None` when the deadline
    /// has passed and the prompt acts (`nextWake`, `shown_drops_at_wake`).
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(now);
        if left.is_zero() {
            return None;
        }
        let part = Duration::from_nanos((left.as_nanos() % SECOND.as_nanos()) as u64);
        Some(if part.is_zero() { SECOND } else { part })
    }
}

/// The line above the buttons: "Logging out in 30 seconds".
pub fn countdown_text(choice: Choice, secs: u64) -> String {
    let doing = match choice {
        Choice::Restart => "Restarting",
        Choice::ShutDown => "Shutting down",
        _ => "Logging out",
    };
    let unit = if secs == 1 { "second" } else { "seconds" };
    format!("{doing} in {secs} {unit}")
}

/// The prompt's root. Every key press reaches `on_key` exactly once,
/// whether or not the prompt has drawn a frame or holds the focus:
///
/// - With the focus here or on the [`Tail`], keys come to this widget
///   (the tail lets them bubble up) and Tab never reaches wisp's focus
///   traversal, so the buttons never take the keyboard focus and Enter
///   can only press the selection the prompt draws.
/// - With no focus, wisp sends every key but Tab to `App::on_key`, which
///   the shell forwards to the same handler, and uses Tab to move the
///   focus: forward to the first focusable widget, which is this root, or
///   back to the last, which is the tail. A focus gain that nothing here
///   asked for is therefore that Tab, and is reported as one.
///
/// Nothing waits for a frame, so a Tab typed the instant the prompt opens
/// selects Cancel and the Enter after it cancels.
pub struct KeyWatch<M> {
    child: [Element<M>; 2],
    on_key: fn(&KeyEvent) -> M,
}

impl<M: 'static> KeyWatch<M> {
    pub fn new(child: impl Into<Element<M>>, on_key: fn(&KeyEvent) -> M) -> Self {
        KeyWatch {
            child: [child.into(), Element::new(Tail { on_key })],
            on_key,
        }
    }
}

/// Tab, or Shift+Tab with `back`.
fn tab(back: bool) -> KeyEvent {
    KeyEvent {
        key: Key::Tab,
        text: None,
        mods: Modifiers {
            shift: back,
            ..Modifiers::default()
        },
        repeat: false,
    }
}

impl<M: 'static> WispWidget<M> for KeyWatch<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        self.child[1].layout(cx, bc.loosen());
        self.child[1].set_pos(Point::ZERO);
        s
    }
    fn paint(&self, _cx: &mut PaintCx, _size: Size) {}
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        match ev {
            Event::FocusGained => {
                cx.emit((self.on_key)(&tab(false)));
                true
            }
            Event::Key(k) => {
                cx.emit((self.on_key)(k));
                true
            }
            _ => false,
        }
    }
    fn focusable(&self) -> bool {
        true
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

/// The last widget in the prompt's focus order: one pixel, drawn as
/// nothing. wisp focuses it only for a Shift+Tab while nothing has the
/// focus, so its focus gain is reported as that Shift+Tab. Keys pressed
/// while it has the focus bubble up to the [`KeyWatch`].
struct Tail<M> {
    on_key: fn(&KeyEvent) -> M,
}

impl<M: 'static> WispWidget<M> for Tail<M> {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        bc.constrain(Size::new(1.0, 1.0))
    }
    fn paint(&self, _cx: &mut PaintCx, _size: Size) {}
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        if matches!(ev, Event::FocusGained) {
            cx.emit((self.on_key)(&tab(true)));
            return true;
        }
        false
    }
    fn focusable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn it_shows_whole_seconds_rounded_up_and_acts_at_the_deadline() {
        let t0 = Instant::now();
        let c = Countdown::new(t0, TIMEOUT);
        assert_eq!(c.shown(t0), 30);
        assert_eq!(c.shown(t0 + MS), 30);
        assert_eq!(c.shown(t0 + 999 * MS), 30);
        assert_eq!(c.shown(t0 + 1000 * MS), 29);
        assert_eq!(c.shown(t0 + 29_999 * MS), 1);
        assert_eq!(c.next_wake(t0 + 29_999 * MS), Some(MS));
        assert_eq!(c.shown(t0 + TIMEOUT), 0);
        assert_eq!(c.next_wake(t0 + TIMEOUT), None);
        assert_eq!(c.next_wake(t0 + TIMEOUT + SECOND), None);
    }

    /// On time, the wakes are one second apart and there is one per shown
    /// number (`wake_on_time`): 29 changes, then the action.
    #[test]
    fn one_wake_per_shown_number() {
        let t0 = Instant::now();
        let c = Countdown::new(t0, TIMEOUT);
        let mut now = t0;
        let mut seen = vec![c.shown(now)];
        let mut wakes = 0;
        while let Some(d) = c.next_wake(now) {
            now += d;
            wakes += 1;
            seen.push(c.shown(now));
        }
        assert_eq!(wakes, 30);
        assert_eq!(seen, (0..=30).rev().collect::<Vec<u64>>());
        assert_eq!(now, t0 + TIMEOUT);
    }

    /// Late wakes do not add up (`late_wake_on_grid`): each one schedules
    /// the next change of the number, and the action comes at most one
    /// wake's lateness after the deadline.
    #[test]
    fn late_wakes_do_not_push_the_deadline() {
        let t0 = Instant::now();
        let c = Countdown::new(t0, TIMEOUT);
        let mut now = t0;
        let late = 300 * MS;
        let mut wakes = 0;
        while let Some(d) = c.next_wake(now) {
            now += d + late;
            wakes += 1;
            assert!(wakes <= 30);
        }
        assert!(
            now >= t0 + TIMEOUT && now <= t0 + TIMEOUT + late,
            "{:?}",
            now - t0
        );
    }

    #[test]
    fn the_line_names_what_happens() {
        assert_eq!(
            countdown_text(Choice::LogOut, 30),
            "Logging out in 30 seconds"
        );
        assert_eq!(countdown_text(Choice::Restart, 1), "Restarting in 1 second");
        assert_eq!(
            countdown_text(Choice::ShutDown, 2),
            "Shutting down in 2 seconds"
        );
    }

    #[test]
    fn actions_pick_their_prompt() {
        assert_eq!(Prompt::for_action(&Action::LogoutPrompt), Some(Prompt::All));
        assert_eq!(
            Prompt::for_action(&Action::LogoutConfirm),
            Some(Prompt::Only(Choice::LogOut))
        );
        assert_eq!(
            Prompt::for_action(&Action::RebootConfirm),
            Some(Prompt::Only(Choice::Restart))
        );
        assert_eq!(
            Prompt::for_action(&Action::PowerOffConfirm),
            Some(Prompt::Only(Choice::ShutDown))
        );
        assert_eq!(Prompt::for_action(&Action::Logout), None);
    }
}
