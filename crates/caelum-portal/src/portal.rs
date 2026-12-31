//! The backend's core: the objects xdg-desktop-portal calls, the compositor
//! connections that serve them, and the choices it hands to the dialogs.
//!
//! One thread, and nothing blocks on the compositor: every request gets its
//! own non-blocking IPC connection, polled together with the bus. A screen
//! cast's connection then passes to its session, because the compositor ties
//! a cast to the connection that started it: closing the session, or this
//! process dying, stops the cast.

use crate::files;
use caelum_ipc::{
    CastSource, CursorMode, Event, LineBuffer, OutputInfo, PROTOCOL_VERSION, Rect, Request,
    ScreenshotRegion, WindowInfo, encode,
};
use caelum_sysui::bus;
use caelum_sysui::pump::{POLLIN, Service, readable};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Kind, Message, Value};
use wisp::ext::PollFd;

pub mod clipboard;
pub mod inhibit;
pub mod remote;

pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.caelum";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
/// xdg-desktop-portal's name. Only its owner may call the backend: it checks
/// permissions and keeps restore tokens, so a direct caller would skip both.
pub const FRONTEND: &str = "org.freedesktop.portal.Desktop";
pub const SCREENSHOT: &str = "org.freedesktop.impl.portal.Screenshot";
pub const SCREENCAST: &str = "org.freedesktop.impl.portal.ScreenCast";
pub const REQUEST: &str = "org.freedesktop.impl.portal.Request";
pub const SESSION: &str = "org.freedesktop.impl.portal.Session";

/// Screenshot targets (`AvailableTargets` and the `target` option).
pub const TARGET_SCREEN: u32 = 1;
pub const TARGET_WINDOW: u32 = 2;
pub const TARGET_AREA: u32 = 4;
pub const TARGET_ACTIVE_WINDOW: u32 = 8;
/// Screen cast source types. VIRTUAL (4) would need virtual outputs, which
/// the compositor does not have.
pub const SOURCE_MONITOR: u32 = 1;
pub const SOURCE_WINDOW: u32 = 2;
pub const CURSOR_HIDDEN: u32 = 1;
pub const CURSOR_EMBEDDED: u32 = 2;
pub const CURSOR_METADATA: u32 = 4;
pub const RESPONSE_OK: u32 = 0;
pub const RESPONSE_CANCELLED: u32 = 1;
pub const RESPONSE_ENDED: u32 = 2;

pub const SCREENSHOT_VERSION: u32 = 3;
pub const SCREENCAST_VERSION: u32 = 6;

/// How long a closed chooser gets to leave the screen before a screenshot,
/// so it is not in the picture: a few frames for the compositor to drop its
/// surface.
pub const SETTLE: Duration = Duration::from_millis(150);
/// The app id of the portal's own windows, which are never offered as sources.
pub const APP_ID: &str = "caelum-portal";
const VENDOR: &str = "caelum";
const RESTORE_VERSION: u32 = 1;

const INTROSPECTION: &str = r#"<node>
 <interface name="org.freedesktop.impl.portal.Screenshot">
  <method name="Screenshot"><arg type="o" name="handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="s" name="parent_window" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="PickColor"><arg type="o" name="handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="s" name="parent_window" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <property name="AvailableTargets" type="u" access="read"/>
  <property name="version" type="u" access="read"/>
 </interface>
 <interface name="org.freedesktop.impl.portal.ScreenCast">
  <method name="CreateSession"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="SelectSources"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="Start"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="s" name="parent_window" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <property name="AvailableSourceTypes" type="u" access="read"/>
  <property name="AvailableCursorModes" type="u" access="read"/>
  <property name="version" type="u" access="read"/>
 </interface>
 <interface name="org.freedesktop.DBus.Properties">
  <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
  <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
 </interface>
 <interface name="org.freedesktop.DBus.Introspectable">
  <method name="Introspect"><arg name="xml" direction="out" type="s"/></method>
 </interface>
</node>"#;

/// [`INTROSPECTION`] with the RemoteDesktop interface.
static INTROSPECTION_ALL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    INTROSPECTION.replacen(
        "</node>",
        &format!(
            "{}{}</node>",
            remote::INTROSPECTION,
            clipboard::INTROSPECTION
        ),
        1,
    )
});

/// The read-only properties of each interface. The frontend loads a
/// session's and a request's properties before the backend has heard of
/// them, so these answer on any path.
fn properties(iface: &str) -> Vec<(&'static str, Value)> {
    match iface {
        SCREENSHOT => vec![
            (
                "AvailableTargets",
                Value::U32(TARGET_SCREEN | TARGET_WINDOW | TARGET_AREA | TARGET_ACTIVE_WINDOW),
            ),
            ("version", Value::U32(SCREENSHOT_VERSION)),
        ],
        SCREENCAST => vec![
            (
                "AvailableSourceTypes",
                Value::U32(SOURCE_MONITOR | SOURCE_WINDOW),
            ),
            (
                "AvailableCursorModes",
                Value::U32(CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA),
            ),
            ("version", Value::U32(SCREENCAST_VERSION)),
        ],
        SESSION => vec![("version", Value::U32(1))],
        remote::REMOTE_DESKTOP => remote::properties(),
        clipboard::CLIPBOARD => clipboard::properties(),
        _ => vec![],
    }
}

/// A source as `restore_data` keeps it between sessions: outputs by
/// connector name, windows by app id (window ids do not outlive a session),
/// areas by rectangle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    Output(String),
    Window(String),
    Area(Rect),
    /// Every screen, one stream each (`multiple`): their names.
    Outputs(Vec<String>),
}

impl Saved {
    /// `(suv)`: vendor, version, and the source as `a{sv}`.
    pub fn to_value(&self) -> Value {
        let data = match self {
            Saved::Output(name) => Value::dict_sv(vec![("output", Value::str(name.clone()))]),
            Saved::Window(app_id) => Value::dict_sv(vec![("window", Value::str(app_id.clone()))]),
            Saved::Area(r) => Value::dict_sv(vec![(
                "area",
                Value::Struct(vec![
                    Value::I32(r.x),
                    Value::I32(r.y),
                    Value::I32(r.w),
                    Value::I32(r.h),
                ]),
            )]),
            Saved::Outputs(names) => Value::dict_sv(vec![(
                "outputs",
                Value::Array(
                    "s".into(),
                    names.iter().map(|n| Value::str(n.clone())).collect(),
                ),
            )]),
        };
        Value::Struct(vec![
            Value::str(VENDOR),
            Value::U32(RESTORE_VERSION),
            Value::variant(data),
        ])
    }

    /// Reads what [`Saved::to_value`] wrote; `None` for anything else
    /// (another backend's data, an older format).
    pub fn from_value(v: &Value) -> Option<Saved> {
        let [vendor, version, data] = v.items() else {
            return None;
        };
        if vendor.as_str() != Some(VENDOR) || version.as_u32() != Some(RESTORE_VERSION) {
            return None;
        }
        if let Some(name) = data.get("output").and_then(Value::as_str) {
            return Some(Saved::Output(name.to_owned()));
        }
        if let Some(app_id) = data.get("window").and_then(Value::as_str) {
            return Some(Saved::Window(app_id.to_owned()));
        }
        if let Some(Value::Array(_, names)) = data.get("outputs") {
            let names: Option<Vec<String>> = names
                .iter()
                .map(|n| n.as_str().map(str::to_owned))
                .collect();
            return names.filter(|n| !n.is_empty()).map(Saved::Outputs);
        }
        match data.get("area")?.items() {
            [Value::I32(x), Value::I32(y), Value::I32(w), Value::I32(h)] if *w > 0 && *h > 0 => {
                Some(Saved::Area(Rect {
                    x: *x,
                    y: *y,
                    w: *w,
                    h: *h,
                }))
            }
            _ => None,
        }
    }

    /// The source this stands for now, if it is still there.
    fn resolve(&self, outputs: &[OutputInfo], windows: &[WindowInfo]) -> Option<Target> {
        let source = match self {
            Saved::Output(name) => {
                outputs.iter().find(|o| o.enabled && &o.name == name)?;
                CastSource::Output { name: name.clone() }
            }
            Saved::Window(app_id) => CastSource::Window {
                id: windows.iter().find(|w| &w.app_id == app_id)?.id,
            },
            Saved::Area(rect) => CastSource::Area { rect: *rect },
            // As KDE: only if every screen is still there.
            Saved::Outputs(names) => {
                let present = |n: &String| outputs.iter().any(|o| o.enabled && &o.name == n);
                return names
                    .iter()
                    .all(present)
                    .then(|| Target::Outputs(names.clone()));
            }
        };
        Some(Target::Source {
            source,
            saved: self.clone(),
        })
    }
}

/// What to capture once the user has chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Source {
        source: CastSource,
        saved: Saved,
    },
    /// Let the user drag out a rectangle first.
    PickArea,
    /// Consent to remote control; `remember` returns restore data.
    Allow {
        remember: bool,
    },
    /// Several screens, one stream each, by name.
    Outputs(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceKind {
    Output,
    Window,
    Area,
    /// An answer to a remote-control request.
    Consent,
}

/// One entry of a chooser.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub kind: ChoiceKind,
    pub label: String,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Screenshot,
    Screencast,
    /// Consent to control the keyboard and pointer (a RemoteDesktop session).
    RemoteControl {
        devices: u32,
        screens: bool,
        clipboard: bool,
    },
}

/// A chooser for the app to show.
#[derive(Clone, Debug)]
pub struct Chooser {
    pub id: u64,
    pub purpose: Purpose,
    /// The asking application's id; empty for one outside a sandbox.
    pub app_id: String,
    pub choices: Vec<Choice>,
}

/// What the portal asks of the UI.
#[derive(Clone, Debug)]
pub enum Ui {
    Open(Chooser),
    Close(u64),
    /// The bus is gone; the process should exit.
    Quit(String),
}

/// A non-blocking connection to the compositor.
struct Ipc {
    stream: UnixStream,
    lines: LineBuffer,
}

impl Ipc {
    fn connect(socket: &Path, first: &Request) -> io::Result<Ipc> {
        let mut stream = UnixStream::connect(socket)?;
        // One short line into an empty socket buffer: written whole.
        stream.write_all(&encode(first))?;
        stream.set_nonblocking(true)?;
        Ok(Ipc {
            stream,
            lines: LineBuffer::default(),
        })
    }

    /// Connects and sends `requests` (short lines into an empty socket
    /// buffer, written whole before the stream turns non-blocking).
    fn connect_all(socket: &Path, requests: &[Request]) -> io::Result<Ipc> {
        let (first, rest) = requests.split_first().ok_or(io::ErrorKind::InvalidInput)?;
        let mut ipc = Ipc::connect(socket, first)?;
        ipc.stream.set_nonblocking(false)?;
        for r in rest {
            ipc.stream.write_all(&encode(r))?;
        }
        ipc.stream.set_nonblocking(true)?;
        Ok(ipc)
    }

    fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// The events that have arrived, and whether the compositor closed the connection.
    fn read(&mut self) -> (Vec<Event>, bool) {
        let mut chunk = [0u8; 16 * 1024];
        let mut closed = false;
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => self.lines.push(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        let mut events = Vec::new();
        while let Some(msg) = self.lines.pop::<Event>() {
            // An event this version does not know is skipped.
            if let Ok(e) = msg {
                events.push(e);
            }
        }
        (events, closed || self.lines.overflowed())
    }
}

enum What {
    Screenshot,
    Color,
    Cast { session: String },
    Remote { session: String },
}

/// A started cast: stream, PipeWire node and serial, layout position.
type CastInfo = (u64, u32, Option<u64>, Rect);

enum Wait {
    /// For the rectangle the user drags out.
    Area,
    Shot(PathBuf),
    Color,
    /// For `want` casts to start.
    Cast {
        saved: Saved,
        want: usize,
        started: Vec<CastInfo>,
    },
    /// For the grant (and the casts) of a remote-desktop session: `owed`
    /// replies, then a `ScreencastStarted` for each of `casts`.
    Remote {
        casts: usize,
        owed: usize,
        started: Vec<CastInfo>,
    },
}

enum Job {
    /// Fetching the outputs and windows to offer.
    Listing { ipc: Ipc, offer: Offer },
    /// The chooser is open.
    Choosing { choices: Vec<Choice> },
    /// The chooser has closed; the screenshot waits for it to leave the screen.
    Settling { until: Instant, target: Target },
    /// Waiting for the compositor's answer.
    Asking { ipc: Ipc, wait: Wait },
}

impl Job {
    fn ipc(&self) -> Option<&Ipc> {
        match self {
            Job::Listing { ipc, .. } | Job::Asking { ipc, .. } => Some(ipc),
            Job::Choosing { .. } | Job::Settling { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Offer {
    outputs: bool,
    windows: bool,
    area: bool,
    /// "All screens", one stream each (the app set `multiple`).
    all: bool,
}

/// A method call in progress, with its `Request` object.
struct Pending {
    id: u64,
    call: Message,
    handle: String,
    app_id: String,
    what: What,
    job: Job,
}

struct Session {
    path: String,
    types: u32,
    cursor: CursorMode,
    persist: u32,
    restore: Option<Saved>,
    /// SelectSources asked for `multiple` sources.
    multiple: bool,
    /// Start was called.
    started: bool,
    /// The connection the cast runs on, and its streams.
    cast: Option<(Ipc, Vec<u64>)>,
    /// A RemoteDesktop session.
    remote: Option<remote::Remote>,
    /// Do Not Disturb while it casts (dropped with the session).
    quiet: Option<inhibit::Guard>,
}

fn arg_str(m: &Message, i: usize) -> String {
    m.body
        .get(i)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt_bool(options: Option<&Value>, key: &str) -> bool {
    matches!(options.and_then(|o| o.get(key)), Some(Value::Bool(true)))
}

fn pair(a: i32, b: i32) -> Value {
    Value::Struct(vec![Value::I32(a), Value::I32(b)])
}

/// Start's `streams` (`a(ua{sv})`): node, size, position (screens only),
/// source type and PipeWire serial of each cast.
fn streams_value(casts: &[CastInfo], source_type: u32) -> Value {
    let streams = casts
        .iter()
        .map(|&(_, node_id, serial, logical)| {
            let mut props = vec![
                ("size", pair(logical.w, logical.h)),
                ("source_type", Value::U32(source_type)),
            ];
            if source_type != SOURCE_WINDOW {
                props.push(("position", pair(logical.x, logical.y)));
            }
            if let Some(serial) = serial {
                props.push(("pipewire-serial", Value::U64(serial)));
            }
            Value::Struct(vec![Value::U32(node_id), Value::dict_sv(props)])
        })
        .collect();
    Value::Array("(ua{sv})".into(), streams)
}

fn output_label(o: &OutputInfo) -> String {
    let what = format!("{} {}", o.make, o.model).trim().to_owned();
    let (w, h) = if o.mode.width > 0 {
        (o.mode.width as i32, o.mode.height as i32)
    } else {
        (o.logical.w, o.logical.h)
    };
    if what.is_empty() {
        format!("{} ({w}\u{00D7}{h})", o.name)
    } else {
        format!("{} \u{2014} {what} ({w}\u{00D7}{h})", o.name)
    }
}

fn window_label(w: &WindowInfo) -> String {
    match (w.title.is_empty(), w.app_id.is_empty()) {
        (false, false) => format!("{} \u{2014} {}", w.title, w.app_id),
        (false, true) => w.title.clone(),
        (true, _) => w.app_id.clone(),
    }
}

fn choices(offer: Offer, outputs: &[OutputInfo], windows: &[WindowInfo]) -> Vec<Choice> {
    let mut out = Vec::new();
    if offer.outputs {
        out.extend(outputs.iter().filter(|o| o.enabled).map(|o| Choice {
            kind: ChoiceKind::Output,
            label: output_label(o),
            target: Target::Source {
                source: CastSource::Output {
                    name: o.name.clone(),
                },
                saved: Saved::Output(o.name.clone()),
            },
        }));
        let names: Vec<String> = outputs
            .iter()
            .filter(|o| o.enabled)
            .map(|o| o.name.clone())
            .collect();
        if offer.all && names.len() > 1 {
            out.push(Choice {
                kind: ChoiceKind::Output,
                label: "All screens".into(),
                target: Target::Outputs(names),
            });
        }
    }
    if offer.area {
        out.push(Choice {
            kind: ChoiceKind::Area,
            label: "Select an area\u{2026}".into(),
            target: Target::PickArea,
        });
    }
    if offer.windows {
        out.extend(
            windows
                .iter()
                .filter(|w| w.app_id != APP_ID)
                .map(|w| Choice {
                    kind: ChoiceKind::Window,
                    label: window_label(w),
                    target: Target::Source {
                        source: CastSource::Window { id: w.id },
                        saved: Saved::Window(w.app_id.clone()),
                    },
                }),
        );
    }
    out
}

/// The portal backend.
pub struct Portal {
    conn: Connection,
    socket: PathBuf,
    pictures: PathBuf,
    frontend: String,
    pending: Vec<Pending>,
    sessions: Vec<Session>,
    next_id: u64,
    /// The clipboard's data-control connection, while a session uses it.
    board: Option<clipboard::Board>,
    /// The compositor's Wayland socket ([`Portal::set_wayland`]); without
    /// it sessions get no clipboard.
    wayland: Option<PathBuf>,
    /// The session bus's address for notification inhibitions
    /// ([`Portal::set_notifications`]); without it casts ask for none.
    notifications: Option<String>,
}

impl Portal {
    /// Takes an open session-bus connection, the compositor's IPC socket and
    /// the directory screenshots go to. Starts following the frontend's
    /// owner; call [`Portal::claim`] to start serving.
    pub fn new(mut conn: Connection, socket: PathBuf, pictures: PathBuf) -> io::Result<Portal> {
        conn.add_match(&format!(
            "type='signal',sender='{}',member='NameOwnerChanged',arg0='{FRONTEND}'",
            bus::DBUS
        ))?;
        // Not running yet is fine: NameOwnerChanged says when it is.
        let frontend = conn
            .call(
                bus::bus_call("GetNameOwner", vec![Value::str(FRONTEND)]),
                Duration::from_secs(5),
            )
            .map(|m| arg_str(&m, 0))
            .unwrap_or_default();
        Ok(Portal {
            conn,
            socket,
            pictures,
            frontend,
            pending: Vec::new(),
            sessions: Vec::new(),
            next_id: 1,
            board: None,
            wayland: None,
            notifications: None,
        })
    }

    /// The compositor's Wayland socket, for the clipboard's data control.
    pub fn set_wayland(&mut self, socket: PathBuf) {
        self.wayland = Some(socket);
    }

    /// The session bus's address: while a cast runs, its notification
    /// server is asked for Do Not Disturb ([`inhibit`]).
    pub fn set_notifications(&mut self, address: String) {
        self.notifications = Some(address);
    }

    /// Takes [`BUS_NAME`]; `false` if another process holds it.
    pub fn claim(&mut self) -> io::Result<bool> {
        const DO_NOT_QUEUE: u32 = 4;
        const PRIMARY_OWNER: u32 = 1;
        let r = self.conn.call(
            bus::bus_call(
                "RequestName",
                vec![Value::str(BUS_NAME), Value::U32(DO_NOT_QUEUE)],
            ),
            Duration::from_secs(5),
        )?;
        Ok(r.body.first().and_then(Value::as_u32) == Some(PRIMARY_OWNER))
    }

    /// The ids of the requests in progress.
    pub fn open_requests(&self) -> Vec<u64> {
        self.pending.iter().map(|p| p.id).collect()
    }

    /// The object paths of the sessions alive.
    pub fn sessions(&self) -> Vec<String> {
        self.sessions.iter().map(|s| s.path.clone()).collect()
    }

    fn send(&mut self, m: &Message) {
        if let Err(e) = self.conn.send(m) {
            eprintln!("caelum-portal: sending on the bus: {e}");
        }
    }

    fn respond(&mut self, call: &Message, code: u32, results: Vec<(&str, Value)>) {
        let r = Message::reply_to(call, vec![Value::U32(code), Value::dict_sv(results)]);
        self.send(&r);
    }

    fn index(&self, id: u64) -> Option<usize> {
        self.pending.iter().position(|p| p.id == id)
    }

    fn session(&mut self, path: &str) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.path == path)
    }

    /// Handles one message from the bus.
    pub fn handle(&mut self, m: Message, out: &mut Vec<Ui>) {
        match m.kind {
            Kind::Signal => {
                if m.member.as_deref() == Some("NameOwnerChanged") && arg_str(&m, 0) == FRONTEND {
                    self.frontend_changed(arg_str(&m, 2), out);
                }
            }
            Kind::Call => self.call(m, out),
            Kind::Return | Kind::Error => {}
        }
    }

    fn call(&mut self, m: Message, out: &mut Vec<Ui>) {
        if let Some(r) = bus::introspect_reply(&m, &INTROSPECTION_ALL) {
            return self.send(&r);
        }
        if let Some(r) = bus::properties_reply(&m, properties) {
            return self.send(&r);
        }
        let member = m.member.clone().unwrap_or_default();
        let path = m.path.clone().unwrap_or_default();
        let iface = m.interface.clone();
        let known = match member.as_str() {
            "Screenshot" | "PickColor" => {
                path == PORTAL_PATH && iface.as_deref().is_none_or(|i| i == SCREENSHOT)
            }
            "CreateSession" | "Start" => {
                path == PORTAL_PATH
                    && iface
                        .as_deref()
                        .is_none_or(|i| i == SCREENCAST || i == remote::REMOTE_DESKTOP)
            }
            "SelectSources" => {
                path == PORTAL_PATH && iface.as_deref().is_none_or(|i| i == SCREENCAST)
            }
            m if remote::is_method(m) => {
                path == PORTAL_PATH && iface.as_deref().is_none_or(|i| i == remote::REMOTE_DESKTOP)
            }
            m if clipboard::is_method(m) => {
                path == PORTAL_PATH && iface.as_deref().is_none_or(|i| i == clipboard::CLIPBOARD)
            }
            "Close" => iface
                .as_deref()
                .is_none_or(|i| i == REQUEST || i == SESSION),
            _ => false,
        };
        if !known {
            let r = bus::unknown_method(&m);
            return self.send(&r);
        }
        if self.frontend.is_empty() || m.sender.as_deref() != Some(self.frontend.as_str()) {
            let r = Message::error(
                &m,
                "org.freedesktop.DBus.Error.AccessDenied",
                "only xdg-desktop-portal may call the portal backend",
            );
            return self.send(&r);
        }
        let rd = iface.as_deref() == Some(remote::REMOTE_DESKTOP);
        match member.as_str() {
            "Screenshot" => self.screenshot(m),
            "PickColor" => {
                let handle = arg_str(&m, 0);
                let app_id = arg_str(&m, 1);
                let job = self.ask(&Request::PickColor, Wait::Color);
                self.begin(m, handle, app_id, What::Color, job);
            }
            "CreateSession" if rd => self.rd_create_session(m),
            "CreateSession" => self.create_session(m),
            "SelectSources" => self.select_sources(m, out),
            "Start" if rd => self.rd_start(m, out),
            "Start" => self.start(m),
            "Close" => self.close(m, &path, iface.as_deref(), out),
            "SelectDevices" => self.rd_select_devices(m),
            "ConnectToEIS" => self.rd_connect_to_eis(m, out),
            m2 if clipboard::is_method(m2) => self.cb_call(m),
            _ => self.rd_notify(m),
        }
    }

    fn begin(
        &mut self,
        call: Message,
        handle: String,
        app_id: String,
        what: What,
        job: io::Result<Job>,
    ) {
        match job {
            Ok(job) => {
                let id = self.next_id;
                self.next_id += 1;
                self.pending.push(Pending {
                    id,
                    call,
                    handle,
                    app_id,
                    what,
                    job,
                });
            }
            Err(e) => {
                eprintln!(
                    "caelum-portal: cannot reach the compositor at {}: {e}",
                    self.socket.display()
                );
                self.respond(&call, RESPONSE_ENDED, vec![]);
            }
        }
    }

    /// Opens a compositor connection with `req` on it.
    fn ask(&self, req: &Request, wait: Wait) -> io::Result<Job> {
        Ok(Job::Asking {
            ipc: Ipc::connect(&self.socket, req)?,
            wait,
        })
    }

    fn listing(&self, offer: Offer) -> io::Result<Job> {
        let ipc = Ipc::connect(
            &self.socket,
            &Request::Subscribe {
                client: APP_ID.into(),
                version: PROTOCOL_VERSION,
            },
        )?;
        Ok(Job::Listing { ipc, offer })
    }

    /// A fresh file name in the pictures directory, not taken by a file or
    /// by a screenshot still being written.
    fn new_path(&self) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.pictures)?;
        // SAFETY: time(NULL) only reads the clock.
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        let writing = |p: &Path| {
            self.pending
                .iter()
                .any(|q| matches!(&q.job, Job::Asking { wait: Wait::Shot(s), .. } if s == p))
        };
        Ok(files::screenshot_path(&self.pictures, now, |p| {
            p.exists() || writing(p)
        }))
    }

    fn shot(&self, make: impl FnOnce(String) -> Request) -> io::Result<Job> {
        let path = self.new_path()?;
        self.ask(&make(path.to_string_lossy().into_owned()), Wait::Shot(path))
    }

    fn screenshot(&mut self, call: Message) {
        let handle = arg_str(&call, 0);
        let app_id = arg_str(&call, 1);
        let options = call.body.get(3);
        let all = Offer {
            outputs: true,
            windows: true,
            area: true,
            all: false,
        };
        let job = if opt_bool(options, "interactive") {
            self.listing(all)
        } else {
            match options
                .and_then(|o| o.get("target"))
                .and_then(Value::as_u32)
            {
                None | Some(TARGET_SCREEN) => self.shot(|path| Request::Screenshot {
                    region: ScreenshotRegion::Screen,
                    path,
                }),
                Some(TARGET_ACTIVE_WINDOW) => self.shot(|path| Request::Screenshot {
                    region: ScreenshotRegion::Window,
                    path,
                }),
                Some(TARGET_AREA) => self.ask(&Request::PickArea, Wait::Area),
                Some(TARGET_WINDOW) => self.listing(Offer {
                    outputs: false,
                    windows: true,
                    area: false,
                    all: false,
                }),
                Some(other) => {
                    let r = Message::error(
                        &call,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        &format!("unknown screenshot target {other}"),
                    );
                    return self.send(&r);
                }
            }
        };
        self.begin(call, handle, app_id, What::Screenshot, job);
    }

    fn create_session(&mut self, call: Message) {
        let path = arg_str(&call, 1);
        if path.is_empty() || self.sessions.iter().any(|s| s.path == path) {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        }
        self.new_session(path.clone(), None);
        self.respond(&call, RESPONSE_OK, vec![("session_id", Value::str(path))]);
    }

    fn new_session(&mut self, path: String, remote: Option<remote::Remote>) {
        self.sessions.push(Session {
            path,
            types: SOURCE_MONITOR,
            cursor: CursorMode::Hidden,
            persist: 0,
            restore: None,
            multiple: false,
            started: false,
            cast: None,
            remote,
            quiet: None,
        });
    }

    fn select_sources(&mut self, call: Message, out: &mut Vec<Ui>) {
        let path = arg_str(&call, 1);
        let options = call.body.get(3).cloned();
        let get = |k: &str| options.as_ref().and_then(|o| o.get(k));
        let types = get("types")
            .and_then(Value::as_u32)
            .unwrap_or(SOURCE_MONITOR)
            & (SOURCE_MONITOR | SOURCE_WINDOW);
        let cursor = match get("cursor_mode")
            .and_then(Value::as_u32)
            .unwrap_or(CURSOR_HIDDEN)
        {
            CURSOR_HIDDEN => Some(CursorMode::Hidden),
            CURSOR_EMBEDDED => Some(CursorMode::Embedded),
            CURSOR_METADATA => Some(CursorMode::Metadata),
            _ => None,
        };
        let persist = get("persist_mode")
            .and_then(Value::as_u32)
            .unwrap_or(0)
            .min(2);
        let restore = get("restore_data").and_then(Saved::from_value);
        if !self.sessions.iter().any(|s| s.path == path && !s.started) {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        }
        let Some(cursor) = cursor.filter(|_| types != 0) else {
            // The interface says an unadvertised cursor mode closes the session.
            self.respond(&call, RESPONSE_ENDED, vec![]);
            return self.end_session(&path, out);
        };
        if let Some(s) = self.session(&path) {
            s.types = types;
            s.cursor = cursor;
            s.persist = persist;
            s.restore = restore;
            s.multiple = opt_bool(options.as_ref(), "multiple");
            if let Some(r) = s.remote.as_mut() {
                r.screens = true;
            }
        }
        self.respond(&call, RESPONSE_OK, vec![]);
    }

    fn start(&mut self, call: Message) {
        let handle = arg_str(&call, 0);
        let path = arg_str(&call, 1);
        let app_id = arg_str(&call, 2);
        let Some(s) = self
            .session(&path)
            .filter(|s| !s.started && s.remote.is_none())
        else {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        };
        s.started = true;
        let monitor = s.types & SOURCE_MONITOR != 0;
        let offer = Offer {
            outputs: monitor,
            windows: s.types & SOURCE_WINDOW != 0,
            area: monitor,
            all: monitor && s.multiple,
        };
        let job = self.listing(offer);
        self.begin(call, handle, app_id, What::Cast { session: path }, job);
    }

    fn close(&mut self, call: Message, path: &str, iface: Option<&str>, out: &mut Vec<Ui>) {
        let is_session = iface == Some(SESSION)
            || (iface.is_none() && self.sessions.iter().any(|s| s.path == path));
        if is_session {
            // Dropping its connection stops the cast; the frontend asked, so no Closed signal.
            self.drop_session(path, out);
        } else if let Some(i) = self.pending.iter().position(|p| p.handle == path) {
            self.finish(i, RESPONSE_ENDED, vec![], out);
        }
        let r = Message::reply_to(&call, vec![]);
        self.send(&r);
    }

    /// Ends request `i`: answers its call and closes its chooser.
    fn finish(&mut self, i: usize, code: u32, results: Vec<(&str, Value)>, out: &mut Vec<Ui>) {
        let p = self.pending.remove(i);
        if matches!(p.job, Job::Choosing { .. }) {
            out.push(Ui::Close(p.id));
        }
        self.respond(&p.call, code, results);
    }

    fn drop_session(&mut self, path: &str, out: &mut Vec<Ui>) {
        self.sessions.retain(|s| s.path != path);
        self.cb_session_gone(path);
        if let Some(i) = self.pending.iter().position(|p| match &p.what {
            What::Cast { session } | What::Remote { session } => session == path,
            _ => false,
        }) {
            self.finish(i, RESPONSE_ENDED, vec![], out);
        }
    }

    /// The backend ends a session itself (its source went away): it tells
    /// the frontend with `Closed`.
    fn end_session(&mut self, path: &str, out: &mut Vec<Ui>) {
        self.drop_session(path, out);
        let m = Message::signal(path, SESSION, "Closed", vec![]);
        self.send(&m);
    }

    fn frontend_changed(&mut self, owner: String, out: &mut Vec<Ui>) {
        // Whoever made the calls in progress is gone: nobody can use their answers.
        if !self.frontend.is_empty() {
            while !self.pending.is_empty() {
                self.finish(0, RESPONSE_ENDED, vec![], out);
            }
            self.sessions.clear();
            self.board = None;
        }
        self.frontend = owner;
    }

    /// The user picked choice `index` of chooser `id`.
    pub fn choose(&mut self, id: u64, index: usize, out: &mut Vec<Ui>) {
        let Some(i) = self.index(id) else { return };
        let Job::Choosing { choices } = &self.pending[i].job else {
            return;
        };
        let Some(target) = choices.get(index).map(|c| c.target.clone()) else {
            return;
        };
        out.push(Ui::Close(id));
        if matches!(self.pending[i].what, What::Screenshot) {
            self.pending[i].job = Job::Settling {
                until: Instant::now() + SETTLE,
                target,
            };
        } else {
            self.act(i, target, out);
        }
    }

    /// The user dismissed chooser `id`.
    pub fn dismiss(&mut self, id: u64, out: &mut Vec<Ui>) {
        if let Some(i) = self.index(id) {
            self.finish(i, RESPONSE_CANCELLED, vec![], out);
        }
    }

    /// Captures `target` for request `i`.
    fn act(&mut self, i: usize, target: Target, out: &mut Vec<Ui>) {
        let job = match (&self.pending[i].what, target) {
            (What::Remote { session }, Target::Allow { remember }) => {
                let session = session.clone();
                if let Some(r) = self.session(&session).and_then(|s| s.remote.as_mut()) {
                    r.remember = remember;
                }
                self.rd_job(&session)
            }
            (_, Target::Allow { .. }) => return self.finish(i, RESPONSE_ENDED, vec![], out),
            (_, Target::PickArea) => self.ask(&Request::PickArea, Wait::Area),
            (What::Cast { session }, Target::Source { source, saved }) => {
                let cursor = self
                    .sessions
                    .iter()
                    .find(|s| &s.path == session)
                    .map_or(CursorMode::Hidden, |s| s.cursor);
                self.ask(
                    &Request::StartScreencast { source, cursor },
                    Wait::Cast {
                        saved,
                        want: 1,
                        started: Vec::new(),
                    },
                )
            }
            (What::Cast { session }, Target::Outputs(names)) => {
                let session = session.clone();
                self.cast_outputs(&session, names)
            }
            (_, Target::Outputs(_)) => return self.finish(i, RESPONSE_ENDED, vec![], out),
            (_, Target::Source { source, .. }) => {
                self.shot(|path| Request::ScreenshotSource { source, path })
            }
        };
        match job {
            Ok(job) => self.pending[i].job = job,
            Err(e) => {
                eprintln!(
                    "caelum-portal: cannot reach the compositor at {}: {e}",
                    self.socket.display()
                );
                self.finish(i, RESPONSE_ENDED, vec![], out);
            }
        }
    }

    /// Events from request `i`'s compositor connection.
    fn ipc_events(&mut self, i: usize, events: Vec<Event>, closed: bool, out: &mut Vec<Ui>) {
        for e in events {
            if i >= self.pending.len() {
                return;
            }
            if matches!(
                &self.pending[i].job,
                Job::Asking {
                    wait: Wait::Remote { .. },
                    ..
                }
            ) {
                if self.rd_ipc_event(i, e, out) {
                    return;
                }
                continue;
            }
            match (&self.pending[i].job, e) {
                (
                    Job::Listing { offer, .. },
                    Event::Snapshot {
                        outputs, windows, ..
                    },
                ) => {
                    let offer = *offer;
                    return self.listed(i, offer, &outputs, &windows, out);
                }
                (
                    Job::Asking {
                        wait: Wait::Area, ..
                    },
                    Event::AreaPicked { rect },
                ) => {
                    return match rect.filter(|r| r.w > 0 && r.h > 0) {
                        Some(rect) => {
                            let target = Target::Source {
                                source: CastSource::Area { rect },
                                saved: Saved::Area(rect),
                            };
                            self.act(i, target, out)
                        }
                        None => self.finish(i, RESPONSE_CANCELLED, vec![], out),
                    };
                }
                (
                    Job::Asking {
                        wait: Wait::Shot(path),
                        ..
                    },
                    Event::Reply { ok: true, message },
                ) => {
                    let path = message.map_or_else(|| path.clone(), PathBuf::from);
                    let uri = files::file_uri(&path);
                    return self.finish(i, RESPONSE_OK, vec![("uri", Value::str(uri))], out);
                }
                (
                    Job::Asking {
                        wait: Wait::Color, ..
                    },
                    Event::ColorPicked { color },
                ) => {
                    return match color {
                        Some([r, g, b]) => {
                            let c =
                                Value::Struct(vec![Value::F64(r), Value::F64(g), Value::F64(b)]);
                            self.finish(i, RESPONSE_OK, vec![("color", c)], out)
                        }
                        None => self.finish(i, RESPONSE_CANCELLED, vec![], out),
                    };
                }
                (
                    Job::Asking {
                        wait: Wait::Cast { .. },
                        ..
                    },
                    Event::ScreencastStarted {
                        stream,
                        node_id,
                        serial,
                        logical,
                    },
                ) => {
                    let Job::Asking {
                        wait: Wait::Cast { want, started, .. },
                        ..
                    } = &mut self.pending[i].job
                    else {
                        continue;
                    };
                    started.push((stream, node_id, serial, logical));
                    if started.len() == *want {
                        return self.cast_started(i);
                    }
                }
                (Job::Asking { .. } | Job::Listing { .. }, Event::Reply { ok: false, message }) => {
                    eprintln!(
                        "caelum-portal: the compositor refused: {}",
                        message.unwrap_or_default()
                    );
                    return self.finish(i, RESPONSE_ENDED, vec![], out);
                }
                _ => {}
            }
        }
        if closed && i < self.pending.len() {
            self.finish(i, RESPONSE_ENDED, vec![], out);
        }
    }

    fn listed(
        &mut self,
        i: usize,
        offer: Offer,
        outputs: &[OutputInfo],
        windows: &[WindowInfo],
        out: &mut Vec<Ui>,
    ) {
        if matches!(self.pending[i].what, What::Remote { .. }) {
            return self.rd_listed(i, outputs, out);
        }
        if let What::Cast { session } = &self.pending[i].what {
            let s = self.sessions.iter().find(|s| &s.path == session);
            let restored = s.filter(|s| s.persist > 0).and_then(|s| {
                let saved = s.restore.as_ref()?;
                let allowed = match saved {
                    Saved::Window(_) => s.types & SOURCE_WINDOW != 0,
                    Saved::Output(_) | Saved::Area(_) | Saved::Outputs(_) => {
                        s.types & SOURCE_MONITOR != 0
                    }
                };
                allowed.then(|| saved.resolve(outputs, windows)).flatten()
            });
            if let Some(target) = restored {
                return self.act(i, target, out);
            }
        }
        let choices = choices(offer, outputs, windows);
        if choices.is_empty() {
            return self.finish(i, RESPONSE_ENDED, vec![], out);
        }
        let p = &mut self.pending[i];
        let purpose = if matches!(p.what, What::Screenshot) {
            Purpose::Screenshot
        } else {
            Purpose::Screencast
        };
        out.push(Ui::Open(Chooser {
            id: p.id,
            purpose,
            app_id: p.app_id.clone(),
            choices: choices.clone(),
        }));
        p.job = Job::Choosing { choices };
    }

    /// Every cast of request `i` runs: answer Start with their streams.
    fn cast_started(&mut self, i: usize) {
        let p = self.pending.remove(i);
        let (
            What::Cast { session },
            Job::Asking {
                ipc,
                wait: Wait::Cast { saved, started, .. },
            },
        ) = (p.what, p.job)
        else {
            return;
        };
        let Some(s) = self.sessions.iter_mut().find(|s| s.path == session) else {
            // Closed meanwhile: dropping the connection stops the casts.
            return self.respond(&p.call, RESPONSE_ENDED, vec![]);
        };
        s.cast = Some((ipc, started.iter().map(|c| c.0).collect()));
        if let Some(address) = self.notifications.clone()
            && s.quiet.is_none()
            && inhibit::wanted()
        {
            s.quiet = Some(inhibit::start(address, p.app_id.clone()));
        }
        let window = matches!(saved, Saved::Window(_));
        let source_type = if window {
            SOURCE_WINDOW
        } else {
            SOURCE_MONITOR
        };
        let mut results = vec![("streams", streams_value(&started, source_type))];
        if s.persist > 0 {
            results.push(("persist_mode", Value::U32(s.persist)));
            results.push(("restore_data", saved.to_value()));
        }
        self.respond(&p.call, RESPONSE_OK, results);
    }

    /// One cast per screen in `names` on one connection.
    fn cast_outputs(&self, session: &str, names: Vec<String>) -> io::Result<Job> {
        let cursor = self
            .sessions
            .iter()
            .find(|s| s.path == session)
            .map_or(CursorMode::Hidden, |s| s.cursor);
        let requests: Vec<Request> = names
            .iter()
            .map(|name| Request::StartScreencast {
                source: CastSource::Output { name: name.clone() },
                cursor,
            })
            .collect();
        let ipc = Ipc::connect_all(&self.socket, &requests)?;
        Ok(Job::Asking {
            ipc,
            wait: Wait::Cast {
                want: names.len(),
                saved: Saved::Outputs(names),
                started: Vec::new(),
            },
        })
    }

    /// Events on session `path`'s cast connection.
    fn session_events(
        &mut self,
        path: String,
        events: Vec<Event>,
        closed: bool,
        out: &mut Vec<Ui>,
    ) {
        let Some(streams) = self
            .sessions
            .iter()
            .find(|s| s.path == path)
            .and_then(|s| s.cast.as_ref().map(|c| &c.1))
        else {
            return;
        };
        let stopped = events
            .iter()
            .any(|e| matches!(e, Event::ScreencastStopped { stream: s } if streams.contains(s)));
        if stopped || closed {
            self.end_session(&path, out);
        }
    }

    fn due_timers(&mut self, out: &mut Vec<Ui>) {
        let now = Instant::now();
        self.cb_expire(now);
        while let Some(i) = self
            .pending
            .iter()
            .position(|p| matches!(p.job, Job::Settling { until, .. } if until <= now))
        {
            let Job::Settling { target, .. } = &self.pending[i].job else {
                break;
            };
            let target = target.clone();
            self.act(i, target, out);
        }
    }
}

impl Service for Portal {
    type Out = Ui;

    fn fds(&self, out: &mut Vec<PollFd>) -> Option<Duration> {
        let watch = |fd| PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        out.push(watch(self.conn.fd()));
        out.extend(
            self.pending
                .iter()
                .filter_map(|p| p.job.ipc())
                .map(|ipc| watch(ipc.fd())),
        );
        out.extend(
            self.sessions
                .iter()
                .filter_map(|s| s.cast.as_ref())
                .map(|(ipc, _)| watch(ipc.fd())),
        );
        out.extend(
            self.sessions
                .iter()
                .filter_map(|s| s.remote.as_ref()?.fd())
                .map(watch),
        );
        out.extend(self.cb_fd().map(watch));
        let now = Instant::now();
        self.pending
            .iter()
            .filter_map(|p| match p.job {
                Job::Settling { until, .. } => Some(until),
                _ => None,
            })
            .chain(self.cb_deadline())
            .min()
            .map(|t| t.saturating_duration_since(now))
    }

    fn dispatch(&mut self, fds: &[PollFd], out: &mut Vec<Ui>) {
        let ready: Vec<RawFd> = fds.iter().filter(|f| readable(f)).map(|f| f.fd).collect();
        if ready.contains(&self.conn.fd()) {
            // Again until empty: a blocking call made while handling keeps
            // what arrives meanwhile in the connection's queue.
            loop {
                match self.conn.read_available() {
                    Ok(msgs) if msgs.is_empty() => break,
                    Ok(msgs) => {
                        for m in msgs {
                            self.handle(m, out);
                        }
                    }
                    Err(e) => {
                        out.push(Ui::Quit(format!("session bus: {e}")));
                        return;
                    }
                }
            }
        }
        for fd in ready {
            if Some(fd) == self.cb_fd() {
                self.cb_dispatch();
            } else if let Some(i) = self
                .pending
                .iter()
                .position(|p| p.job.ipc().is_some_and(|c| c.fd() == fd))
            {
                let (events, closed) = match &mut self.pending[i].job {
                    Job::Listing { ipc, .. } | Job::Asking { ipc, .. } => ipc.read(),
                    _ => continue,
                };
                self.ipc_events(i, events, closed, out);
            } else if let Some(s) = self
                .sessions
                .iter_mut()
                .find(|s| s.cast.as_ref().is_some_and(|c| c.0.fd() == fd))
            {
                let path = s.path.clone();
                let (events, closed) = s.cast.as_mut().map(|c| c.0.read()).unwrap_or_default();
                self.session_events(path, events, closed, out);
            } else if let Some(s) = self
                .sessions
                .iter_mut()
                .find(|s| s.remote.as_ref().is_some_and(|r| r.fd() == Some(fd)))
            {
                let path = s.path.clone();
                let (events, closed) = s.remote.as_mut().map(|r| r.read()).unwrap_or_default();
                self.rd_session_events(path, events, closed, out);
            }
        }
        self.due_timers(out);
    }
}
