//! The RemoteDesktop backend: consent, restore, input forwarding, screens,
//! ConnectToEIS and the end of a session, against the mock compositor and
//! a mock frontend on a private bus.

mod common;

use caelum_ipc::{CastSource, CursorMode, Rect, RemoteInput, Request};
use caelum_portal::portal::clipboard::CLIPBOARD;
use caelum_portal::portal::remote::REMOTE_DESKTOP;
use caelum_portal::portal::{ChoiceKind, PORTAL_PATH, Purpose, SCREENCAST, SESSION, Target, Ui};
use common::{Logged, Rig, request_name};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wisp::dbus::{Connection, Kind, Message, Value};

const APP: &str = "org.example.App";

/// CreateSession then SelectDevices with `options`; returns the session path.
fn session(rig: &mut Rig, name: &str, options: Vec<(&str, Value)>) -> String {
    let path = format!("{PORTAL_PATH}/session/test/{name}");
    let (code, results) = rig.call(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "CreateSession",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/{name}_c")),
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(
        results.get("session_id").and_then(Value::as_str),
        Some(path.as_str())
    );
    let (code, _) = rig.call(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "SelectDevices",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/{name}_d")),
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(options),
        ],
    );
    assert_eq!(code, 0);
    path
}

fn start(rig: &mut Rig, path: &str, name: &str) -> u32 {
    rig.send(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "Start",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/{name}_s")),
            Value::Path(path.into()),
            Value::str(APP),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    )
}

/// Sends `Notify<what>` and checks its empty answer.
fn notify(rig: &mut Rig, path: &str, what: &str, mut args: Vec<Value>) {
    let mut body = vec![Value::Path(path.into()), Value::dict_sv(vec![])];
    body.append(&mut args);
    let s = rig.send(PORTAL_PATH, REMOTE_DESKTOP, what, body);
    let m = rig.reply(s);
    assert_eq!(m.kind, Kind::Return, "{what}: {m:?}");
    assert!(m.body.is_empty());
}

/// The connection the compositor saw `RemoteDesktop` on.
fn grant_conn(rig: &Rig) -> (usize, u32) {
    rig.comp
        .log()
        .into_iter()
        .find_map(|l| match l {
            Logged::Request(n, Request::RemoteDesktop { devices }) => Some((n, devices)),
            _ => None,
        })
        .expect("a RemoteDesktop request")
}

/// What the compositor saw on connection `n`.
fn on_conn(rig: &Rig, n: usize) -> Vec<Request> {
    rig.comp
        .log()
        .into_iter()
        .filter_map(|l| match l {
            Logged::Request(c, r) if c == n => Some(r),
            _ => None,
        })
        .collect()
}

fn closed(rig: &Rig, n: usize) -> bool {
    rig.comp.log().contains(&Logged::Closed(n))
}

/// Waits for the compositor to see `n` close.
fn wait_closed(rig: &mut Rig, n: usize) {
    rig.pump_until(|r| closed(r, n));
}

#[test]
fn properties_and_introspection() {
    let mut rig = Rig::new("rd_properties");
    let s = rig.send(
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        vec![Value::str(REMOTE_DESKTOP)],
    );
    let m = rig.reply(s);
    assert_eq!(m.body[0].get("AvailableDeviceTypes"), Some(&Value::U32(7)));
    assert_eq!(m.body[0].get("version"), Some(&Value::U32(2)));
    let s = rig.send(
        PORTAL_PATH,
        "org.freedesktop.DBus.Introspectable",
        "Introspect",
        vec![],
    );
    let xml = rig.reply(s).body[0].as_str().unwrap().to_owned();
    assert!(xml.contains(r#"<interface name="org.freedesktop.impl.portal.RemoteDesktop">"#));
    assert!(xml.contains(r#"<method name="ConnectToEIS">"#));
    assert!(xml.contains(r#"<interface name="org.freedesktop.impl.portal.Clipboard">"#));
    assert!(xml.contains(r#"<signal name="SelectionTransfer">"#));
    assert!(xml.trim_end().ends_with("</node>"));
    let s = rig.send(
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        vec![Value::str(CLIPBOARD)],
    );
    assert_eq!(rig.reply(s).body[0].get("version"), Some(&Value::U32(1)));
}

#[test]
fn touch_is_mapped_through_its_stream() {
    let mut rig = Rig::new("rd_touch");
    let path = session(&mut rig, "t", vec![("types", Value::U32(4))]);
    let (code, _) = rig.call(
        PORTAL_PATH,
        SCREENCAST,
        "SelectSources",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/t_src")),
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(vec![
                ("types", Value::U32(1)),
                ("multiple", Value::Bool(true)),
            ]),
        ],
    );
    assert_eq!(code, 0);
    let s = start(&mut rig, &path, "t");
    let c = rig.chooser();
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert_eq!(results.get("devices"), Some(&Value::U32(4)));
    let (n, devices) = grant_conn(&rig);
    assert_eq!(devices, 4);
    // Down on the second screen (HDMI-A-1 at x 2560), a move, a lift.
    notify(
        &mut rig,
        &path,
        "NotifyTouchDown",
        vec![
            Value::U32(42),
            Value::U32(3),
            Value::F64(10.0),
            Value::F64(20.0),
        ],
    );
    notify(
        &mut rig,
        &path,
        "NotifyTouchMotion",
        vec![
            Value::U32(42),
            Value::U32(3),
            Value::F64(15.0),
            Value::F64(25.0),
        ],
    );
    notify(&mut rig, &path, "NotifyTouchUp", vec![Value::U32(3)]);
    // No pointer was granted: not forwarded.
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotion",
        vec![Value::F64(1.0), Value::F64(1.0)],
    );
    rig.pump_until(|r| on_conn(r, n).len() >= 6);
    let touch = |input| Request::RemoteInput { input };
    assert_eq!(
        &on_conn(&rig, n)[3..],
        [
            touch(RemoteInput::TouchDown {
                slot: 3,
                x: 2570.0,
                y: 20.0
            }),
            touch(RemoteInput::TouchMotion {
                slot: 3,
                x: 2575.0,
                y: 25.0
            }),
            touch(RemoteInput::TouchUp { slot: 3 }),
        ]
    );
}

#[test]
fn clipboard_needs_data_control() {
    let mut rig = Rig::new("rd_clipboard");
    let path = session(&mut rig, "cb", vec![("types", Value::U32(1))]);
    // Before Start: the frontend's RequestClipboard.
    let s = rig.send(
        PORTAL_PATH,
        CLIPBOARD,
        "RequestClipboard",
        vec![Value::Path(path.clone()), Value::dict_sv(vec![])],
    );
    assert_eq!(rig.reply(s).kind, Kind::Return);
    let s = start(&mut rig, &path, "cb");
    let c = rig.chooser();
    assert_eq!(
        c.purpose,
        Purpose::RemoteControl {
            devices: 1,
            screens: false,
            clipboard: true
        }
    );
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    // The rig gives the portal no Wayland display (never the desktop it
    // runs on): no data control, no clipboard.
    assert_eq!(results.get("clipboard_enabled"), Some(&Value::Bool(false)));
    for (member, args) in [
        ("SelectionRead", vec![Value::str("text/plain")]),
        ("SelectionWrite", vec![Value::U32(0)]),
        (
            "SetSelection",
            vec![Value::dict_sv(vec![(
                "mime_types",
                Value::Array("s".into(), vec![Value::str("text/plain")]),
            )])],
        ),
    ] {
        let mut body = vec![Value::Path(path.clone())];
        body.extend(args);
        let s = rig.send(PORTAL_PATH, CLIPBOARD, member, body);
        let m = rig.reply(s);
        assert_eq!(m.kind, Kind::Error, "{member}");
        assert_eq!(
            m.error_name.as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs"),
            "{member}"
        );
    }
}

#[test]
fn consent_then_input_then_close() {
    let mut rig = Rig::new("rd_consent");
    let path = session(
        &mut rig,
        "a",
        vec![("types", Value::U32(3)), ("persist_mode", Value::U32(2))],
    );
    let s = start(&mut rig, &path, "a");
    let c = rig.chooser();
    assert_eq!(
        c.purpose,
        Purpose::RemoteControl {
            devices: 3,
            screens: false,
            clipboard: false
        }
    );
    assert_eq!(c.app_id, APP);
    assert!(c.choices.iter().all(|c| c.kind == ChoiceKind::Consent));
    assert_eq!(
        c.choices.iter().map(|c| &c.target).collect::<Vec<_>>(),
        [
            &Target::Allow { remember: false },
            &Target::Allow { remember: true }
        ]
    );
    // Nothing reaches the compositor before the answer.
    assert!(rig.comp.log().is_empty());
    rig.choose(c.id, 1);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert_eq!(results.get("devices"), Some(&Value::U32(3)));
    assert_eq!(results.get("clipboard_enabled"), Some(&Value::Bool(false)));
    assert_eq!(results.get("persist_mode"), Some(&Value::U32(2)));
    assert!(results.get("streams").is_none());
    let restore = results.get("restore_data").unwrap();
    assert_eq!(restore.items()[0].as_str(), Some("caelum"));
    let (n, devices) = grant_conn(&rig);
    assert_eq!(devices, 3);

    notify(
        &mut rig,
        &path,
        "NotifyKeyboardKeycode",
        vec![Value::I32(30), Value::U32(1)],
    );
    notify(
        &mut rig,
        &path,
        "NotifyKeyboardKeysym",
        vec![Value::I32(0x61), Value::U32(0)],
    );
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotion",
        vec![Value::F64(1.5), Value::F64(-2.0)],
    );
    notify(
        &mut rig,
        &path,
        "NotifyPointerButton",
        vec![Value::I32(0x110), Value::U32(1)],
    );
    let mut body = vec![
        Value::Path(path.clone()),
        Value::dict_sv(vec![("finish", Value::Bool(true))]),
        Value::F64(0.0),
        Value::F64(0.0),
    ];
    let s = rig.send(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "NotifyPointerAxis",
        std::mem::take(&mut body),
    );
    assert_eq!(rig.reply(s).kind, Kind::Return);
    notify(
        &mut rig,
        &path,
        "NotifyPointerAxisDiscrete",
        vec![Value::U32(0), Value::I32(-1)],
    );
    // Touch was not asked for: answered, not forwarded.
    notify(&mut rig, &path, "NotifyTouchUp", vec![Value::U32(0)]);
    rig.pump_until(|r| on_conn(r, n).len() >= 7);
    assert_eq!(
        on_conn(&rig, n),
        [
            Request::RemoteDesktop { devices: 3 },
            Request::RemoteInput {
                input: RemoteInput::KeyboardKeycode {
                    keycode: 30,
                    pressed: true
                }
            },
            Request::RemoteInput {
                input: RemoteInput::KeyboardKeysym {
                    keysym: 0x61,
                    pressed: false
                }
            },
            Request::RemoteInput {
                input: RemoteInput::PointerMotion { dx: 1.5, dy: -2.0 }
            },
            Request::RemoteInput {
                input: RemoteInput::PointerButton {
                    button: 0x110,
                    pressed: true
                }
            },
            Request::RemoteInput {
                input: RemoteInput::PointerAxis {
                    dx: 0.0,
                    dy: 0.0,
                    finish: true
                }
            },
            Request::RemoteInput {
                input: RemoteInput::PointerAxisDiscrete { axis: 0, steps: -1 }
            },
        ]
    );
    // Closing the session drops the connection: the compositor ends the
    // grant and releases what it held.
    let s = rig.send(&path, SESSION, "Close", vec![]);
    assert_eq!(rig.reply(s).kind, Kind::Return);
    wait_closed(&mut rig, n);
    assert!(rig.portal.sessions().is_empty());
    // Input for a closed session goes nowhere.
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotion",
        vec![Value::F64(1.0), Value::F64(1.0)],
    );
    assert_eq!(on_conn(&rig, n).len(), 7);
}

#[test]
fn restored_session_skips_consent() {
    let mut rig = Rig::new("rd_restore");
    let restore = Value::Struct(vec![
        Value::str("caelum"),
        Value::U32(2),
        Value::variant(Value::dict_sv(vec![
            ("devices", Value::U32(2)),
            ("screens", Value::Bool(false)),
        ])),
    ]);
    let path = session(
        &mut rig,
        "r",
        vec![
            ("types", Value::U32(2)),
            ("persist_mode", Value::U32(2)),
            ("restore_data", restore.clone()),
        ],
    );
    let s = start(&mut rig, &path, "r");
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert!(!rig.ui.iter().any(|u| matches!(u, Ui::Open(_))));
    assert_eq!(results.get("devices"), Some(&Value::U32(2)));
    // Round-1 data (no "clipboard") restored; it comes back with the key.
    let renewed = Value::Struct(vec![
        Value::str("caelum"),
        Value::U32(2),
        Value::variant(Value::dict_sv(vec![
            ("devices", Value::U32(2)),
            ("screens", Value::Bool(false)),
            ("clipboard", Value::Bool(false)),
        ])),
    ]);
    assert_eq!(results.get("restore_data"), Some(&renewed));
    assert_eq!(grant_conn(&rig).1, 2);
}

#[test]
fn restore_data_for_other_devices_asks_again() {
    let mut rig = Rig::new("rd_restore_other");
    let restore = Value::Struct(vec![
        Value::str("caelum"),
        Value::U32(2),
        Value::variant(Value::dict_sv(vec![
            ("devices", Value::U32(2)),
            ("screens", Value::Bool(false)),
        ])),
    ]);
    let path = session(
        &mut rig,
        "o",
        vec![
            ("types", Value::U32(3)),
            ("persist_mode", Value::U32(1)),
            ("restore_data", restore),
        ],
    );
    let s = start(&mut rig, &path, "o");
    let c = rig.chooser();
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    // "Allow this time": no restore data.
    assert!(results.get("restore_data").is_none());
}

#[test]
fn dismissed_consent_cancels() {
    let mut rig = Rig::new("rd_dismiss");
    let path = session(&mut rig, "d", vec![]);
    let s = start(&mut rig, &path, "d");
    let c = rig.chooser();
    // Not persisting: only "Allow this time".
    assert_eq!(c.choices.len(), 1);
    rig.dismiss(c.id);
    assert_eq!(rig.response(s).0, 1);
    assert!(rig.comp.log().is_empty());
    // Input for a session that never started is not forwarded.
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotion",
        vec![Value::F64(1.0), Value::F64(1.0)],
    );
    assert!(rig.comp.log().is_empty());
}

#[test]
fn screens_share_the_session_connection() {
    let mut rig = Rig::new("rd_screens");
    let path = session(&mut rig, "s", vec![("types", Value::U32(2))]);
    let (code, _) = rig.call(
        PORTAL_PATH,
        SCREENCAST,
        "SelectSources",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/s_src")),
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(vec![
                ("types", Value::U32(1)),
                ("cursor_mode", Value::U32(2)),
            ]),
        ],
    );
    assert_eq!(code, 0);
    let s = start(&mut rig, &path, "s");
    let c = rig.chooser();
    assert_eq!(
        c.purpose,
        Purpose::RemoteControl {
            devices: 2,
            screens: true,
            clipboard: false
        }
    );
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let streams = results.get("streams").unwrap().items();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].items()[0], Value::U32(41));
    let props = &streams[0].items()[1];
    // Two screens: the whole layout, as KDE's "workspace" stream.
    assert_eq!(
        props.get("size"),
        Some(&Value::Struct(vec![Value::I32(4480), Value::I32(1440)]))
    );
    assert_eq!(
        props.get("position"),
        Some(&Value::Struct(vec![Value::I32(0), Value::I32(0)]))
    );
    assert_eq!(props.get("source_type"), Some(&Value::U32(1)));
    let (n, _) = grant_conn(&rig);
    let layout = Rect {
        x: 0,
        y: 0,
        w: 4480,
        h: 1440,
    };
    assert_eq!(
        &on_conn(&rig, n)[..2],
        [
            Request::RemoteDesktop { devices: 2 },
            Request::StartScreencast {
                source: CastSource::Area { rect: layout },
                cursor: CursorMode::Embedded
            },
        ]
    );
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotionAbsolute",
        vec![Value::U32(41), Value::F64(3000.0), Value::F64(20.5)],
    );
    rig.pump_until(|r| on_conn(r, n).len() >= 3);
    assert_eq!(
        on_conn(&rig, n)[2],
        Request::RemoteInput {
            input: RemoteInput::PointerMotionAbsolute { x: 3000.0, y: 20.5 }
        }
    );
    // The cast ends (its output went away): so does the session.
    rig.comp.stop(1);
    rig.signal(&path, "Closed");
    wait_closed(&mut rig, n);
    assert!(rig.portal.sessions().is_empty());
}

#[test]
fn multiple_screens_get_a_stream_each() {
    let mut rig = Rig::new("rd_multiple");
    let path = session(&mut rig, "mu", vec![("types", Value::U32(2))]);
    let (code, _) = rig.call(
        PORTAL_PATH,
        SCREENCAST,
        "SelectSources",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/mu_src")),
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(vec![
                ("types", Value::U32(1)),
                ("multiple", Value::Bool(true)),
            ]),
        ],
    );
    assert_eq!(code, 0);
    let s = start(&mut rig, &path, "mu");
    let c = rig.chooser();
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let streams = results.get("streams").unwrap().items();
    let nodes: Vec<&Value> = streams.iter().map(|st| &st.items()[0]).collect();
    assert_eq!(nodes, [&Value::U32(41), &Value::U32(42)]);
    let hdmi = &streams[1].items()[1];
    assert_eq!(
        hdmi.get("position"),
        Some(&Value::Struct(vec![Value::I32(2560), Value::I32(0)]))
    );
    let (n, _) = grant_conn(&rig);
    let output = |name: &str| Request::StartScreencast {
        source: CastSource::Output { name: name.into() },
        cursor: CursorMode::Hidden,
    };
    assert_eq!(
        &on_conn(&rig, n)[..3],
        [
            Request::RemoteDesktop { devices: 2 },
            output("DP-1"),
            output("HDMI-A-1")
        ]
    );
    // A position in the second stream is a position on its output.
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotionAbsolute",
        vec![Value::U32(42), Value::F64(100.0), Value::F64(20.5)],
    );
    rig.pump_until(|r| on_conn(r, n).len() >= 4);
    assert_eq!(
        on_conn(&rig, n)[3],
        Request::RemoteInput {
            input: RemoteInput::PointerMotionAbsolute { x: 2660.0, y: 20.5 }
        }
    );
    // Either cast ending ends the session.
    rig.comp.stop(2);
    wait_closed(&mut rig, n);
    rig.pump_until(|r| r.portal.sessions().is_empty());
}

#[test]
fn screen_cast_and_remote_desktop_do_not_mix() {
    let mut rig = Rig::new("rd_mix");
    let path = session(&mut rig, "m", vec![]);
    // ScreenCast.Start on a remote-desktop session.
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/m_s"));
    assert_eq!(rig.response(s).0, 2);
    // RemoteDesktop.Start on a screen-cast session.
    let cast = rig.session("c", vec![]);
    let s = start(&mut rig, &cast, "c");
    assert_eq!(rig.response(s).0, 2);
    // SelectDevices on a screen-cast session.
    let (code, _) = rig.call(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "SelectDevices",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/c_d")),
            Value::Path(cast.clone()),
            Value::str(APP),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(code, 2);
}

#[test]
fn connect_to_eis_returns_a_socket_for_the_session() {
    let mut rig = Rig::new("rd_eis");
    let path = session(&mut rig, "e", vec![("types", Value::U32(3))]);
    let s = start(&mut rig, &path, "e");
    let c = rig.chooser();
    rig.choose(c.id, 0);
    assert_eq!(rig.response(s).0, 0);
    let (n, _) = grant_conn(&rig);
    let s = rig.send(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "ConnectToEIS",
        vec![
            Value::Path(path.clone()),
            Value::str(APP),
            Value::dict_sv(vec![]),
        ],
    );
    let m = rig.reply(s);
    assert_eq!(m.kind, Kind::Return, "{m:?}");
    // `h`: the fd's index; the fd itself is the portal's connection.
    assert_eq!(m.body, [Value::U32(0)]);
    assert_eq!(rig.comp.eis_connections(), 1);
    assert_eq!(on_conn(&rig, n).last(), Some(&Request::ExpectEis));
    // Input still flows after the synchronous wait.
    notify(
        &mut rig,
        &path,
        "NotifyPointerMotion",
        vec![Value::F64(1.0), Value::F64(0.0)],
    );
    rig.pump_until(|r| on_conn(r, n).len() >= 3);
    // Not for a session that is not started.
    let other = session(&mut rig, "f", vec![]);
    let s = rig.send(
        PORTAL_PATH,
        REMOTE_DESKTOP,
        "ConnectToEIS",
        vec![Value::Path(other), Value::str(APP), Value::dict_sv(vec![])],
    );
    assert_eq!(rig.reply(s).kind, Kind::Error);
    assert_eq!(rig.comp.eis_connections(), 1);
}

/// A service on the private bus answering with `answer`; records the calls.
fn mock_service(
    address: &str,
    names: &[&str],
    answer: impl Fn(&Message) -> Vec<Value> + Send + 'static,
) -> Arc<Mutex<Vec<Message>>> {
    let mut conn = Connection::open(address).unwrap();
    for name in names {
        request_name(&mut conn, name);
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    // Ends with the bus, when the test's daemon goes.
    std::thread::spawn(move || {
        while let Ok(m) = conn.recv(Duration::from_secs(30)) {
            let Some(m) = m else { return };
            if m.kind == Kind::Call {
                let r = Message::reply_to(&m, answer(&m));
                let _ = conn.send(&r);
                seen.lock().unwrap().push(m);
            }
        }
    });
    calls
}

#[test]
fn authorized_app_skips_consent_and_is_told() {
    let mut rig = Rig::new("rd_authorized");
    let calls = mock_service(
        &rig.bus.address,
        &[
            "org.freedesktop.impl.portal.PermissionStore",
            "org.freedesktop.Notifications",
        ],
        |m| match m.member.as_deref() {
            Some("Lookup") => vec![
                Value::Dict(
                    "s".into(),
                    "as".into(),
                    vec![(
                        Value::str(APP),
                        Value::Array("s".into(), vec![Value::str("yes")]),
                    )],
                ),
                Value::variant(Value::Byte(0)),
            ],
            _ => vec![Value::U32(1)],
        },
    );
    let path = session(&mut rig, "y", vec![("types", Value::U32(1))]);
    let s = start(&mut rig, &path, "y");
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert!(!rig.ui.iter().any(|u| matches!(u, Ui::Open(_))));
    assert_eq!(results.get("devices"), Some(&Value::U32(1)));
    rig.pump_until(|_| calls.lock().unwrap().len() >= 2);
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls[0].body,
        [Value::str("kde-authorized"), Value::str("remote-desktop")]
    );
    assert_eq!(calls[1].member.as_deref(), Some("Notify"));
    assert_eq!(calls[1].body[3].as_str(), Some("Remote control started"));
    assert!(calls[1].body[4].as_str().unwrap().contains(APP));
}

#[test]
fn another_app_in_the_store_is_not_authorized() {
    let mut rig = Rig::new("rd_not_authorized");
    mock_service(
        &rig.bus.address,
        &["org.freedesktop.impl.portal.PermissionStore"],
        |_| {
            vec![
                Value::Dict(
                    "s".into(),
                    "as".into(),
                    vec![(
                        Value::str("org.other.App"),
                        Value::Array("s".into(), vec![Value::str("yes")]),
                    )],
                ),
                Value::variant(Value::Byte(0)),
            ]
        },
    );
    let path = session(&mut rig, "n", vec![]);
    start(&mut rig, &path, "n");
    let c = rig.chooser();
    assert!(matches!(c.purpose, Purpose::RemoteControl { .. }));
}
