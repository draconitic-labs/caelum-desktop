//! The whole agent against a mock polkitd on a private bus.
//!
//! The bus is a private `dbus-daemon` with no service directories (nothing
//! on it can be activated), the "Authority" is a thread of this test that
//! owns `org.freedesktop.PolicyKit1` on that bus, and the helper is a
//! stand-in script. Nothing here touches the system bus, the real polkitd or
//! the live session's agent.

mod common;

use caelum_polkit::agent::{AGENT_IFACE, AGENT_PATH, Agent, ERROR_CANCELLED, Note, Ui};
use caelum_sysui::pump;
use caelum_sysui::testbus::PrivateBus;
use common::{Cmd, Seen, helper, mock_authority, scratch};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Message, Value};

struct Rig {
    _bus: PrivateBus,
    agent: Agent,
    cmd: Sender<Cmd>,
    seen: Receiver<Seen>,
    mock: Option<std::thread::JoinHandle<()>>,
}

impl Rig {
    fn new() -> Rig {
        let bus = PrivateBus::start(&scratch()).unwrap();
        let (cmd, seen, mock) = mock_authority(bus.address.clone());
        let conn = Connection::open(&bus.address).unwrap();
        let agent = Agent::new(
            conn,
            Some(helper()),
            "test-session".into(),
            "en_US.UTF-8".into(),
        )
        .unwrap();
        let mut rig = Rig {
            _bus: bus,
            agent,
            cmd,
            seen,
            mock: Some(mock),
        };
        assert_eq!(
            rig.next_seen(),
            Seen::Registered {
                session: "test-session".into(),
                locale: "en_US.UTF-8".into(),
                path: AGENT_PATH.into()
            }
        );
        rig
    }

    fn next_seen(&mut self) -> Seen {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(s) = self.seen.try_recv() {
                return s;
            }
            assert!(Instant::now() < deadline, "the mock polkitd saw nothing");
            pump::step(&mut self.agent, Duration::from_millis(5)).unwrap();
        }
    }

    /// Runs the agent until `pred` holds for one of the UI requests it makes.
    fn until(&mut self, mut pred: impl FnMut(&Ui) -> bool) -> Ui {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for ui in pump::step(&mut self.agent, Duration::from_millis(5)).unwrap() {
                if pred(&ui) {
                    return ui;
                }
            }
            assert!(Instant::now() < deadline, "the agent never asked for that");
        }
    }

    /// Runs the agent until the dialog `id` shows a password prompt.
    fn prompt(&mut self, id: u64) -> caelum_polkit::agent::Dialog {
        match self.until(|u| matches!(u, Ui::Update(d) if d.id == id && d.prompt.is_some())) {
            Ui::Update(d) => d,
            _ => unreachable!(),
        }
    }

    fn begin(&mut self, cookie: &str, uids: Vec<u32>) -> caelum_polkit::agent::Dialog {
        self.cmd
            .send(Cmd::Begin {
                cookie: cookie.into(),
                uids,
            })
            .unwrap();
        match self.until(|u| matches!(u, Ui::Open(_))) {
            Ui::Open(d) => d,
            _ => unreachable!(),
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.cmd.send(Cmd::Quit);
        if let Some(t) = self.mock.take() {
            let _ = t.join();
        }
    }
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

#[test]
fn password_success() {
    let mut rig = Rig::new();
    let d = rig.begin("cookie-1", vec![me()]);
    assert_eq!(d.action_id, "org.freedesktop.policykit.exec");
    assert!(d.message.contains("/usr/bin/true"));
    assert_eq!(
        d.details,
        [("program".to_owned(), "/usr/bin/true".to_owned())]
    );
    let d = rig.prompt(d.id);
    assert_eq!(d.prompt, Some((false, "Password: ".into())));
    let name = d.identities[0].name.clone();
    assert!(d.notes.contains(&Note::Info(format!("Hello {name}"))));

    let mut pw = String::from("hunter2");
    let mut out = Vec::new();
    rig.agent.submit(d.id, &mut pw, &mut out);
    assert!(pw.is_empty(), "the password copy is wiped");
    rig.until(|u| *u == Ui::Close(d.id));
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-1".into(),
            error: None
        }
    );
    assert!(rig.agent.open_requests().is_empty());
}

#[test]
fn wrong_password_then_retry() {
    let mut rig = Rig::new();
    let d = rig.begin("cookie-2", vec![me()]);
    rig.prompt(d.id);
    let mut out = Vec::new();
    rig.agent.submit(d.id, &mut "nope".to_owned(), &mut out);
    // The failure restarts the helper, which prompts again.
    let again = rig.prompt(d.id);
    assert!(again.failed);
    assert!(again.notes.contains(&Note::Error("Wrong".into())));
    rig.agent.submit(d.id, &mut "hunter2".to_owned(), &mut out);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-2".into(),
            error: None
        }
    );
}

#[test]
fn user_dismisses() {
    let mut rig = Rig::new();
    let d = rig.begin("cookie-3", vec![me()]);
    rig.prompt(d.id);
    let mut out = Vec::new();
    rig.agent.dismiss(d.id, &mut out);
    assert_eq!(out, [Ui::Close(d.id)]);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-3".into(),
            error: Some(ERROR_CANCELLED.into())
        }
    );
}

#[test]
fn polkitd_cancels() {
    let mut rig = Rig::new();
    let d = rig.begin("cookie-4", vec![me()]);
    rig.prompt(d.id);
    rig.cmd
        .send(Cmd::Cancel {
            cookie: "cookie-4".into(),
        })
        .unwrap();
    rig.until(|u| *u == Ui::Close(d.id));
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-4".into(),
            error: Some(ERROR_CANCELLED.into())
        }
    );
}

#[test]
fn concurrent_requests_are_independent() {
    let mut rig = Rig::new();
    rig.cmd
        .send(Cmd::Begin {
            cookie: "cookie-a".into(),
            uids: vec![me()],
        })
        .unwrap();
    rig.cmd
        .send(Cmd::Begin {
            cookie: "cookie-b".into(),
            uids: vec![me()],
        })
        .unwrap();
    // Both dialogs open and both helpers prompt, in whatever order.
    let mut opened = Vec::new();
    let mut prompted = std::collections::HashSet::new();
    rig.until(|u| {
        match u {
            Ui::Open(d) => opened.push(d.id),
            Ui::Update(d) if d.prompt.is_some() => {
                prompted.insert(d.id);
            }
            _ => {}
        }
        opened.len() == 2 && prompted.len() == 2
    });
    let (a, b) = (opened[0], opened[1]);
    assert_ne!(a, b);
    let mut out = Vec::new();
    rig.agent.submit(b, &mut "hunter2".to_owned(), &mut out);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-b".into(),
            error: None
        }
    );
    assert_eq!(rig.agent.open_requests(), [a]);
    rig.agent.submit(a, &mut "hunter2".to_owned(), &mut out);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-a".into(),
            error: None
        }
    );
}

#[test]
fn identity_choice_restarts_as_that_user() {
    let mut rig = Rig::new();
    let d = rig.begin("cookie-5", vec![0, me()]);
    assert_eq!(d.identities.len(), 2);
    assert_eq!(
        d.identities[d.chosen].uid,
        me(),
        "the user's own identity is chosen first"
    );
    rig.prompt(d.id);
    let root = d.identities.iter().position(|i| i.uid == 0).unwrap();
    let mut out = Vec::new();
    rig.agent.choose(d.id, root, &mut out);
    let d = rig.prompt(d.id);
    assert_eq!(d.chosen, root);
    assert!(
        d.notes.contains(&Note::Info("Hello root".into())),
        "{:?}",
        d.notes
    );
}

#[test]
fn only_polkitd_may_call() {
    let mut rig = Rig::new();
    let mut intruder = Connection::open(&rig._bus.address).unwrap();
    let names = intruder
        .call(
            Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ListNames",
                vec![],
            ),
            Duration::from_secs(5),
        )
        .unwrap();
    // Call the agent object on every other connection: the mock polkitd
    // answers UnknownMethod, the agent must answer AccessDenied.
    let mut denied = 0;
    for n in names.body[0]
        .items()
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| n.starts_with(':'))
    {
        if n == intruder.unique_name {
            continue;
        }
        let serial = intruder
            .send(&Message::call(
                n,
                AGENT_PATH,
                AGENT_IFACE,
                "CancelAuthentication",
                vec![Value::str("cookie-x")],
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "{n} never answered");
            pump::step(&mut rig.agent, Duration::from_millis(5)).unwrap();
            if let Some(r) = intruder.recv(Duration::from_millis(5)).unwrap()
                && r.reply_serial == Some(serial)
            {
                if r.error_name.as_deref() == Some("org.freedesktop.DBus.Error.AccessDenied") {
                    denied += 1;
                }
                break;
            }
        }
    }
    assert_eq!(denied, 1, "exactly the agent refused the intruder");
}
