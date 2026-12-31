//! The greeter's Sleep, Hibernate and Switch User buttons, as Plasma's
//! `SessionManagement` decides and runs them: logind's `CanSuspend` and
//! `CanHibernate` (`yes`, `challenge` and the inhibited answers show the
//! button), `Suspend(true)` / `Hibernate(true)`, and the display manager's
//! `SwitchToGreeter` on the seat in `$XDG_SEAT_PATH`. All on the system
//! bus named by `$DBUS_SYSTEM_BUS_ADDRESS`, so tests use mocks on a
//! private bus.

use crate::ui::{Action, Actions};
use std::time::Duration;
use wisp::dbus::{Connection, Message, Value};

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const DM: &str = "org.freedesktop.DisplayManager";
const SEAT: &str = "org.freedesktop.DisplayManager.Seat";
const TIMEOUT: Duration = Duration::from_secs(3);

/// The system bus: `$DBUS_SYSTEM_BUS_ADDRESS`, or the standard socket.
pub fn system_bus() -> String {
    std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unix:path=/run/dbus/system_bus_socket".into())
}

/// `LogindSessionBackend`'s rule for showing an action.
pub fn allowed(answer: &str) -> bool {
    matches!(
        answer,
        "yes" | "challenge" | "inhibited" | "inhibited-blocked" | "challenge-inhibitor-blocked"
    )
}

/// Which buttons to show. Switch User needs a seat to switch on (Plasma
/// shows it regardless and then does nothing without `XDG_SEAT_PATH`).
pub fn probe(address: &str, seat: Option<&str>) -> Actions {
    let mut actions = Actions {
        switch_user: seat.is_some(),
        ..Actions::default()
    };
    let Ok(mut c) = Connection::open(address) else {
        return actions;
    };
    let mut can = |member: &str| {
        c.call(
            Message::call(LOGIN1, LOGIN1_PATH, MANAGER, member, Vec::new()),
            TIMEOUT,
        )
        .ok()
        .and_then(|r| r.body.first().and_then(Value::as_str).map(allowed))
        .unwrap_or(false)
    };
    actions.suspend = can("CanSuspend");
    actions.hibernate = can("CanHibernate");
    actions
}

/// Run `action` (interactive, as Plasma: polkit may ask).
pub fn run(address: &str, seat: Option<&str>, action: Action) -> Result<(), String> {
    let mut c = Connection::open(address).map_err(|e| e.to_string())?;
    let m = match action {
        Action::Suspend => Message::call(
            LOGIN1,
            LOGIN1_PATH,
            MANAGER,
            "Suspend",
            vec![Value::Bool(true)],
        ),
        Action::Hibernate => Message::call(
            LOGIN1,
            LOGIN1_PATH,
            MANAGER,
            "Hibernate",
            vec![Value::Bool(true)],
        ),
        // The screen is already locked (Plasma locks first, then switches).
        Action::SwitchUser => Message::call(
            DM,
            seat.ok_or("no XDG_SEAT_PATH")?,
            SEAT,
            "SwitchToGreeter",
            Vec::new(),
        ),
    };
    c.call(m, TIMEOUT).map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plasma_shows_inhibited_and_challenged_actions() {
        for a in [
            "yes",
            "challenge",
            "inhibited",
            "inhibited-blocked",
            "challenge-inhibitor-blocked",
        ] {
            assert!(allowed(a), "{a}");
        }
        for a in ["no", "na", ""] {
            assert!(!allowed(a), "{a}");
        }
    }

    #[test]
    fn no_bus_means_no_logind_buttons() {
        let a = probe(
            "unix:path=/nonexistent/caelum-test-bus",
            Some("/org/freedesktop/DisplayManager/Seat0"),
        );
        assert_eq!(
            a,
            Actions {
                suspend: false,
                hibernate: false,
                switch_user: true
            }
        );
        assert!(
            run(
                "unix:path=/nonexistent/caelum-test-bus",
                None,
                Action::Suspend
            )
            .is_err()
        );
    }
}
