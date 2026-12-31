//! The agent and its dialogs together, without a display: wisp's headless
//! backend draws the windows, the test types into them, and a mock polkitd
//! on a private bus checks the answers. Nothing reaches the system bus, the
//! real polkitd or the live session.

mod common;

use caelum_polkit::agent::{AGENT_PATH, Agent, ERROR_CANCELLED};
use caelum_polkit::dialog::{Msg, PolkitApp};
use caelum_sysui::pump;
use caelum_sysui::testbus::PrivateBus;
use common::{Cmd, Seen, helper, mock_authority, scratch};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use wisp::dbus::Connection;
use wisp::event::{Key, KeyEvent};
use wisp::ui::access::AccessAction;
use wisp::{Headless, WindowId};

struct Rig {
    _bus: PrivateBus,
    agent: Rc<RefCell<Agent>>,
    ui: Headless<PolkitApp>,
    cmd: Sender<Cmd>,
    seen: Receiver<Seen>,
    mock: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.cmd.send(Cmd::Quit);
        if let Some(t) = self.mock.take() {
            let _ = t.join();
        }
    }
}

impl Rig {
    fn new() -> Rig {
        Rig::with_sound(None)
    }

    /// With the dialog's sound sent on `sound_bus`.
    fn with_sound(sound_bus: Option<String>) -> Rig {
        let bus = PrivateBus::start(&scratch()).unwrap();
        let (cmd, seen, mock) = mock_authority(bus.address.clone());
        let conn = Connection::open(&bus.address).unwrap();
        let agent = Agent::new(conn, Some(helper()), "test-session".into(), "C".into()).unwrap();
        let agent = Rc::new(RefCell::new(agent));
        let mut app = PolkitApp::new(
            agent.clone(),
            caelum_sysui::theme::wisp_theme(&caelum_config::Theme::default()),
        );
        app.sound_bus = sound_bus;
        let ui = Headless::without_window(app, 1.0);
        let rig = Rig {
            _bus: bus,
            agent,
            ui,
            cmd,
            seen,
            mock: Some(mock),
        };
        assert!(
            matches!(rig.seen.recv_timeout(Duration::from_secs(5)), Ok(Seen::Registered { path, .. }) if path == AGENT_PATH)
        );
        rig
    }

    /// Lets the agent and the UI run until `done` holds.
    fn run_until(&mut self, mut done: impl FnMut(&mut Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out");
            // The headless backend does not poll loop sources; pump the agent here
            // and hand its output to the app as the real loop would.
            let out = pump::step(&mut *self.agent.borrow_mut(), Duration::from_millis(5)).unwrap();
            for ui in out {
                self.ui.send(Msg::Ui(ui));
            }
            self.ui.settle();
        }
    }

    fn next_seen(&mut self) -> Seen {
        let mut got = None;
        self.run_until(|r| {
            got = r.seen.try_recv().ok();
            got.is_some()
        });
        got.unwrap()
    }

    /// Starts a request and waits for its dialog to show a prompt.
    fn begin(&mut self, cookie: &str) -> (u64, WindowId) {
        self.cmd
            .send(Cmd::Begin {
                cookie: cookie.into(),
                uids: vec![me()],
            })
            .unwrap();
        let mut id = None;
        self.run_until(|r| {
            id = r.agent.borrow().open_requests().last().copied();
            id.and_then(|id| r.ui.app().dialog(id))
                .is_some_and(|d| d.prompt.is_some())
        });
        let id = id.unwrap();
        (id, self.ui.app().window_of(id).unwrap())
    }

    fn press(&mut self, w: WindowId, key: Key) {
        self.ui.key(
            w,
            KeyEvent {
                key,
                text: None,
                mods: Default::default(),
                repeat: false,
            },
        );
    }
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

#[test]
fn typing_without_a_click_and_enter_authenticates() {
    let mut rig = Rig::new();
    let (id, w) = rig.begin("cookie-ui-1");
    let png = scratch().join("dialog.png");
    rig.ui.save_png(w, &png).unwrap();
    rig.ui.type_text(w, "hunter2");
    let tree = rig.ui.access_tree(w).unwrap();
    let names: Vec<_> = tree.nodes.values().map(|n| n.access.name.clone()).collect();
    assert!(
        names
            .iter()
            .any(|n| n.contains("\u{25CF}\u{25CF}\u{25CF}\u{25CF}\u{25CF}\u{25CF}\u{25CF}")),
        "seven dots: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("hunter2")),
        "the password is never drawn"
    );
    rig.press(w, Key::Enter);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-ui-1".into(),
            error: None
        }
    );
    assert!(rig.ui.app().window_of(id).is_none());
    assert!(rig.ui.windows().is_empty(), "the dialog closed");
}

#[test]
fn backspace_and_retry_after_a_wrong_password() {
    let mut rig = Rig::new();
    let (id, w) = rig.begin("cookie-ui-2");
    rig.ui.type_text(w, "hunter23");
    rig.press(w, Key::Backspace);
    rig.press(w, Key::Backspace);
    rig.press(w, Key::Enter);
    // "hunter" is wrong; the dialog stays, says so, and prompts again.
    rig.run_until(|r| {
        r.ui.app()
            .dialog(id)
            .is_some_and(|d| d.failed && d.prompt.is_some())
    });
    rig.ui.type_text(w, "hunter2");
    rig.press(w, Key::Enter);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-ui-2".into(),
            error: None
        }
    );
}

#[test]
fn escape_cancels() {
    let mut rig = Rig::new();
    let (_, w) = rig.begin("cookie-ui-3");
    rig.ui.type_text(w, "abc");
    rig.press(w, Key::Escape);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-ui-3".into(),
            error: Some(ERROR_CANCELLED.into())
        }
    );
    assert!(rig.ui.windows().is_empty());
}

#[test]
fn cancel_button_cancels() {
    let mut rig = Rig::new();
    let (_, w) = rig.begin("cookie-ui-5");
    let tree = rig.ui.access_tree(w).unwrap();
    let cancel = tree
        .nodes
        .iter()
        .find(|(_, n)| n.access.name == "Cancel")
        .map(|(id, _)| *id)
        .expect("a Cancel button");
    rig.ui.access_action(w, cancel, AccessAction::Click);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-ui-5".into(),
            error: Some(ERROR_CANCELLED.into())
        }
    );
}

#[test]
fn closing_the_window_cancels() {
    let mut rig = Rig::new();
    let (_, w) = rig.begin("cookie-ui-4");
    rig.ui.compositor_closes(w);
    assert_eq!(
        rig.next_seen(),
        Seen::Answered {
            cookie: "cookie-ui-4".into(),
            error: Some(ERROR_CANCELLED.into())
        }
    );
}

/// The dialog's sound goes to the shell's `org.caelum.Sounds1` on the
/// session bus (here a private one), once per dialog, as polkit-kde-agent
/// sends its `authenticate` event.
#[test]
fn a_dialog_asks_the_shell_for_its_sound() {
    use caelum_polkit::sound;
    use wisp::dbus::{Message, Value};
    let session = PrivateBus::start(&scratch()).unwrap();
    let mut shell = Connection::open(&session.address).unwrap();
    let r = shell
        .call(
            Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                vec![Value::str(sound::NAME), Value::U32(4)],
            ),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(r.body.first().and_then(Value::as_u32), Some(1));
    let mut rig = Rig::with_sound(Some(session.address.clone()));
    let _ = rig.begin("cookie-sound");
    let deadline = Instant::now() + Duration::from_secs(5);
    let call = loop {
        assert!(Instant::now() < deadline, "no sound request");
        let got = shell.recv(Duration::from_millis(50)).unwrap();
        if let Some(m) = got.filter(|m| m.member.as_deref() == Some("PlayEvent")) {
            break m;
        }
    };
    assert_eq!(call.path.as_deref(), Some(sound::PATH));
    assert_eq!(call.interface.as_deref(), Some(sound::INTERFACE));
    let args: Vec<_> = call.body.iter().filter_map(Value::as_str).collect();
    assert_eq!(args, [sound::COMPONENT, "authenticate"]);
}
