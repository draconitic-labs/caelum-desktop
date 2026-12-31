//! A mock compositor on a scratch socket and a mock xdg-desktop-portal on a
//! private bus, around a real [`Portal`]. Nothing reaches the session bus,
//! the real portals or the running compositor.
#![allow(dead_code)] // Each test binary uses part of it.

use caelum_ipc::{
    CastSource, Event, LineBuffer, Mode, OutputInfo, Rect, Request, WindowInfo, encode,
};
use caelum_portal::portal::{FRONTEND, PORTAL_PATH, Portal, Ui};
use caelum_sysui::pump;
use caelum_sysui::testbus::PrivateBus;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Kind, Message, Value};

/// A directory of this test's own.
pub fn scratch(test: &str) -> PathBuf {
    let mut base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    // Sockets go in it: a deep target directory would not fit sun_path.
    if base.as_os_str().len() > 48
        && let Some(home) = std::env::var_os("HOME")
    {
        base = PathBuf::from(home).join(".cache/caelum-test");
    }
    let dir = base
        .join(format!("caelum-portal-{}", env!("CARGO_CRATE_NAME")))
        .join(test);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// What the mock compositor saw: requests by connection number, and closes.
#[derive(Clone, Debug, PartialEq)]
pub enum Logged {
    Request(usize, Request),
    Closed(usize),
}

#[derive(Default)]
struct CompState {
    log: Vec<Logged>,
    /// Write ends by connection number.
    conns: Vec<Option<UnixStream>>,
    /// Stream id to connection number.
    casts: Vec<(u64, usize)>,
    /// What PickArea answers.
    area: Option<Rect>,
    /// Where ExpectEis points, and the connections made to it.
    eis: PathBuf,
    eis_conns: Vec<UnixStream>,
}

pub fn output(name: &str, x: i32, w: u32, h: u32, enabled: bool) -> OutputInfo {
    OutputInfo {
        name: name.into(),
        make: "Make".into(),
        model: format!("Model {name}"),
        enabled,
        logical: Rect {
            x,
            y: 0,
            w: w as i32,
            h: h as i32,
        },
        work_area: Rect {
            x,
            y: 0,
            w: w as i32,
            h: h as i32,
        },
        mode: Mode {
            width: w,
            height: h,
            refresh_mhz: 60000,
            preferred: true,
        },
        modes: vec![],
        scale: 1.0,
        vrr_capable: false,
        vrr: Default::default(),
        priority: 0,
    }
}

pub fn window(id: u64, app_id: &str, title: &str) -> WindowInfo {
    WindowInfo {
        id,
        app_id: app_id.into(),
        title: title.into(),
        geometry: Rect {
            x: 10,
            y: 10,
            w: 800,
            h: 600,
        },
        ..Default::default()
    }
}

/// Two enabled outputs and a disabled one; Firefox, a terminal, and one of
/// the portal's own choosers.
pub fn snapshot() -> Event {
    Event::Snapshot {
        version: caelum_ipc::PROTOCOL_VERSION,
        windows: vec![
            window(7, "org.mozilla.firefox", "Mozilla Firefox"),
            window(9, "foot", "~"),
            window(11, "caelum-portal", "Screen Sharing"),
        ],
        desktops: vec![],
        current_desktop: 0,
        active_window: Some(7),
        outputs: vec![
            output("DP-1", 0, 2560, 1440, true),
            output("HDMI-A-1", 2560, 1920, 1080, true),
            output("DP-2", 0, 1024, 768, false),
        ],
        show_desktop: false,
        locked: false,
    }
}

/// A compositor that answers the portal's requests the way caelum-comp is
/// meant to.
pub struct MockComp {
    pub socket: PathBuf,
    _socket_dir: tempfile::TempDir,
    state: Arc<Mutex<CompState>>,
}

impl MockComp {
    pub fn start() -> MockComp {
        // A long Cargo target path can exceed the Unix socket path limit, so
        // both sockets live in a short private directory the mock owns.
        let socket_dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let socket = socket_dir.path().join("comp.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let eis = socket_dir.path().join("comp.eis");
        let eis_listener = UnixListener::bind(&eis).unwrap();
        let state = Arc::new(Mutex::new(CompState {
            area: Some(Rect {
                x: 100,
                y: 50,
                w: 300,
                h: 200,
            }),
            eis,
            ..Default::default()
        }));
        let st = state.clone();
        // Like the listener below: lives as long as the test process.
        std::thread::spawn(move || {
            for conn in eis_listener.incoming() {
                let Ok(conn) = conn else { return };
                st.lock().unwrap().eis_conns.push(conn);
            }
        });
        let st = state.clone();
        // Lives as long as the test process; it only ever blocks in accept.
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                let st = st.clone();
                let n = {
                    let mut s = st.lock().unwrap();
                    s.conns.push(conn.try_clone().ok());
                    s.conns.len() - 1
                };
                std::thread::spawn(move || serve(n, conn, st));
            }
        });
        MockComp {
            socket,
            _socket_dir: socket_dir,
            state,
        }
    }

    pub fn log(&self) -> Vec<Logged> {
        self.state.lock().unwrap().log.clone()
    }

    pub fn requests(&self) -> Vec<Request> {
        self.log()
            .into_iter()
            .filter_map(|l| match l {
                Logged::Request(_, r) => Some(r),
                Logged::Closed(_) => None,
            })
            .collect()
    }

    /// How many connections reached the EIS socket.
    pub fn eis_connections(&self) -> usize {
        self.state.lock().unwrap().eis_conns.len()
    }

    pub fn set_area(&self, area: Option<Rect>) {
        self.state.lock().unwrap().area = area;
    }

    /// The compositor ends cast `stream` (its output went away).
    pub fn stop(&self, stream: u64) {
        let mut s = self.state.lock().unwrap();
        let n = s.casts.iter().find(|c| c.0 == stream).unwrap().1;
        s.conns[n]
            .as_mut()
            .unwrap()
            .write_all(&encode(&Event::ScreencastStopped { stream }))
            .unwrap();
    }

    /// The connection cast `stream` runs on.
    pub fn cast_conn(&self, stream: u64) -> usize {
        self.state
            .lock()
            .unwrap()
            .casts
            .iter()
            .find(|c| c.0 == stream)
            .unwrap()
            .1
    }
}

fn serve(n: usize, mut conn: UnixStream, st: Arc<Mutex<CompState>>) {
    let mut lines = LineBuffer::default();
    let mut buf = [0u8; 4096];
    loop {
        let got = match conn.read(&mut buf) {
            Ok(0) | Err(_) => {
                st.lock().unwrap().log.push(Logged::Closed(n));
                return;
            }
            Ok(got) => got,
        };
        lines.push(&buf[..got]);
        while let Some(Ok(req)) = lines.pop::<Request>() {
            let mut s = st.lock().unwrap();
            s.log.push(Logged::Request(n, req.clone()));
            let reply = match req {
                Request::Subscribe { .. } => snapshot(),
                Request::Screenshot { path, .. } | Request::ScreenshotSource { path, .. } => {
                    std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
                    Event::Reply {
                        ok: true,
                        message: Some(path),
                    }
                }
                Request::PickArea => Event::AreaPicked { rect: s.area },
                Request::PickColor => Event::ColorPicked {
                    color: Some([0.25, 0.5, 1.0]),
                },
                Request::StartScreencast { source, .. } => {
                    // As caelum-comp: the request's reply, then the cast.
                    let ok = encode(&Event::Reply {
                        ok: true,
                        message: None,
                    });
                    if conn.write_all(&ok).is_err() {
                        return;
                    }
                    let stream = s.casts.len() as u64 + 1;
                    s.casts.push((stream, n));
                    let logical = match source {
                        CastSource::Output { name } if name == "HDMI-A-1" => Rect {
                            x: 2560,
                            y: 0,
                            w: 1920,
                            h: 1080,
                        },
                        CastSource::Output { .. } => Rect {
                            x: 0,
                            y: 0,
                            w: 2560,
                            h: 1440,
                        },
                        CastSource::Window { .. } => Rect {
                            x: 0,
                            y: 0,
                            w: 800,
                            h: 600,
                        },
                        CastSource::Area { rect } => rect,
                    };
                    Event::ScreencastStarted {
                        stream,
                        node_id: 40 + stream as u32,
                        serial: Some(1000 + stream),
                        logical,
                    }
                }
                Request::RemoteDesktop { .. } | Request::RemoteInput { .. } => Event::Reply {
                    ok: true,
                    message: None,
                },
                Request::ExpectEis => Event::Reply {
                    ok: true,
                    message: Some(s.eis.to_string_lossy().into_owned()),
                },
                _ => Event::Reply {
                    ok: false,
                    message: Some("not implemented".into()),
                },
            };
            drop(s);
            if conn.write_all(&encode(&reply)).is_err() {
                return;
            }
        }
    }
}

/// The portal between a mock frontend and a mock compositor.
pub struct Rig {
    pub portal: Portal,
    /// The mock xdg-desktop-portal: owns [`FRONTEND`].
    pub fe: Connection,
    pub comp: MockComp,
    pub pictures: PathBuf,
    pub dir: PathBuf,
    /// What the portal asked of the UI, not yet taken.
    pub ui: Vec<Ui>,
    inbox: Vec<Message>,
    pub bus: PrivateBus,
}

impl Rig {
    pub fn new(test: &str) -> Rig {
        let dir = scratch(test);
        let bus = PrivateBus::start(&dir).unwrap();
        // As GDBus does: ConnectToEIS answers with a file descriptor.
        let mut fe = Connection::open_with_fds(&bus.address).unwrap();
        request_name(&mut fe, FRONTEND);
        fe.add_match("type='signal',interface='org.freedesktop.impl.portal.Session'")
            .unwrap();
        let comp = MockComp::start();
        let pictures = dir.join("Pictures");
        let mut portal = Portal::new(
            Connection::open_with_fds(&bus.address).unwrap(),
            comp.socket.clone(),
            pictures.clone(),
        )
        .unwrap();
        assert!(portal.claim().unwrap());
        Rig {
            portal,
            fe,
            comp,
            pictures,
            dir,
            ui: Vec::new(),
            inbox: Vec::new(),
            bus,
        }
    }

    /// One turn of the portal, then whatever reached the frontend.
    pub fn pump(&mut self) {
        let out = pump::step(&mut self.portal, Duration::from_millis(5)).unwrap();
        self.ui.extend(out);
        while let Some(m) = self.fe.recv(Duration::from_millis(1)).unwrap() {
            self.inbox.push(m);
        }
    }

    pub fn pump_until(&mut self, mut done: impl FnMut(&mut Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out; compositor saw {:?}",
                self.comp.log()
            );
            self.pump();
        }
    }

    /// Calls `member` on the portal as the frontend; returns the serial.
    pub fn send(&mut self, path: &str, iface: &str, member: &str, body: Vec<Value>) -> u32 {
        let m = Message::call(caelum_portal::portal::BUS_NAME, path, iface, member, body);
        self.fe.send(&m).unwrap()
    }

    /// The reply to call `serial`.
    pub fn reply(&mut self, serial: u32) -> Message {
        let mut found = None;
        self.pump_until(|r| {
            if let Some(i) = r.inbox.iter().position(|m| m.reply_serial == Some(serial)) {
                found = Some(r.inbox.remove(i));
            }
            found.is_some()
        });
        found.unwrap()
    }

    /// The `(response, results)` answer to call `serial`.
    pub fn response(&mut self, serial: u32) -> (u32, Value) {
        let m = self.reply(serial);
        assert_eq!(m.kind, Kind::Return, "{m:?}");
        (m.body[0].as_u32().unwrap(), m.body[1].clone())
    }

    pub fn call(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<Value>,
    ) -> (u32, Value) {
        let s = self.send(path, iface, member, body);
        self.response(s)
    }

    /// The next chooser the portal opens.
    pub fn chooser(&mut self) -> caelum_portal::portal::Chooser {
        let mut found = None;
        self.pump_until(|r| {
            if let Some(i) = r.ui.iter().position(|u| matches!(u, Ui::Open(_)))
                && let Ui::Open(c) = r.ui.remove(i)
            {
                found = Some(c);
            }
            found.is_some()
        });
        found.unwrap()
    }

    /// The next signal `member` on `path`.
    pub fn signal(&mut self, path: &str, member: &str) -> Message {
        let mut found = None;
        self.pump_until(|r| {
            if let Some(i) = r.inbox.iter().position(|m| {
                m.kind == Kind::Signal
                    && m.path.as_deref() == Some(path)
                    && m.member.as_deref() == Some(member)
            }) {
                found = Some(r.inbox.remove(i));
            }
            found.is_some()
        });
        found.unwrap()
    }

    pub fn choose(&mut self, id: u64, index: usize) {
        let mut out = Vec::new();
        self.portal.choose(id, index, &mut out);
        self.ui.extend(out);
    }

    pub fn dismiss(&mut self, id: u64) {
        let mut out = Vec::new();
        self.portal.dismiss(id, &mut out);
        self.ui.extend(out);
    }

    /// A screen cast session: CreateSession then SelectSources with `options`.
    pub fn session(&mut self, name: &str, options: Vec<(&str, Value)>) -> String {
        let path = format!("{PORTAL_PATH}/session/test/{name}");
        let handle = format!("{PORTAL_PATH}/request/test/{name}_c");
        let (code, results) = self.call(
            PORTAL_PATH,
            caelum_portal::portal::SCREENCAST,
            "CreateSession",
            vec![
                Value::Path(handle),
                Value::Path(path.clone()),
                Value::str("org.example.App"),
                Value::dict_sv(vec![]),
            ],
        );
        assert_eq!(code, 0);
        assert_eq!(
            results.get("session_id").and_then(Value::as_str),
            Some(path.as_str())
        );
        let handle = format!("{PORTAL_PATH}/request/test/{name}_s");
        let (code, _) = self.call(
            PORTAL_PATH,
            caelum_portal::portal::SCREENCAST,
            "SelectSources",
            vec![
                Value::Path(handle),
                Value::Path(path.clone()),
                Value::str("org.example.App"),
                Value::dict_sv(options),
            ],
        );
        assert_eq!(code, 0);
        path
    }

    /// Sends Start for session `path`; returns the call's serial.
    pub fn start(&mut self, path: &str, handle: &str) -> u32 {
        self.send(
            PORTAL_PATH,
            caelum_portal::portal::SCREENCAST,
            "Start",
            vec![
                Value::Path(handle.into()),
                Value::Path(path.into()),
                Value::str("org.example.App"),
                Value::str(""),
                Value::dict_sv(vec![]),
            ],
        )
    }
}

pub fn request_name(conn: &mut Connection, name: &str) {
    let r = conn
        .call(
            caelum_sysui::bus::bus_call("RequestName", vec![Value::str(name), Value::U32(4)]),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(r.body[0].as_u32(), Some(1), "own {name}");
}
