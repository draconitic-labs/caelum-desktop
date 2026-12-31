//! The Sleep, Hibernate and Switch User buttons against a mock logind and
//! a mock display manager on a private bus (no service directories, so
//! nothing real can be reached or activated). Nothing suspends.

use caelum_lock::session;
use caelum_lock::ui::{Action, Actions};
use caelum_sysui::testbus::PrivateBus;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use wisp::dbus::{Connection, Kind, Message, Value};

const SEAT: &str = "/org/freedesktop/DisplayManager/Seat0";

/// Owns login1 and DisplayManager; answers `CanSuspend` with `suspend`,
/// `CanHibernate` with "na", and reports every other call it gets.
fn mock(address: String, suspend: &'static str) -> Receiver<String> {
    let (tx, rx) = channel();
    let (ready_tx, ready_rx) = channel();
    std::thread::spawn(move || {
        let mut c = Connection::open(&address).unwrap();
        for name in ["org.freedesktop.login1", "org.freedesktop.DisplayManager"] {
            let r = c
                .call(
                    Message::call(
                        "org.freedesktop.DBus",
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "RequestName",
                        vec![Value::str(name), Value::U32(4)],
                    ),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(r.body.first().and_then(Value::as_u32), Some(1));
        }
        ready_tx.send(()).unwrap();
        loop {
            let Ok(Some(m)) = c.recv(Duration::from_millis(50)) else {
                if tx.send(String::new()).is_err() {
                    return;
                }
                continue;
            };
            if !matches!(m.kind, Kind::Call) {
                continue;
            }
            let member = m.member.clone().unwrap_or_default();
            let reply = match member.as_str() {
                "CanSuspend" => Message::reply_to(&m, vec![Value::str(suspend)]),
                "CanHibernate" => Message::reply_to(&m, vec![Value::str("na")]),
                _ => {
                    let args = format!("{:?}", m.body);
                    let _ = tx.send(format!(
                        "{} {member} {args}",
                        m.path.clone().unwrap_or_default()
                    ));
                    Message::reply_to(&m, vec![])
                }
            };
            c.send(&reply).unwrap();
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    rx
}

fn scratch() -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap())
        .join(".cache/caelum-test/lock-session");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn next_call(rx: &Receiver<String>) -> String {
    loop {
        let s = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if !s.is_empty() {
            return s;
        }
    }
}

#[test]
fn buttons_follow_logind_and_call_it() {
    let bus = PrivateBus::start(&scratch()).unwrap();
    let rx = mock(bus.address.clone(), "yes");
    assert_eq!(
        session::probe(&bus.address, Some(SEAT)),
        Actions {
            suspend: true,
            hibernate: false,
            switch_user: true
        },
        "the user's machine: Sleep and Switch User"
    );
    assert!(
        !session::probe(&bus.address, None).switch_user,
        "no seat, no Switch User"
    );
    session::run(&bus.address, Some(SEAT), Action::Suspend).unwrap();
    assert_eq!(
        next_call(&rx),
        "/org/freedesktop/login1 Suspend [Bool(true)]"
    );
    session::run(&bus.address, Some(SEAT), Action::SwitchUser).unwrap();
    assert_eq!(next_call(&rx), format!("{SEAT} SwitchToGreeter []"));
}

#[test]
fn challenged_and_inhibited_sleep_still_shows() {
    let bus = PrivateBus::start(&scratch()).unwrap();
    let _rx = mock(bus.address.clone(), "challenge-inhibitor-blocked");
    assert!(session::probe(&bus.address, None).suspend);
    let bus2 = PrivateBus::start(&scratch()).unwrap();
    let _rx2 = mock(bus2.address.clone(), "no");
    assert!(!session::probe(&bus2.address, None).suspend);
}
