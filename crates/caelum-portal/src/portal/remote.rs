//! `org.freedesktop.impl.portal.RemoteDesktop`: remote control for krfb,
//! KRdp, the RustDesk flatpak and other portal clients.
//!
//! A started session holds one compositor connection. It carries the
//! input grant (`RemoteDesktop`), the session's screen cast if it asked
//! for screens, and its `Notify*` events as `RemoteInput` lines. Closing
//! the session drops that connection, so the cast, the grant, any EIS
//! connection made under it and every key it still holds end together.
//!
//! As in xdg-desktop-portal-kde, Start shows no screen chooser. A session
//! that asked for screens gets one stream per output when it set
//! `multiple` or there is one output, otherwise one stream of the whole
//! layout (KDE's "workspace"). Start asks for consent unless the session is
//! restored or the app is authorized in the permission store
//! (`kde-authorized`, `remote-desktop`, which KDE's backend reads too).

use super::{
    CastInfo, Choice, ChoiceKind, Chooser, Ipc, Job, Offer, Pending, Portal, Purpose,
    RESPONSE_ENDED, RESPONSE_OK, SOURCE_MONITOR, Target, Ui, Wait, What, arg_str, opt_bool,
    streams_value,
};
use caelum_ipc::{CastSource, Event, OutputInfo, Rect, RemoteInput, Request, encode};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use wisp::dbus::{Message, Value};

pub const REMOTE_DESKTOP: &str = "org.freedesktop.impl.portal.RemoteDesktop";
pub const REMOTE_DESKTOP_VERSION: u32 = 2;
pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;
pub const DEVICE_TOUCHSCREEN: u32 = 4;
pub const DEVICE_TYPES: u32 = DEVICE_KEYBOARD | DEVICE_POINTER | DEVICE_TOUCHSCREEN;
/// `restore_data` of a remote-desktop session:
/// `("caelum", 2, {devices, screens, clipboard})` (no `clipboard`: false).
const RESTORE_VERSION: u32 = 2;
const VENDOR: &str = "caelum";
/// How long ConnectToEIS waits for the compositor.
const EIS_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) const INTROSPECTION: &str = r#" <interface name="org.freedesktop.impl.portal.RemoteDesktop">
  <method name="CreateSession"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="SelectDevices"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="Start"><arg type="o" name="handle" direction="in"/><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="s" name="parent_window" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="response" direction="out"/><arg type="a{sv}" name="results" direction="out"/></method>
  <method name="NotifyPointerMotion"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="d" name="dx" direction="in"/><arg type="d" name="dy" direction="in"/></method>
  <method name="NotifyPointerMotionAbsolute"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="stream" direction="in"/><arg type="d" name="x" direction="in"/><arg type="d" name="y" direction="in"/></method>
  <method name="NotifyPointerButton"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="i" name="button" direction="in"/><arg type="u" name="state" direction="in"/></method>
  <method name="NotifyPointerAxis"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="d" name="dx" direction="in"/><arg type="d" name="dy" direction="in"/></method>
  <method name="NotifyPointerAxisDiscrete"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="axis" direction="in"/><arg type="i" name="steps" direction="in"/></method>
  <method name="NotifyKeyboardKeycode"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="i" name="keycode" direction="in"/><arg type="u" name="state" direction="in"/></method>
  <method name="NotifyKeyboardKeysym"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="i" name="keysym" direction="in"/><arg type="u" name="state" direction="in"/></method>
  <method name="NotifyTouchDown"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="stream" direction="in"/><arg type="u" name="slot" direction="in"/><arg type="d" name="x" direction="in"/><arg type="d" name="y" direction="in"/></method>
  <method name="NotifyTouchMotion"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="stream" direction="in"/><arg type="u" name="slot" direction="in"/><arg type="d" name="x" direction="in"/><arg type="d" name="y" direction="in"/></method>
  <method name="NotifyTouchUp"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="u" name="slot" direction="in"/></method>
  <method name="ConnectToEIS"><arg type="o" name="session_handle" direction="in"/><arg type="s" name="app_id" direction="in"/><arg type="a{sv}" name="options" direction="in"/><arg type="h" name="fd" direction="out"/></method>
  <property name="AvailableDeviceTypes" type="u" access="read"/>
  <property name="version" type="u" access="read"/>
 </interface>
"#;

/// Methods of the interface besides CreateSession and Start, which share
/// their names with ScreenCast's.
pub(super) fn is_method(member: &str) -> bool {
    member == "SelectDevices" || member == "ConnectToEIS" || member.starts_with("Notify")
}

pub(super) fn properties() -> Vec<(&'static str, Value)> {
    vec![
        ("AvailableDeviceTypes", Value::U32(DEVICE_TYPES)),
        ("version", Value::U32(REMOTE_DESKTOP_VERSION)),
    ]
}

/// The remote-desktop part of a session.
#[derive(Default)]
pub(super) struct Remote {
    /// Devices asked for (SelectDevices `types`; all when not called).
    devices: u32,
    /// ScreenCast.SelectSources was called on the session.
    pub(super) screens: bool,
    persist: u32,
    /// What `restore_data` held: devices, screens, clipboard.
    restore: Option<(u32, bool, bool)>,
    /// Start answers with restore data (restored, or the user said so).
    pub(super) remember: bool,
    /// Clipboard.RequestClipboard was called before Start.
    pub(super) clipboard: bool,
    /// Start enabled the clipboard (asked for, and data control is there).
    pub(super) clipboard_on: bool,
    /// After Start: the connection holding the grant (and the cast).
    ipc: Option<Ipc>,
    /// Replies the compositor still owes on `ipc`.
    unanswered: usize,
    /// The casts: compositor stream id, PipeWire node, layout position.
    streams: Vec<(u64, u32, Rect)>,
}

impl Remote {
    pub(super) fn new() -> Remote {
        Remote {
            devices: DEVICE_TYPES,
            ..Remote::default()
        }
    }

    pub(super) fn fd(&self) -> Option<i32> {
        self.ipc.as_ref().map(Ipc::fd)
    }

    pub(super) fn read(&mut self) -> (Vec<Event>, bool) {
        self.ipc.as_mut().map(Ipc::read).unwrap_or_default()
    }

    /// Writes `req` on the session's connection, waiting at most a second
    /// for room: the compositor reads continuously, so only a stuck one
    /// makes this wait.
    fn write(&mut self, req: &Request) -> io::Result<()> {
        let ipc = self.ipc.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        ipc.stream.set_nonblocking(false)?;
        ipc.stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let r = ipc.stream.write_all(&encode(req));
        ipc.stream.set_nonblocking(true)?;
        r?;
        self.unanswered += 1;
        Ok(())
    }
}

/// `(suv)`: vendor, version, and devices, screens and clipboard as `a{sv}`.
fn restore_value(devices: u32, screens: bool, clipboard: bool) -> Value {
    Value::Struct(vec![
        Value::str(VENDOR),
        Value::U32(RESTORE_VERSION),
        Value::variant(Value::dict_sv(vec![
            ("devices", Value::U32(devices)),
            ("screens", Value::Bool(screens)),
            ("clipboard", Value::Bool(clipboard)),
        ])),
    ])
}

fn restore_from(v: &Value) -> Option<(u32, bool, bool)> {
    let [vendor, version, data] = v.items() else {
        return None;
    };
    if vendor.as_str() != Some(VENDOR) || version.as_u32() != Some(RESTORE_VERSION) {
        return None;
    }
    let devices = data.get("devices")?.as_u32()?;
    let screens = matches!(data.get("screens"), Some(Value::Bool(true)));
    let clipboard = matches!(data.get("clipboard"), Some(Value::Bool(true)));
    Some((devices, screens, clipboard))
}

/// What a session that asked for screens shows: each output (`multiple`,
/// or a single output), else the whole layout (KDE's "workspace").
fn screen_sources(outputs: &[OutputInfo], multiple: bool) -> Vec<CastSource> {
    let enabled: Vec<&OutputInfo> = outputs.iter().filter(|o| o.enabled).collect();
    if multiple || enabled.len() == 1 {
        return enabled
            .iter()
            .map(|o| CastSource::Output {
                name: o.name.clone(),
            })
            .collect();
    }
    let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
        enabled.iter().map(|o| o.logical.x).min(),
        enabled.iter().map(|o| o.logical.y).min(),
        enabled.iter().map(|o| o.logical.x + o.logical.w).max(),
        enabled.iter().map(|o| o.logical.y + o.logical.h).max(),
    ) else {
        return Vec::new();
    };
    vec![CastSource::Area {
        rect: Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        },
    }]
}

/// A position in stream `node` (`NotifyPointerMotionAbsolute`,
/// `NotifyTouch*`) in layout coordinates. A node that is not one of the
/// session's streams counts as the layout itself.
fn in_layout(streams: &[(u32, Rect)], node: u32, x: f64, y: f64) -> (f64, f64) {
    match streams.iter().find(|(n, _)| *n == node) {
        Some((_, r)) => (x + f64::from(r.x), y + f64::from(r.y)),
        None => (x, y),
    }
}

/// "keyboard and pointer", for the dialog and the notification.
pub fn devices_text(devices: u32) -> String {
    let names: Vec<&str> = [
        (DEVICE_KEYBOARD, "keyboard"),
        (DEVICE_POINTER, "pointer"),
        (DEVICE_TOUCHSCREEN, "touchscreen"),
    ]
    .into_iter()
    .filter(|(bit, _)| devices & bit != 0)
    .map(|(_, name)| name)
    .collect();
    match names.as_slice() {
        [] => "input".into(),
        [one] => (*one).into(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

impl Portal {
    pub(super) fn rd_create_session(&mut self, call: Message) {
        let path = arg_str(&call, 1);
        if path.is_empty() || self.sessions.iter().any(|s| s.path == path) {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        }
        self.new_session(path.clone(), Some(Remote::new()));
        self.respond(&call, RESPONSE_OK, vec![("session_id", Value::str(path))]);
    }

    pub(super) fn rd_select_devices(&mut self, call: Message) {
        let path = arg_str(&call, 1);
        let options = call.body.get(3).cloned();
        let get = |k: &str| options.as_ref().and_then(|o| o.get(k));
        let devices = get("types").and_then(Value::as_u32).unwrap_or(DEVICE_TYPES) & DEVICE_TYPES;
        let persist = get("persist_mode")
            .and_then(Value::as_u32)
            .unwrap_or(0)
            .min(2);
        let restore = get("restore_data").and_then(restore_from);
        let Some(r) = self
            .session(&path)
            .filter(|s| !s.started)
            .and_then(|s| s.remote.as_mut())
        else {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        };
        if devices == 0 {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        }
        r.devices = devices;
        r.persist = persist;
        r.restore = restore;
        self.respond(&call, RESPONSE_OK, vec![]);
    }

    pub(super) fn rd_start(&mut self, call: Message, out: &mut Vec<Ui>) {
        let handle = arg_str(&call, 0);
        let path = arg_str(&call, 1);
        let app_id = arg_str(&call, 2);
        let Some(r) = self
            .session(&path)
            .filter(|s| !s.started && s.remote.is_some())
            .and_then(|s| {
                s.started = true;
                s.remote.as_mut()
            })
        else {
            return self.respond(&call, RESPONSE_ENDED, vec![]);
        };
        let (devices, screens, clipboard, persist) = (r.devices, r.screens, r.clipboard, r.persist);
        // As KDE's: restored only if it asks for what was allowed then.
        let restored = persist > 0 && r.restore == Some((devices, screens, clipboard));
        r.remember = restored;
        let what = What::Remote {
            session: path.clone(),
        };
        if restored || self.authorized(&app_id) {
            let job = self.rd_job(&path);
            return self.begin(call, handle, app_id, what, job);
        }
        let mut choices = vec![Choice {
            kind: ChoiceKind::Consent,
            label: "Allow this time".into(),
            target: Target::Allow { remember: false },
        }];
        if persist > 0 {
            choices.push(Choice {
                kind: ChoiceKind::Consent,
                label: "Allow, and do not ask again".into(),
                target: Target::Allow { remember: true },
            });
        }
        let job = Job::Choosing {
            choices: choices.clone(),
        };
        self.begin(call, handle, app_id, what, Ok(job));
        if let Some(p) = self.pending.last() {
            out.push(Ui::Open(Chooser {
                id: p.id,
                purpose: Purpose::RemoteControl {
                    devices,
                    screens,
                    clipboard,
                },
                app_id: p.app_id.clone(),
                choices,
            }));
        }
    }

    /// The compositor work for a consented session: list the outputs when
    /// it shows screens, else ask for the grant straight away.
    pub(super) fn rd_job(&self, session: &str) -> io::Result<Job> {
        let screens = self
            .sessions
            .iter()
            .find(|s| s.path == session)
            .and_then(|s| s.remote.as_ref())
            .is_some_and(|r| r.screens);
        if screens {
            let offer = Offer {
                outputs: true,
                windows: false,
                area: false,
                all: false,
            };
            return self.listing(offer);
        }
        self.rd_grant(session, Vec::new())
    }

    /// Opens the session's connection: the grant, then the casts.
    fn rd_grant(&self, session: &str, sources: Vec<CastSource>) -> io::Result<Job> {
        let s = self.sessions.iter().find(|s| s.path == session);
        let devices = s.and_then(|s| s.remote.as_ref()).map_or(0, |r| r.devices);
        let cursor = s.map_or(caelum_ipc::CursorMode::Hidden, |s| s.cursor);
        let casts = sources.len();
        let mut requests = vec![Request::RemoteDesktop { devices }];
        requests.extend(
            sources
                .into_iter()
                .map(|source| Request::StartScreencast { source, cursor }),
        );
        let ipc = Ipc::connect_all(&self.socket, &requests)?;
        Ok(Job::Asking {
            ipc,
            wait: Wait::Remote {
                casts,
                owed: 1 + casts,
                started: Vec::new(),
            },
        })
    }

    /// The outputs are known: pick the screens and ask for the grant.
    pub(super) fn rd_listed(&mut self, i: usize, outputs: &[OutputInfo], out: &mut Vec<Ui>) {
        let What::Remote { session } = &self.pending[i].what else {
            return;
        };
        let session = session.clone();
        let multiple = self
            .sessions
            .iter()
            .any(|s| s.path == session && s.multiple);
        let sources = screen_sources(outputs, multiple);
        if sources.is_empty() {
            return self.finish(i, RESPONSE_ENDED, vec![], out);
        }
        match self.rd_grant(&session, sources) {
            Ok(job) => self.pending[i].job = job,
            Err(e) => {
                eprintln!("caelum-portal: cannot reach the compositor: {e}");
                self.finish(i, RESPONSE_ENDED, vec![], out);
            }
        }
    }

    /// An event for request `i` while it waits for the grant; `true` once
    /// the request is answered.
    pub(super) fn rd_ipc_event(&mut self, i: usize, e: Event, out: &mut Vec<Ui>) -> bool {
        let Job::Asking {
            wait:
                Wait::Remote {
                    casts,
                    owed,
                    started,
                },
            ..
        } = &mut self.pending[i].job
        else {
            return true;
        };
        match e {
            Event::Reply { ok: true, .. } => *owed = owed.saturating_sub(1),
            Event::Reply { ok: false, message } => {
                eprintln!(
                    "caelum-portal: the compositor refused: {}",
                    message.unwrap_or_default()
                );
                self.finish(i, RESPONSE_ENDED, vec![], out);
                return true;
            }
            Event::ScreencastStarted {
                stream,
                node_id,
                serial,
                logical,
            } => started.push((stream, node_id, serial, logical)),
            _ => return false,
        }
        if *owed == 0 && started.len() == *casts {
            let started = std::mem::take(started);
            self.rd_started(i, started);
            return true;
        }
        false
    }

    /// The grant (and the cast) are in place: answer Start.
    /// The remote-desktop state of session `path`.
    fn rd_remote(&mut self, path: &str) -> Option<&mut Remote> {
        self.sessions
            .iter_mut()
            .find(|s| s.path == path)
            .and_then(|s| s.remote.as_mut())
    }

    fn rd_started(&mut self, i: usize, casts: Vec<CastInfo>) {
        let p: Pending = self.pending.remove(i);
        let (What::Remote { session }, Job::Asking { ipc, .. }) = (p.what, p.job) else {
            return;
        };
        let Some(asked) = self.rd_remote(&session).map(|r| r.clipboard) else {
            // Closed meanwhile: dropping the connection ends the grant.
            return self.respond(&p.call, RESPONSE_ENDED, vec![]);
        };
        let compositor = super::clipboard::peer_pid(ipc.fd());
        let clipboard = asked && self.cb_open(compositor);
        let Some(r) = self.rd_remote(&session) else {
            return;
        };
        r.clipboard_on = clipboard;
        r.ipc = Some(ipc);
        r.unanswered = 0;
        r.streams = casts
            .iter()
            .map(|&(stream, node, _, logical)| (stream, node, logical))
            .collect();
        let (devices, screens) = (r.devices, r.screens);
        let mut results = vec![
            ("devices", Value::U32(devices)),
            ("clipboard_enabled", Value::Bool(clipboard)),
        ];
        if !casts.is_empty() {
            results.push(("streams", streams_value(&casts, SOURCE_MONITOR)));
        }
        if r.persist > 0 && r.remember {
            results.push(("persist_mode", Value::U32(r.persist)));
            results.push(("restore_data", restore_value(devices, screens, r.clipboard)));
        }
        self.respond(&p.call, RESPONSE_OK, results);
        if clipboard {
            // What the clipboard holds now, once the frontend knows the
            // session has it (it drops signals for sessions without).
            self.cb_owner_changed(Some(&session));
        }
        self.notify_started(&p.app_id, devices, screens, clipboard);
    }

    /// Whether the permission store lets `app_id` control the desktop
    /// without asking (`kde-authorized`, `remote-desktop` → `yes`).
    fn authorized(&mut self, app_id: &str) -> bool {
        if app_id.is_empty() {
            return false;
        }
        let call = Message::call(
            "org.freedesktop.impl.portal.PermissionStore",
            "/org/freedesktop/impl/portal/PermissionStore",
            "org.freedesktop.impl.portal.PermissionStore",
            "Lookup",
            vec![Value::str("kde-authorized"), Value::str("remote-desktop")],
        );
        let Ok(reply) = self.conn.call(call, Duration::from_secs(2)) else {
            return false;
        };
        let Some(Value::Dict(_, _, entries)) = reply.body.first() else {
            return false;
        };
        entries.iter().any(|(k, v)| {
            k.as_str() == Some(app_id) && v.items().iter().any(|p| p.as_str() == Some("yes"))
        })
    }

    /// "Remote control started", as KDE's backend says it.
    fn notify_started(&mut self, app_id: &str, devices: u32, screens: bool, clipboard: bool) {
        let who = if app_id.is_empty() {
            "An application"
        } else {
            app_id
        };
        let mut body = format!("{who} can control the {}", devices_text(devices));
        if screens {
            body.push_str(", see the screen");
        }
        if clipboard {
            body.push_str(", use the clipboard");
        }
        body.push('.');
        let m = Message::call(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "Notify",
            vec![
                Value::str("Caelum"),
                Value::U32(0),
                Value::str("preferences-desktop-remote-desktop"),
                Value::str("Remote control started"),
                Value::str(body),
                Value::Array("s".into(), vec![]),
                Value::dict_sv(vec![]),
                Value::I32(-1),
            ],
        );
        // No answer is awaited: a missing notification server changes nothing.
        self.send(&m);
    }

    /// `Notify*`: one input event for the session's compositor connection.
    pub(super) fn rd_notify(&mut self, call: Message) {
        let member = call.member.clone().unwrap_or_default();
        let path = arg_str(&call, 0);
        let options = call.body.get(1);
        let b = |i: usize| call.body.get(i);
        let f64_at = |i: usize| match b(i) {
            Some(Value::F64(v)) => *v,
            _ => 0.0,
        };
        let u32_at = |i: usize| match b(i) {
            Some(Value::U32(v)) => *v,
            Some(Value::I32(v)) => *v as u32,
            _ => 0,
        };
        let i32_at = |i: usize| match b(i) {
            Some(Value::I32(v)) => *v,
            Some(Value::U32(v)) => *v as i32,
            _ => 0,
        };
        let streams: Vec<(u32, Rect)> = self
            .sessions
            .iter()
            .find(|s| s.path == path)
            .and_then(|s| s.remote.as_ref())
            .map(|r| r.streams.iter().map(|&(_, n, l)| (n, l)).collect())
            .unwrap_or_default();
        let input = match member.as_str() {
            "NotifyPointerMotion" => Some(RemoteInput::PointerMotion {
                dx: f64_at(2),
                dy: f64_at(3),
            }),
            "NotifyPointerMotionAbsolute" => {
                let (x, y) = in_layout(&streams, u32_at(2), f64_at(3), f64_at(4));
                Some(RemoteInput::PointerMotionAbsolute { x, y })
            }
            "NotifyPointerButton" => Some(RemoteInput::PointerButton {
                button: u32_at(2),
                pressed: u32_at(3) != 0,
            }),
            "NotifyPointerAxis" => Some(RemoteInput::PointerAxis {
                dx: f64_at(2),
                dy: f64_at(3),
                finish: opt_bool(options, "finish"),
            }),
            "NotifyPointerAxisDiscrete" => Some(RemoteInput::PointerAxisDiscrete {
                axis: u32_at(2),
                steps: i32_at(3),
            }),
            "NotifyKeyboardKeycode" => Some(RemoteInput::KeyboardKeycode {
                keycode: u32_at(2),
                pressed: u32_at(3) != 0,
            }),
            "NotifyKeyboardKeysym" => Some(RemoteInput::KeyboardKeysym {
                keysym: u32_at(2),
                pressed: u32_at(3) != 0,
            }),
            // Positions in the named stream, as for the pointer (KDE's
            // backend passes them on unmapped).
            "NotifyTouchDown" | "NotifyTouchMotion" => {
                let (x, y) = in_layout(&streams, u32_at(2), f64_at(4), f64_at(5));
                let slot = u32_at(3);
                Some(if member == "NotifyTouchDown" {
                    RemoteInput::TouchDown { slot, x, y }
                } else {
                    RemoteInput::TouchMotion { slot, x, y }
                })
            }
            "NotifyTouchUp" => Some(RemoteInput::TouchUp { slot: u32_at(2) }),
            _ => None,
        };
        let needed = if member.starts_with("NotifyKeyboard") {
            DEVICE_KEYBOARD
        } else if member.starts_with("NotifyTouch") {
            DEVICE_TOUCHSCREEN
        } else {
            DEVICE_POINTER
        };
        if let Some(input) = input
            && let Some(r) = self
                .session(&path)
                .filter(|s| s.started)
                .and_then(|s| s.remote.as_mut())
                // Only devices the session has (the frontend checks too).
                .filter(|r| r.devices & needed != 0)
            && let Err(e) = r.write(&Request::RemoteInput { input })
        {
            eprintln!("caelum-portal: remote input: {e}");
        }
        let reply = Message::reply_to(&call, vec![]);
        self.send(&reply);
    }

    /// `ConnectToEIS`: a socket to the compositor's EIS server that lives
    /// as long as the session.
    pub(super) fn rd_connect_to_eis(&mut self, call: Message, out: &mut Vec<Ui>) {
        let path = arg_str(&call, 0);
        match self.rd_eis_socket(&path, out) {
            Ok(stream) => {
                let reply = Message::reply_to(&call, vec![Value::U32(0)]);
                if let Err(e) = self.conn.send_with_fds(&reply, "h", &[stream.as_raw_fd()]) {
                    eprintln!("caelum-portal: ConnectToEIS: {e}");
                }
            }
            Err(e) => {
                let r = Message::error(&call, "org.freedesktop.DBus.Error.Failed", &e);
                self.send(&r);
            }
        }
    }

    fn rd_eis_socket(&mut self, path: &str, out: &mut Vec<Ui>) -> Result<UnixStream, String> {
        let r = self
            .session(path)
            .filter(|s| s.started)
            .and_then(|s| s.remote.as_mut())
            .filter(|r| r.ipc.is_some())
            .ok_or("no started remote desktop session")?;
        r.write(&Request::ExpectEis).map_err(|e| e.to_string())?;
        // The reply to ExpectEis is the last one owed: replies come in order.
        let deadline = Instant::now() + EIS_TIMEOUT;
        let mut answer = None;
        let mut ended = false;
        while r.unanswered > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the compositor did not answer".into());
            }
            let ipc = r.ipc.as_mut().ok_or("session ended")?;
            let mut fds = [libc::pollfd {
                fd: ipc.fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
            // SAFETY: one valid pollfd for the duration of the call.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
            let (events, closed) = ipc.read();
            for e in events {
                match e {
                    Event::Reply { ok, message } => {
                        r.unanswered = r.unanswered.saturating_sub(1);
                        answer = Some((ok, message));
                    }
                    Event::ScreencastStopped { .. } => ended = true,
                    _ => {}
                }
            }
            if closed {
                ended = true;
                break;
            }
        }
        if ended {
            self.end_session(path, out);
            return Err("the session ended".into());
        }
        match answer {
            Some((true, Some(socket))) => {
                UnixStream::connect(&socket).map_err(|e| format!("{socket}: {e}"))
            }
            Some((_, message)) => Err(message.unwrap_or_else(|| "refused".into())),
            None => Err("the compositor did not answer".into()),
        }
    }

    /// Events on a started session's connection: replies to its input, or
    /// the end of its cast.
    pub(super) fn rd_session_events(
        &mut self,
        path: String,
        events: Vec<Event>,
        closed: bool,
        out: &mut Vec<Ui>,
    ) {
        let Some(r) = self
            .sessions
            .iter_mut()
            .find(|s| s.path == path)
            .and_then(|s| s.remote.as_mut())
        else {
            return;
        };
        let mut stopped = false;
        for e in events {
            match e {
                Event::Reply { ok, message } => {
                    r.unanswered = r.unanswered.saturating_sub(1);
                    if !ok {
                        eprintln!(
                            "caelum-portal: remote input refused: {}",
                            message.unwrap_or_default()
                        );
                    }
                }
                Event::ScreencastStopped { stream } => {
                    stopped |= r.streams.iter().any(|s| s.0 == stream);
                }
                _ => {}
            }
        }
        if stopped || closed {
            self.end_session(&path, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_data_round_trip() {
        let v = restore_value(DEVICE_KEYBOARD, true, true);
        assert_eq!(restore_from(&v), Some((1, true, true)));
        // Data from before the clipboard: without it.
        let old = Value::Struct(vec![
            Value::str(VENDOR),
            Value::U32(RESTORE_VERSION),
            Value::variant(Value::dict_sv(vec![
                ("devices", Value::U32(3)),
                ("screens", Value::Bool(false)),
            ])),
        ]);
        assert_eq!(restore_from(&old), Some((3, false, false)));
        // A screen cast's restore data is not a remote desktop's.
        let cast = super::super::Saved::Output("DP-1".into()).to_value();
        assert_eq!(restore_from(&cast), None);
    }

    #[test]
    fn absolute_positions_are_in_the_stream() {
        let r = Rect {
            x: 2560,
            y: -40,
            w: 1920,
            h: 1080,
        };
        let left = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1440,
        };
        let both = [(42, left), (41, r)];
        assert_eq!(in_layout(&both, 41, 10.0, 50.5), (2570.0, 10.5));
        assert_eq!(in_layout(&both, 42, 10.0, 50.5), (10.0, 50.5));
        assert_eq!(in_layout(&both, 7, 3000.0, 50.5), (3000.0, 50.5));
        assert_eq!(in_layout(&[], 41, 10.0, 50.5), (10.0, 50.5));
    }

    #[test]
    fn screens_are_each_output_or_the_layout() {
        let out = |name: &str, x, w, h, enabled| OutputInfo {
            name: name.into(),
            enabled,
            logical: Rect { x, y: 0, w, h },
            ..Default::default()
        };
        let output = |name: &str| CastSource::Output { name: name.into() };
        assert_eq!(screen_sources(&[], false), vec![]);
        assert_eq!(screen_sources(&[], true), vec![]);
        let one = [out("DP-3", 0, 1920, 1080, true), out("X", 0, 10, 10, false)];
        assert_eq!(screen_sources(&one, false), vec![output("DP-3")]);
        assert_eq!(screen_sources(&one, true), vec![output("DP-3")]);
        let two = [
            out("DP-1", 0, 2560, 1440, true),
            out("HDMI-A-1", 2560, 1920, 1080, true),
        ];
        assert_eq!(
            screen_sources(&two, false),
            vec![CastSource::Area {
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 4480,
                    h: 1440
                }
            }]
        );
        assert_eq!(
            screen_sources(&two, true),
            vec![output("DP-1"), output("HDMI-A-1")]
        );
    }
}
