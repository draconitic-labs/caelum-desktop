//! The portal with its choosers, without a display: wisp's headless backend
//! draws the windows and the test presses keys in them, while a mock
//! frontend and a mock compositor check what comes out.

mod common;

use caelum_ipc::{CastSource, CursorMode, Request};
use caelum_portal::chooser::{Msg, PortalApp};
use caelum_portal::portal::{BUS_NAME, FRONTEND, PORTAL_PATH, Portal, SCREENCAST};
use caelum_sysui::pump;
use caelum_sysui::testbus::PrivateBus;
use common::{MockComp, request_name, scratch};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Message, Value};
use wisp::event::{Key, KeyEvent};
use wisp::ui::access::AccessAction;
use wisp::{Headless, WindowId};

struct Rig {
    _bus: PrivateBus,
    portal: Rc<RefCell<Portal>>,
    ui: Headless<PortalApp>,
    fe: Connection,
    comp: MockComp,
    inbox: Vec<Message>,
}

impl Rig {
    fn new(test: &str) -> Rig {
        let dir = scratch(test);
        let bus = PrivateBus::start(&dir).unwrap();
        let mut fe = Connection::open(&bus.address).unwrap();
        request_name(&mut fe, FRONTEND);
        let comp = MockComp::start();
        let mut portal = Portal::new(
            Connection::open(&bus.address).unwrap(),
            comp.socket.clone(),
            dir.join("Pictures"),
        )
        .unwrap();
        assert!(portal.claim().unwrap());
        let portal = Rc::new(RefCell::new(portal));
        let app = PortalApp::new(
            portal.clone(),
            caelum_sysui::theme::wisp_theme(&caelum_config::Theme::default()),
        );
        let ui = Headless::without_window(app, 1.0);
        Rig {
            _bus: bus,
            portal,
            ui,
            fe,
            comp,
            inbox: Vec::new(),
        }
    }

    /// Lets the portal and the UI run until `done` holds.
    fn run_until(&mut self, mut done: impl FnMut(&mut Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out; compositor saw {:?}",
                self.comp.log()
            );
            // The headless backend does not poll loop sources: pump the portal
            // here and hand its output to the app as the real loop would.
            let out = pump::step(&mut *self.portal.borrow_mut(), Duration::from_millis(5)).unwrap();
            for ui in out {
                self.ui.send(Msg::Ui(ui));
            }
            self.ui.settle();
            while let Some(m) = self.fe.recv(Duration::from_millis(1)).unwrap() {
                self.inbox.push(m);
            }
        }
    }

    fn response(&mut self, serial: u32) -> u32 {
        let mut found = None;
        self.run_until(|r| {
            found = r
                .inbox
                .iter()
                .position(|m| m.reply_serial == Some(serial))
                .map(|i| r.inbox.remove(i));
            found.is_some()
        });
        found.unwrap().body[0].as_u32().unwrap()
    }

    /// A screen cast session of windows and monitors; sends Start and waits
    /// for its chooser window.
    fn start_cast(&mut self) -> (u32, u64, WindowId) {
        let path = format!("{PORTAL_PATH}/session/test/c");
        let call = |rig: &mut Rig, member: &str, body: Vec<Value>| {
            let s = rig
                .fe
                .send(&Message::call(
                    BUS_NAME,
                    PORTAL_PATH,
                    SCREENCAST,
                    member,
                    body,
                ))
                .unwrap();
            assert_eq!(rig.response(s), 0);
        };
        call(
            self,
            "CreateSession",
            vec![
                Value::Path("/r/1".into()),
                Value::Path(path.clone()),
                Value::str("org.example.App"),
                Value::dict_sv(vec![]),
            ],
        );
        call(
            self,
            "SelectSources",
            vec![
                Value::Path("/r/2".into()),
                Value::Path(path.clone()),
                Value::str("org.example.App"),
                Value::dict_sv(vec![
                    ("types", Value::U32(3)),
                    ("cursor_mode", Value::U32(2)),
                ]),
            ],
        );
        let body = vec![
            Value::Path("/r/3".into()),
            Value::Path(path),
            Value::str("org.example.App"),
            Value::str(""),
            Value::dict_sv(vec![]),
        ];
        let serial = self
            .fe
            .send(&Message::call(
                BUS_NAME,
                PORTAL_PATH,
                SCREENCAST,
                "Start",
                body,
            ))
            .unwrap();
        let mut id = None;
        self.run_until(|r| {
            id = r
                .portal
                .borrow()
                .open_requests()
                .last()
                .copied()
                .filter(|&id| r.ui.app().window_of(id).is_some());
            id.is_some()
        });
        let id = id.unwrap();
        (serial, id, self.ui.app().window_of(id).unwrap())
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

#[test]
fn keys_choose_and_share() {
    let mut rig = Rig::new("keys");
    let (serial, id, w) = rig.start_cast();
    let png = scratch("keys").join("chooser.png");
    rig.ui.save_png(w, &png).unwrap();
    let tree = rig.ui.access_tree(w).unwrap();
    let names: Vec<String> = tree.nodes.values().map(|n| n.access.name.clone()).collect();
    for want in [
        "Screens",
        "Windows",
        "Select an area\u{2026}",
        "Mozilla Firefox \u{2014} org.mozilla.firefox",
        "Share",
        "Cancel",
    ] {
        assert!(names.iter().any(|n| n == want), "{want:?} in {names:?}");
    }
    // DP-1, HDMI-A-1, the area, Firefox: three steps down; one too many up and down are harmless.
    for key in [Key::Up, Key::Down, Key::Down, Key::Down] {
        rig.press(w, key);
    }
    assert_eq!(rig.ui.app().selected(id), Some(3));
    rig.press(w, Key::Enter);
    assert_eq!(rig.response(serial), 0);
    assert!(rig.ui.windows().is_empty(), "the chooser closed");
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::StartScreencast {
            source: CastSource::Window { id: 7 },
            cursor: CursorMode::Embedded
        })
    );
}

#[test]
fn escape_cancels() {
    let mut rig = Rig::new("escape");
    let (serial, _, w) = rig.start_cast();
    rig.press(w, Key::Escape);
    assert_eq!(rig.response(serial), 1);
    assert!(rig.ui.windows().is_empty());
}

#[test]
fn cancel_button_cancels() {
    let mut rig = Rig::new("button");
    let (serial, _, w) = rig.start_cast();
    let tree = rig.ui.access_tree(w).unwrap();
    let cancel = tree
        .nodes
        .iter()
        .find(|(_, n)| n.access.name == "Cancel")
        .map(|(id, _)| *id)
        .expect("a Cancel button");
    rig.ui.access_action(w, cancel, AccessAction::Click);
    assert_eq!(rig.response(serial), 1);
}

#[test]
fn clicking_a_choice_selects_it() {
    let mut rig = Rig::new("click");
    let (serial, id, w) = rig.start_cast();
    let tree = rig.ui.access_tree(w).unwrap();
    let hdmi = tree
        .nodes
        .iter()
        .find(|(_, n)| n.access.name.starts_with("HDMI-A-1"))
        .map(|(id, _)| *id)
        .expect("HDMI-A-1");
    rig.ui.access_action(w, hdmi, AccessAction::Click);
    rig.ui.settle();
    assert_eq!(rig.ui.app().selected(id), Some(1));
    let tree = rig.ui.access_tree(w).unwrap();
    let share = tree
        .nodes
        .iter()
        .find(|(_, n)| n.access.name == "Share")
        .map(|(id, _)| *id)
        .unwrap();
    rig.ui.access_action(w, share, AccessAction::Click);
    assert_eq!(rig.response(serial), 0);
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::StartScreencast {
            source: CastSource::Output {
                name: "HDMI-A-1".into()
            },
            cursor: CursorMode::Embedded
        })
    );
}

#[test]
fn closing_the_window_cancels() {
    let mut rig = Rig::new("close");
    let (serial, _, w) = rig.start_cast();
    rig.ui.compositor_closes(w);
    assert_eq!(rig.response(serial), 1);
}
