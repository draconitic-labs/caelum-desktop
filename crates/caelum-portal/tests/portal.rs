//! The portal backend against a mock xdg-desktop-portal (on a private bus)
//! and a mock compositor (on a scratch socket).

mod common;

use caelum_ipc::{CastSource, CursorMode, Rect, Request, ScreenshotRegion};
use caelum_portal::files::file_uri;
use caelum_portal::portal::{
    ChoiceKind, PORTAL_PATH, Purpose, REQUEST, SCREENCAST, SCREENSHOT, SESSION, SETTLE, Saved, Ui,
};
use common::{Logged, Rig, request_name};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Kind, Message, Value};

fn screenshot(rig: &mut Rig, name: &str, options: Vec<(&str, Value)>) -> u32 {
    rig.send(
        PORTAL_PATH,
        SCREENSHOT,
        "Screenshot",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/{name}")),
            Value::str("org.example.App"),
            Value::str(""),
            Value::dict_sv(options),
        ],
    )
}

/// The file a screenshot answer points at, checked to exist in the pictures directory.
fn shot_file(rig: &Rig, results: &Value) -> PathBuf {
    let uri = results.get("uri").and_then(Value::as_str).expect("a uri");
    let path = PathBuf::from(percent_decode(uri.strip_prefix("file://").unwrap()));
    assert_eq!(file_uri(&path), uri);
    assert_eq!(path.parent(), Some(rig.pictures.as_path()));
    assert!(path.exists());
    path
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn pair(v: &Value) -> (i32, i32) {
    match v.items() {
        [Value::I32(a), Value::I32(b)] => (*a, *b),
        _ => panic!("not (ii): {v:?}"),
    }
}

#[test]
fn properties_and_who_may_call() {
    let mut rig = Rig::new("properties");
    let get_all = |rig: &mut Rig, iface: &str| {
        let s = rig.send(
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            vec![Value::str(iface)],
        );
        rig.reply(s).body[0].clone()
    };
    let shot = get_all(&mut rig, SCREENSHOT);
    assert_eq!(
        shot.get("AvailableTargets").and_then(Value::as_u32),
        Some(15)
    );
    assert_eq!(shot.get("version").and_then(Value::as_u32), Some(3));
    let cast = get_all(&mut rig, SCREENCAST);
    assert_eq!(
        cast.get("AvailableSourceTypes").and_then(Value::as_u32),
        Some(3)
    );
    assert_eq!(
        cast.get("AvailableCursorModes").and_then(Value::as_u32),
        Some(7)
    );
    assert_eq!(cast.get("version").and_then(Value::as_u32), Some(6));

    // Anyone else is refused, and the compositor never hears of it.
    let mut stranger = Connection::open(&rig.bus.address).unwrap();
    let m = Message::call(
        caelum_portal::portal::BUS_NAME,
        PORTAL_PATH,
        SCREENSHOT,
        "Screenshot",
        vec![
            Value::Path("/x".into()),
            Value::str(""),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    let serial = stranger.send(&m).unwrap();
    let mut answer = None;
    rig.pump_until(|_| {
        answer = stranger
            .recv(Duration::from_millis(1))
            .unwrap()
            .filter(|m| m.reply_serial == Some(serial));
        answer.is_some()
    });
    let answer = answer.unwrap();
    assert_eq!(answer.kind, Kind::Error);
    assert_eq!(
        answer.error_name.as_deref(),
        Some("org.freedesktop.DBus.Error.AccessDenied")
    );
    assert!(rig.comp.log().is_empty());
}

#[test]
fn screenshot_of_the_screen_and_the_active_window() {
    let mut rig = Rig::new("screen");
    let s = screenshot(&mut rig, "a", vec![]);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let first = shot_file(&rig, &results);
    let s = screenshot(&mut rig, "b", vec![("target", Value::U32(8))]);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let second = shot_file(&rig, &results);
    assert_ne!(first, second);
    let reqs = rig.comp.requests();
    assert_eq!(
        reqs,
        [
            Request::Screenshot {
                region: ScreenshotRegion::Screen,
                path: first.to_string_lossy().into()
            },
            Request::Screenshot {
                region: ScreenshotRegion::Window,
                path: second.to_string_lossy().into()
            },
        ]
    );
}

#[test]
fn screenshot_of_an_area() {
    let mut rig = Rig::new("area");
    let s = screenshot(&mut rig, "a", vec![("target", Value::U32(4))]);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let path = shot_file(&rig, &results);
    let rect = Rect {
        x: 100,
        y: 50,
        w: 300,
        h: 200,
    };
    assert_eq!(
        rig.comp.requests(),
        [
            Request::PickArea,
            Request::ScreenshotSource {
                source: CastSource::Area { rect },
                path: path.to_string_lossy().into()
            }
        ]
    );
    // The user presses Escape on the picker.
    rig.comp.set_area(None);
    let s = screenshot(&mut rig, "b", vec![("target", Value::U32(4))]);
    assert_eq!(rig.response(s).0, 1);
}

#[test]
fn interactive_screenshot_waits_for_the_chooser_to_go() {
    let mut rig = Rig::new("interactive");
    let s = screenshot(&mut rig, "a", vec![("interactive", Value::Bool(true))]);
    let c = rig.chooser();
    assert_eq!(c.purpose, Purpose::Screenshot);
    assert_eq!(c.app_id, "org.example.App");
    let kinds: Vec<ChoiceKind> = c.choices.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [
            ChoiceKind::Output,
            ChoiceKind::Output,
            ChoiceKind::Area,
            ChoiceKind::Window,
            ChoiceKind::Window
        ]
    );
    let labels: Vec<&str> = c.choices.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels[0],
        "DP-1 \u{2014} Make Model DP-1 (2560\u{00D7}1440)"
    );
    assert_eq!(
        labels[4], "~ \u{2014} foot",
        "its own chooser is not offered: {labels:?}"
    );
    let t0 = Instant::now();
    rig.choose(c.id, 4);
    assert!(
        rig.ui
            .iter()
            .any(|u| matches!(u, Ui::Close(id) if *id == c.id))
    );
    let (code, results) = rig.response(s);
    assert!(
        t0.elapsed() >= SETTLE,
        "the screenshot waited for the chooser to leave"
    );
    assert_eq!(code, 0);
    let path = shot_file(&rig, &results);
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::ScreenshotSource {
            source: CastSource::Window { id: 9 },
            path: path.to_string_lossy().into()
        })
    );

    // Dismissed: cancelled, and nothing is taken.
    let before = rig.comp.requests().len();
    let s = screenshot(&mut rig, "b", vec![("target", Value::U32(2))]);
    let c = rig.chooser();
    assert!(c.choices.iter().all(|c| c.kind == ChoiceKind::Window));
    rig.dismiss(c.id);
    assert_eq!(rig.response(s).0, 1);
    assert_eq!(rig.comp.requests().len(), before + 1, "only the listing");
}

#[test]
fn concurrent_choosers() {
    let mut rig = Rig::new("concurrent");
    let a = screenshot(&mut rig, "a", vec![("interactive", Value::Bool(true))]);
    let ca = rig.chooser();
    let b = screenshot(&mut rig, "b", vec![("interactive", Value::Bool(true))]);
    let cb = rig.chooser();
    assert_ne!(ca.id, cb.id);
    rig.choose(cb.id, 0);
    rig.choose(ca.id, 1);
    let (_, rb) = rig.response(b);
    let (_, ra) = rig.response(a);
    let (pa, pb) = (shot_file(&rig, &ra), shot_file(&rig, &rb));
    assert_ne!(pa, pb, "two screenshots in one second get two names");
    let shots: Vec<CastSource> = rig
        .comp
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            Request::ScreenshotSource { source, .. } => Some(source),
            _ => None,
        })
        .collect();
    assert!(shots.contains(&CastSource::Output {
        name: "DP-1".into()
    }));
    assert!(shots.contains(&CastSource::Output {
        name: "HDMI-A-1".into()
    }));
}

#[test]
fn pick_color() {
    let mut rig = Rig::new("color");
    let (code, results) = rig.call(
        PORTAL_PATH,
        SCREENSHOT,
        "PickColor",
        vec![
            Value::Path(format!("{PORTAL_PATH}/request/test/c")),
            Value::str(""),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(code, 0);
    let color: Vec<f64> = results
        .get("color")
        .unwrap()
        .items()
        .iter()
        .map(|v| if let Value::F64(x) = v { *x } else { panic!() })
        .collect();
    assert_eq!(color, [0.25, 0.5, 1.0]);
}

#[test]
fn screencast_of_a_monitor_restores_and_stops_with_the_session() {
    let mut rig = Rig::new("monitor");
    let path = rig.session(
        "s1",
        vec![
            ("types", Value::U32(1)),
            ("cursor_mode", Value::U32(4)),
            ("persist_mode", Value::U32(2)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/s1_start"));
    let c = rig.chooser();
    assert_eq!(c.purpose, Purpose::Screencast);
    let kinds: Vec<ChoiceKind> = c.choices.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [ChoiceKind::Output, ChoiceKind::Output, ChoiceKind::Area],
        "monitors only"
    );
    rig.choose(c.id, 1);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let streams = results.get("streams").unwrap().items().to_vec();
    assert_eq!(streams.len(), 1);
    let [Value::U32(node), props] = streams[0].items() else {
        panic!("{streams:?}")
    };
    assert_eq!(*node, 41);
    assert_eq!(pair(props.get("size").unwrap()), (1920, 1080));
    assert_eq!(pair(props.get("position").unwrap()), (2560, 0));
    assert_eq!(props.get("source_type").and_then(Value::as_u32), Some(1));
    assert!(matches!(
        props.get("pipewire-serial"),
        Some(Value::U64(1001))
    ));
    assert_eq!(results.get("persist_mode").and_then(Value::as_u32), Some(2));
    let restore = results.get("restore_data").unwrap().clone();
    assert_eq!(
        Saved::from_value(&restore),
        Some(Saved::Output("HDMI-A-1".into()))
    );
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::StartScreencast {
            source: CastSource::Output {
                name: "HDMI-A-1".into()
            },
            cursor: CursorMode::Metadata
        })
    );

    // The frontend closes the session: the cast's connection closes, which stops it.
    let conn = rig.comp.cast_conn(1);
    let s = rig.send(&path, SESSION, "Close", vec![]);
    assert_eq!(rig.reply(s).kind, Kind::Return);
    rig.pump_until(|r| r.comp.log().contains(&Logged::Closed(conn)));
    assert!(rig.portal.sessions().is_empty());

    // Next time the saved choice is used without asking.
    let path = rig.session(
        "s2",
        vec![
            ("types", Value::U32(1)),
            ("persist_mode", Value::U32(2)),
            ("restore_data", Value::variant(restore.clone())),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/s2_start"));
    assert_eq!(rig.response(s).0, 0);
    assert!(
        !rig.ui.iter().any(|u| matches!(u, Ui::Open(_))),
        "no chooser"
    );
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::StartScreencast {
            source: CastSource::Output {
                name: "HDMI-A-1".into()
            },
            cursor: CursorMode::Hidden
        })
    );

    // Data from another backend is not ours: the user is asked.
    let foreign = Value::Struct(vec![
        Value::str("KDE"),
        Value::U32(1),
        Value::variant(Value::dict_sv(vec![])),
    ]);
    let path = rig.session(
        "s3",
        vec![
            ("types", Value::U32(1)),
            ("persist_mode", Value::U32(2)),
            ("restore_data", Value::variant(foreign)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/s3_start"));
    let c = rig.chooser();
    rig.choose(c.id, 0);
    assert_eq!(rig.response(s).0, 0);
}

#[test]
fn multiple_offers_all_screens_one_stream_each() {
    let mut rig = Rig::new("all_screens");
    let path = rig.session(
        "m1",
        vec![
            ("types", Value::U32(1)),
            ("multiple", Value::Bool(true)),
            ("persist_mode", Value::U32(2)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/m1_start"));
    let c = rig.chooser();
    let labels: Vec<&str> = c.choices.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels.len(), 4, "{labels:?}");
    assert_eq!(labels[2], "All screens");
    rig.choose(c.id, 2);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let streams = results.get("streams").unwrap().items().to_vec();
    // (node, size, position) of each stream.
    type Stream = (u32, (i32, i32), (i32, i32));
    let got: Vec<Stream> = streams
        .iter()
        .map(|st| {
            let [Value::U32(node), props] = st.items() else {
                panic!("{st:?}")
            };
            (
                *node,
                pair(props.get("size").unwrap()),
                pair(props.get("position").unwrap()),
            )
        })
        .collect();
    assert_eq!(
        got,
        [(41, (2560, 1440), (0, 0)), (42, (1920, 1080), (2560, 0))]
    );
    let restore = results.get("restore_data").unwrap().clone();
    let both = vec!["DP-1".to_owned(), "HDMI-A-1".to_owned()];
    assert_eq!(Saved::from_value(&restore), Some(Saved::Outputs(both)));
    // Both casts run on one connection; the compositor ending one ends the session.
    assert_eq!(rig.comp.cast_conn(1), rig.comp.cast_conn(2));
    rig.comp.stop(2);
    rig.pump_until(|r| r.portal.sessions().is_empty());

    // Restored without asking while both screens are there.
    let path = rig.session(
        "m2",
        vec![
            ("types", Value::U32(1)),
            ("multiple", Value::Bool(true)),
            ("persist_mode", Value::U32(2)),
            ("restore_data", Value::variant(restore)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/m2_start"));
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert_eq!(results.get("streams").unwrap().items().len(), 2);
    assert!(
        !rig.ui.iter().any(|u| matches!(u, Ui::Open(_))),
        "no chooser"
    );

    // A screen that is gone: asked again.
    let gone = Saved::Outputs(vec!["DP-1".into(), "DP-9".into()]).to_value();
    let path = rig.session(
        "m3",
        vec![
            ("types", Value::U32(1)),
            ("multiple", Value::Bool(true)),
            ("persist_mode", Value::U32(2)),
            ("restore_data", Value::variant(gone)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/m3_start"));
    let c = rig.chooser();
    rig.choose(c.id, 0);
    assert_eq!(rig.response(s).0, 0);

    // Without `multiple`, no "All screens".
    let path = rig.session("m4", vec![("types", Value::U32(1))]);
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/m4_start"));
    let c = rig.chooser();
    assert!(c.choices.iter().all(|c| c.label != "All screens"));
    rig.dismiss(c.id);
    assert_eq!(rig.response(s).0, 1);
}

#[test]
fn screencast_of_a_window_ends_when_the_compositor_stops_it() {
    let mut rig = Rig::new("window");
    let path = rig.session(
        "w",
        vec![
            ("types", Value::U32(2)),
            ("cursor_mode", Value::U32(2)),
            ("persist_mode", Value::U32(1)),
        ],
    );
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/w_start"));
    let c = rig.chooser();
    assert!(c.choices.iter().all(|c| c.kind == ChoiceKind::Window));
    assert_eq!(c.choices.len(), 2);
    rig.choose(c.id, 0);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    let streams = results.get("streams").unwrap().items().to_vec();
    let [Value::U32(_), props] = streams[0].items() else {
        panic!()
    };
    assert_eq!(props.get("source_type").and_then(Value::as_u32), Some(2));
    assert!(props.get("position").is_none(), "windows have no position");
    assert_eq!(
        Saved::from_value(results.get("restore_data").unwrap()),
        Some(Saved::Window("org.mozilla.firefox".into())),
        "windows are saved by app id"
    );
    assert_eq!(
        rig.comp.requests().last(),
        Some(&Request::StartScreencast {
            source: CastSource::Window { id: 7 },
            cursor: CursorMode::Embedded
        })
    );
    // The window closes: the compositor ends the cast, the portal ends the session.
    rig.comp.stop(1);
    let closed = rig.signal(&path, "Closed");
    assert_eq!(closed.interface.as_deref(), Some(SESSION));
    assert!(rig.portal.sessions().is_empty());
}

#[test]
fn screencast_of_an_area() {
    let mut rig = Rig::new("castarea");
    let path = rig.session("a", vec![]);
    let s = rig.start(&path, &format!("{PORTAL_PATH}/request/test/a_start"));
    let c = rig.chooser();
    let area = c
        .choices
        .iter()
        .position(|c| c.kind == ChoiceKind::Area)
        .unwrap();
    rig.choose(c.id, area);
    let (code, results) = rig.response(s);
    assert_eq!(code, 0);
    assert!(
        results.get("restore_data").is_none(),
        "not asked to persist"
    );
    let rect = Rect {
        x: 100,
        y: 50,
        w: 300,
        h: 200,
    };
    let reqs = rig.comp.requests();
    assert_eq!(
        reqs[reqs.len() - 2..],
        [
            Request::PickArea,
            Request::StartScreencast {
                source: CastSource::Area { rect },
                cursor: CursorMode::Hidden
            }
        ]
    );
}

#[test]
fn request_close_ends_the_chooser() {
    let mut rig = Rig::new("reqclose");
    let path = rig.session("r", vec![]);
    let handle = format!("{PORTAL_PATH}/request/test/r_start");
    let s = rig.start(&path, &handle);
    let c = rig.chooser();
    let close = rig.send(&handle, REQUEST, "Close", vec![]);
    assert_eq!(rig.reply(close).kind, Kind::Return);
    assert!(
        rig.ui
            .iter()
            .any(|u| matches!(u, Ui::Close(id) if *id == c.id))
    );
    assert_eq!(rig.response(s).0, 2);
    assert!(rig.portal.open_requests().is_empty());
}

#[test]
fn unadvertised_cursor_mode_closes_the_session() {
    let mut rig = Rig::new("cursor");
    let path = format!("{PORTAL_PATH}/session/test/bad");
    let (code, _) = rig.call(
        PORTAL_PATH,
        SCREENCAST,
        "CreateSession",
        vec![
            Value::Path("/r/1".into()),
            Value::Path(path.clone()),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(code, 0);
    let s = rig.send(
        PORTAL_PATH,
        SCREENCAST,
        "SelectSources",
        vec![
            Value::Path("/r/2".into()),
            Value::Path(path.clone()),
            Value::str(""),
            Value::dict_sv(vec![("cursor_mode", Value::U32(3))]),
        ],
    );
    assert_eq!(rig.response(s).0, 2);
    rig.signal(&path, "Closed");
    assert!(rig.portal.sessions().is_empty());
}

#[test]
fn without_a_compositor_requests_end() {
    let mut rig = Rig::new("nocomp");
    // The compositor is gone: its socket with it.
    std::fs::remove_file(&rig.comp.socket).unwrap();
    let s = screenshot(&mut rig, "a", vec![]);
    assert_eq!(rig.response(s).0, 2);
}

#[test]
fn a_restarted_frontend_voids_what_the_old_one_asked() {
    let mut rig = Rig::new("restart");
    let _s = screenshot(&mut rig, "a", vec![("interactive", Value::Bool(true))]);
    let c = rig.chooser();
    // The frontend goes away and another takes the name.
    let mut fresh = Connection::open(&rig.bus.address).unwrap();
    let old = std::mem::replace(&mut rig.fe, Connection::open(&rig.bus.address).unwrap());
    drop(old);
    rig.pump_until(|r| {
        r.ui.iter()
            .any(|u| matches!(u, Ui::Close(id) if *id == c.id))
    });
    assert!(rig.portal.open_requests().is_empty());
    request_name(&mut fresh, caelum_portal::portal::FRONTEND);
    rig.fe = fresh;
    let s = screenshot(&mut rig, "b", vec![]);
    assert_eq!(rig.response(s).0, 0, "the new frontend is served");
}
