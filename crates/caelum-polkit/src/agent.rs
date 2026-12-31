//! The authentication agent's core: registration with polkitd, the
//! `AuthenticationAgent` D-Bus object, and one helper conversation per
//! request. It draws nothing; it tells the UI what to show ([`Ui`]) and takes
//! the user's answers ([`Agent::submit`], [`Agent::choose`],
//! [`Agent::dismiss`]).

use crate::helper::{Helper, Launch, Line};
use caelum_sysui::bus;
use caelum_sysui::pump::{Service, readable};
use std::io;
use std::os::fd::RawFd;
use std::time::Duration;
use wisp::dbus::{Connection, Kind, Message, Value};
use wisp::ext::PollFd;

pub const AGENT_PATH: &str = "/org/caelum/PolicyKit1/AuthenticationAgent";
pub const AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
pub const AUTHORITY: &str = "org.freedesktop.PolicyKit1";
pub const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
pub const AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
pub const ERROR_CANCELLED: &str = "org.freedesktop.PolicyKit1.Error.Cancelled";
pub const ERROR_FAILED: &str = "org.freedesktop.PolicyKit1.Error.Failed";

const CALL_TIMEOUT: Duration = Duration::from_secs(25);

const INTROSPECTION: &str = r#"<node>
 <interface name="org.freedesktop.PolicyKit1.AuthenticationAgent">
  <method name="BeginAuthentication">
   <arg name="action_id" direction="in" type="s"/>
   <arg name="message" direction="in" type="s"/>
   <arg name="icon_name" direction="in" type="s"/>
   <arg name="details" direction="in" type="a{ss}"/>
   <arg name="cookie" direction="in" type="s"/>
   <arg name="identities" direction="in" type="a(sa{sv})"/>
  </method>
  <method name="CancelAuthentication">
   <arg name="cookie" direction="in" type="s"/>
  </method>
 </interface>
 <interface name="org.freedesktop.DBus.Introspectable">
  <method name="Introspect"><arg name="xml" direction="out" type="s"/></method>
 </interface>
</node>"#;

/// A user polkitd will accept for this action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    /// Login name, passed to the helper.
    pub name: String,
    /// The GECOS full name, or the login name when there is none.
    pub display: String,
}

impl Identity {
    /// Looks up `uid` in the user database (NSS included).
    pub fn lookup(uid: u32) -> Option<Identity> {
        // SAFETY: passwd is plain data (integers and pointers); all-zero is a valid value.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        loop {
            // SAFETY: every pointer refers to storage that outlives the call; `buf.len()` is its size.
            let r = unsafe {
                libc::getpwuid_r(
                    uid,
                    &mut pwd,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    &mut result,
                )
            };
            if r == libc::ERANGE && buf.len() < 1 << 20 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if r != 0 || result.is_null() {
                return None;
            }
            break;
        }
        // SAFETY: on success the fields point into `buf` as NUL-terminated strings (or are null).
        let cstr = |p: *const libc::c_char| {
            if p.is_null() {
                String::new()
            } else {
                unsafe { std::ffi::CStr::from_ptr(p) }
                    .to_string_lossy()
                    .into_owned()
            }
        };
        let name = cstr(pwd.pw_name);
        let gecos = cstr(pwd.pw_gecos);
        let full = gecos.split(',').next().unwrap_or("").trim().to_owned();
        let display = if full.is_empty() { name.clone() } else { full };
        Some(Identity { uid, name, display })
    }
}

/// A line the PAM stack showed the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    Info(String),
    Error(String),
}

/// What the dialog for one request shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Dialog {
    pub id: u64,
    pub action_id: String,
    pub message: String,
    pub icon_name: String,
    pub details: Vec<(String, String)>,
    pub identities: Vec<Identity>,
    pub chosen: usize,
    /// The PAM prompt waiting for an answer, if any: `(echo, text)`.
    pub prompt: Option<(bool, String)>,
    pub notes: Vec<Note>,
    /// A previous attempt failed.
    pub failed: bool,
    /// The helper is working (between an answer and the next prompt).
    pub busy: bool,
}

/// What the agent asks of the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum Ui {
    Open(Dialog),
    Update(Dialog),
    Close(u64),
    /// The bus connection is gone; the agent cannot work any more.
    Quit(String),
}

struct Request {
    dialog: Dialog,
    cookie: String,
    /// The BeginAuthentication call, answered when the request ends.
    call: Message,
    helper: Option<Helper>,
    /// The user answered a prompt of the current helper.
    answered: bool,
}

/// The agent: one bus connection and the open requests.
pub struct Agent {
    conn: Connection,
    launch: Option<Launch>,
    session_id: String,
    locale: String,
    /// Unique name of polkitd; only it may call the agent.
    authority: String,
    requests: Vec<Request>,
    next_id: u64,
    own_uid: u32,
}

fn str_arg(m: &Message, i: usize) -> String {
    m.body
        .get(i)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The locale polkitd should translate messages into.
pub fn locale_from_env() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "C".to_owned())
}

/// The session polkitd will consider ours, found the way polkitd finds it
/// (`polkitbackendsessionmonitor-systemd.c`): the session of our own process,
/// else the user's display session; `$XDG_SESSION_ID` when logind does not
/// answer.
pub fn find_session(conn: &mut Connection) -> Option<String> {
    let login1 = "org.freedesktop.login1";
    let manager = "/org/freedesktop/login1";
    let get = |conn: &mut Connection, path: &str, iface: &str, prop: &str| -> Option<Value> {
        let m = Message::call(
            login1,
            path,
            bus::PROPERTIES,
            "Get",
            vec![Value::str(iface), Value::str(prop)],
        );
        conn.call(m, Duration::from_secs(5))
            .ok()?
            .body
            .into_iter()
            .next()
    };
    let by_pid = Message::call(
        login1,
        manager,
        "org.freedesktop.login1.Manager",
        "GetSessionByPID",
        vec![Value::U32(std::process::id())],
    );
    if let Ok(r) = conn.call(by_pid, Duration::from_secs(5))
        && let Some(path) = r.body.first().and_then(Value::as_str).map(str::to_owned)
        && let Some(id) = get(conn, &path, "org.freedesktop.login1.Session", "Id")
            .and_then(|v| v.as_str().map(str::to_owned))
    {
        return Some(id);
    }
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let by_uid = Message::call(
        login1,
        manager,
        "org.freedesktop.login1.Manager",
        "GetUser",
        vec![Value::U32(uid)],
    );
    if let Ok(r) = conn.call(by_uid, Duration::from_secs(5))
        && let Some(path) = r.body.first().and_then(Value::as_str).map(str::to_owned)
        && let Some(display) = get(conn, &path, "org.freedesktop.login1.User", "Display")
        && let Some(id) = display.items().first().and_then(Value::as_str)
        && !id.is_empty()
    {
        return Some(id.to_owned());
    }
    std::env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
}

impl Agent {
    /// Takes an open bus connection, registers the agent for `session_id`
    /// and starts following polkitd's restarts. `launch` is `None` when no
    /// helper is installed; requests then fail with a message in the dialog.
    pub fn new(
        mut conn: Connection,
        launch: Option<Launch>,
        session_id: String,
        locale: String,
    ) -> io::Result<Agent> {
        conn.add_match(&format!(
            "type='signal',sender='{}',member='NameOwnerChanged',arg0='{AUTHORITY}'",
            bus::DBUS
        ))?;
        // SAFETY: getuid cannot fail.
        let own_uid = unsafe { libc::getuid() };
        let mut agent = Agent {
            conn,
            launch,
            session_id,
            locale,
            authority: String::new(),
            requests: Vec::new(),
            next_id: 1,
            own_uid,
        };
        agent.register()?;
        Ok(agent)
    }

    /// Registers with polkitd (starting it if needed) and records its unique
    /// name.
    pub fn register(&mut self) -> io::Result<()> {
        let subject = Value::Struct(vec![
            Value::str("unix-session"),
            Value::dict_sv(vec![("session-id", Value::str(self.session_id.clone()))]),
        ]);
        let m = Message::call(
            AUTHORITY,
            AUTHORITY_PATH,
            AUTHORITY_IFACE,
            "RegisterAuthenticationAgent",
            vec![
                subject,
                Value::str(self.locale.clone()),
                Value::str(AGENT_PATH),
            ],
        );
        self.conn.call(m, CALL_TIMEOUT)?;
        let owner = self.conn.call(
            bus::bus_call("GetNameOwner", vec![Value::str(AUTHORITY)]),
            CALL_TIMEOUT,
        )?;
        self.authority = str_arg(&owner, 0);
        Ok(())
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The open requests' ids.
    pub fn open_requests(&self) -> Vec<u64> {
        self.requests.iter().map(|r| r.dialog.id).collect()
    }

    fn index(&self, id: u64) -> Option<usize> {
        self.requests.iter().position(|r| r.dialog.id == id)
    }

    fn send(&mut self, m: &Message) {
        if let Err(e) = self.conn.send(m) {
            eprintln!("caelum-polkit: sending a reply: {e}");
        }
    }

    /// Handles one message from the bus.
    pub fn handle(&mut self, m: Message, out: &mut Vec<Ui>) {
        match m.kind {
            Kind::Signal => {
                if m.member.as_deref() == Some("NameOwnerChanged") && str_arg(&m, 0) == AUTHORITY {
                    self.authority_changed(str_arg(&m, 2), out);
                }
            }
            Kind::Call => self.call(m, out),
            Kind::Return | Kind::Error => {}
        }
    }

    fn call(&mut self, m: Message, out: &mut Vec<Ui>) {
        if let Some(r) = bus::introspect_reply(&m, INTROSPECTION) {
            return self.send(&r);
        }
        let ours = m.path.as_deref() == Some(AGENT_PATH)
            && m.interface.as_deref().is_none_or(|i| i == AGENT_IFACE);
        let member = m.member.clone().unwrap_or_default();
        if !ours
            || !matches!(
                member.as_str(),
                "BeginAuthentication" | "CancelAuthentication"
            )
        {
            let r = bus::unknown_method(&m);
            return self.send(&r);
        }
        if m.sender.as_deref() != Some(self.authority.as_str()) {
            let r = Message::error(
                &m,
                "org.freedesktop.DBus.Error.AccessDenied",
                "only polkitd may call the authentication agent",
            );
            return self.send(&r);
        }
        if member == "BeginAuthentication" {
            self.begin(m, out);
        } else {
            self.cancel(m, out);
        }
    }

    fn begin(&mut self, call: Message, out: &mut Vec<Ui>) {
        let details = match call.body.get(3) {
            Some(Value::Dict(_, _, entries)) => entries
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().unwrap_or_default().to_owned(),
                        v.as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        let identities: Vec<Identity> = call
            .body
            .get(5)
            .map(Value::items)
            .unwrap_or_default()
            .iter()
            .filter(|id| id.items().first().and_then(Value::as_str) == Some("unix-user"))
            .filter_map(|id| id.items().get(1)?.get("uid")?.as_u32())
            .map(|uid| {
                Identity::lookup(uid).unwrap_or_else(|| Identity {
                    uid,
                    name: uid.to_string(),
                    display: format!("uid {uid}"),
                })
            })
            .collect();
        if identities.is_empty() {
            let r = Message::error(
                &call,
                ERROR_FAILED,
                "no unix-user identity to authenticate as",
            );
            return self.send(&r);
        }
        let chosen = identities
            .iter()
            .position(|i| i.uid == self.own_uid)
            .unwrap_or(0);
        let id = self.next_id;
        self.next_id += 1;
        let dialog = Dialog {
            id,
            action_id: str_arg(&call, 0),
            message: str_arg(&call, 1),
            icon_name: str_arg(&call, 2),
            details,
            identities,
            chosen,
            prompt: None,
            notes: Vec::new(),
            failed: false,
            busy: true,
        };
        let cookie = str_arg(&call, 4);
        self.requests.push(Request {
            dialog,
            cookie,
            call,
            helper: None,
            answered: false,
        });
        let i = self.requests.len() - 1;
        self.start_helper(i);
        out.push(Ui::Open(self.requests[i].dialog.clone()));
    }

    fn start_helper(&mut self, i: usize) {
        let r = &mut self.requests[i];
        r.helper = None;
        r.answered = false;
        r.dialog.prompt = None;
        let user = &r.dialog.identities[r.dialog.chosen].name;
        let started = match &self.launch {
            Some(l) => Helper::start(l, user, &r.cookie)
                .map_err(|e| format!("Could not start polkit's helper: {e}")),
            None => Err("polkit-agent-helper-1 is not installed.".to_owned()),
        };
        match started {
            Ok(h) => {
                r.helper = Some(h);
                r.dialog.busy = true;
            }
            Err(e) => {
                r.dialog.notes.push(Note::Error(e));
                r.dialog.busy = false;
            }
        }
    }

    fn cancel(&mut self, call: Message, out: &mut Vec<Ui>) {
        let cookie = str_arg(&call, 0);
        match self.requests.iter().position(|r| r.cookie == cookie) {
            Some(i) => {
                self.finish(i, Err("Authentication was cancelled"), out);
                let r = Message::reply_to(&call, vec![]);
                self.send(&r);
            }
            None => {
                let r = Message::error(&call, ERROR_FAILED, "no authentication with that cookie");
                self.send(&r);
            }
        }
    }

    /// Ends request `i`: answers polkitd's call and closes the dialog.
    fn finish(&mut self, i: usize, result: Result<(), &str>, out: &mut Vec<Ui>) {
        let r = self.requests.remove(i);
        drop(r.helper);
        let reply = match result {
            Ok(()) => Message::reply_to(&r.call, vec![]),
            Err(why) => Message::error(&r.call, ERROR_CANCELLED, why),
        };
        self.send(&reply);
        out.push(Ui::Close(r.dialog.id));
    }

    fn authority_changed(&mut self, new_owner: String, out: &mut Vec<Ui>) {
        // The old polkitd is gone: its requests can no longer be answered.
        while !self.requests.is_empty() {
            self.finish(0, Err("polkitd restarted"), out);
        }
        self.authority.clear();
        if !new_owner.is_empty()
            && let Err(e) = self.register()
        {
            eprintln!("caelum-polkit: registering with the restarted polkitd: {e}");
        }
    }

    fn helper_lines(&mut self, i: usize, lines: Vec<Line>, out: &mut Vec<Ui>) {
        for line in lines {
            let r = &mut self.requests[i];
            match line {
                Line::Prompt { echo, text } => {
                    r.dialog.prompt = Some((echo, text));
                    r.dialog.busy = false;
                }
                Line::Info(t) => r.dialog.notes.push(Note::Info(t)),
                Line::Error(t) => r.dialog.notes.push(Note::Error(t)),
                Line::Success => return self.finish(i, Ok(()), out),
                Line::Failure => {
                    r.dialog.failed = true;
                    if r.answered {
                        // A wrong answer: start over at once, as polkit's own
                        // agents do, so the user can simply type again.
                        self.start_helper(i);
                    } else {
                        // The helper failed before the user answered (helper
                        // broken, account locked): wait for the user.
                        r.helper = None;
                        r.dialog.prompt = None;
                        r.dialog.busy = false;
                    }
                }
            }
        }
        out.push(Ui::Update(self.requests[i].dialog.clone()));
    }

    /// The user answered request `id`'s prompt. `answer` is wiped either way.
    /// Without a running helper (the last attempt failed before any prompt),
    /// this starts a new attempt instead.
    pub fn submit(&mut self, id: u64, answer: &mut String, out: &mut Vec<Ui>) {
        let Some(i) = self.index(id) else {
            return wipe(answer);
        };
        let r = &mut self.requests[i];
        match (&mut r.helper, &r.dialog.prompt) {
            (Some(h), Some(_)) => {
                let sent = h.answer(answer);
                r.answered = true;
                r.dialog.prompt = None;
                r.dialog.busy = true;
                if let Err(e) = sent {
                    r.dialog
                        .notes
                        .push(Note::Error(format!("Could not send the answer: {e}")));
                }
            }
            (Some(_), None) => {}
            (None, _) => {
                r.dialog.notes.clear();
                self.start_helper(i);
            }
        }
        wipe(answer);
        out.push(Ui::Update(self.requests[i].dialog.clone()));
    }

    /// The user picked identity `index` of request `id`: start over as that user.
    pub fn choose(&mut self, id: u64, index: usize, out: &mut Vec<Ui>) {
        let Some(i) = self.index(id) else { return };
        let r = &mut self.requests[i];
        if index >= r.dialog.identities.len() || index == r.dialog.chosen {
            return;
        }
        r.dialog.chosen = index;
        r.dialog.notes.clear();
        r.dialog.failed = false;
        self.start_helper(i);
        out.push(Ui::Update(self.requests[i].dialog.clone()));
    }

    /// The user closed the dialog or pressed Cancel.
    pub fn dismiss(&mut self, id: u64, out: &mut Vec<Ui>) {
        if let Some(i) = self.index(id) {
            self.finish(
                i,
                Err("Authentication dialog was dismissed by the user"),
                out,
            );
        }
    }
}

/// Overwrites a secret before its memory is reused.
pub fn wipe(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8.
    unsafe { s.as_bytes_mut() }.fill(0);
    s.clear();
}

impl Service for Agent {
    type Out = Ui;

    fn fds(&self, out: &mut Vec<PollFd>) -> Option<Duration> {
        out.push(PollFd {
            fd: self.conn.fd(),
            events: caelum_sysui::pump::POLLIN,
            revents: 0,
        });
        for r in &self.requests {
            if let Some(h) = &r.helper {
                out.push(PollFd {
                    fd: h.fd(),
                    events: caelum_sysui::pump::POLLIN,
                    revents: 0,
                });
            }
        }
        None
    }

    fn dispatch(&mut self, fds: &[PollFd], out: &mut Vec<Ui>) {
        let ready: Vec<RawFd> = fds.iter().filter(|f| readable(f)).map(|f| f.fd).collect();
        if ready.contains(&self.conn.fd()) {
            // Again until empty: re-registering (a blocking call) keeps what
            // arrives meanwhile in the connection's queue, where no poll sees it.
            loop {
                match self.conn.read_available() {
                    Ok(msgs) if msgs.is_empty() => break,
                    Ok(msgs) => {
                        for m in msgs {
                            self.handle(m, out);
                        }
                    }
                    Err(e) => {
                        out.push(Ui::Quit(format!("system bus: {e}")));
                        return;
                    }
                }
            }
        }
        for fd in ready {
            let Some(i) = self
                .requests
                .iter()
                .position(|r| r.helper.as_ref().is_some_and(|h| h.fd() == fd))
            else {
                continue;
            };
            let lines = match self.requests[i].helper.as_mut().map(Helper::read_lines) {
                Some(Ok(lines)) => lines,
                Some(Err(e)) => {
                    self.requests[i]
                        .dialog
                        .notes
                        .push(Note::Error(format!("Lost the helper: {e}")));
                    vec![Line::Failure]
                }
                None => continue,
            };
            self.helper_lines(i, lines, out);
        }
    }
}
