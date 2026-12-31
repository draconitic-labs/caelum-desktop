//! `org.freedesktop.impl.portal.Clipboard`: the clipboard of RemoteDesktop
//! sessions.
//!
//! As in xdg-desktop-portal-kde, the portal is a data-control client
//! (`ext_data_control_v1`) of the compositor: offers become
//! `SelectionOwnerChanged`, `SelectionRead` hands out a pipe whose other
//! end goes to the offer, `SetSelection` makes a source, and each request
//! for its data becomes `SelectionTransfer` until `SelectionWrite` hands the
//! app the fd. Data goes straight from one end to the other; the portal
//! copies nothing. Unlike KDE's:
//!
//! - the data-control connection exists only while a started session has
//!   the clipboard, so copies made while nobody is connected never reach
//!   the portal, and it is made only to the compositor the portal serves
//!   (the Wayland socket's peer is the IPC socket's);
//! - a transfer belongs to its session: another session cannot take it;
//! - the portal closes its copy of a transfer's fd when it hands it over,
//!   so the reader sees the end as soon as the app closes its copy (or
//!   dies); one nobody picks up closes after [`UNCLAIMED`], and a session's
//!   end closes its own (`closeWhere_nodup`, `session_end_clears`).

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wisp::dbus::{Message, Value};

use super::{PORTAL_PATH, Portal, arg_str};

pub const CLIPBOARD: &str = "org.freedesktop.impl.portal.Clipboard";
pub const CLIPBOARD_VERSION: u32 = 1;
/// A transfer no app picks up within this is closed: its reader sees the end.
pub const UNCLAIMED: Duration = Duration::from_secs(60);

pub(super) const INTROSPECTION: &str = r#" <interface name="org.freedesktop.impl.portal.Clipboard">
  <method name="RequestClipboard"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/></method>
  <method name="SetSelection"><arg type="o" name="session_handle" direction="in"/><arg type="a{sv}" name="options" direction="in"/></method>
  <method name="SelectionWrite"><arg type="o" name="session_handle" direction="in"/><arg type="u" name="serial" direction="in"/><arg type="h" name="fd" direction="out"/></method>
  <method name="SelectionWriteDone"><arg type="o" name="session_handle" direction="in"/><arg type="u" name="serial" direction="in"/><arg type="b" name="success" direction="in"/></method>
  <method name="SelectionRead"><arg type="o" name="session_handle" direction="in"/><arg type="s" name="mime_type" direction="in"/><arg type="h" name="fd" direction="out"/></method>
  <signal name="SelectionOwnerChanged"><arg type="o" name="session_handle"/><arg type="a{sv}" name="options"/></signal>
  <signal name="SelectionTransfer"><arg type="o" name="session_handle"/><arg type="s" name="mime_type"/><arg type="u" name="serial"/></signal>
  <property name="version" type="u" access="read"/>
 </interface>
"#;

pub(super) fn is_method(member: &str) -> bool {
    matches!(
        member,
        "RequestClipboard"
            | "SetSelection"
            | "SelectionWrite"
            | "SelectionWriteDone"
            | "SelectionRead"
    )
}

pub(super) fn properties() -> Vec<(&'static str, Value)> {
    vec![("version", Value::U32(CLIPBOARD_VERSION))]
}

/// What the data-control objects reported during a dispatch.
pub(super) enum Note {
    /// The selection changed.
    Selection,
    /// The compositor asks source `source` for its data as `mime` into `fd`.
    Send {
        source: ObjectId,
        mime: String,
        fd: OwnedFd,
    },
    /// Source `source` is no longer the selection.
    Cancelled(ObjectId),
}

/// The state the Wayland events update.
#[derive(Default)]
pub(super) struct State {
    /// Mime types of each live offer.
    offers: HashMap<ObjectId, Vec<String>>,
    current: Option<ExtDataControlOfferV1>,
    notes: Vec<Note>,
    /// The compositor withdrew the data-control device.
    finished: bool,
}

/// A request for our selection's data that no app has picked up yet.
struct Transfer {
    serial: u32,
    session: String,
    fd: OwnedFd,
    since: Instant,
}

/// The portal's data-control connection.
pub(super) struct Board {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    /// Our selection and the session it belongs to.
    source: Option<(ExtDataControlSourceV1, String)>,
    transfers: Vec<Transfer>,
    next_serial: u32,
}

fn wl_err(e: impl std::fmt::Display) -> String {
    format!("Wayland: {e}")
}

/// The process at the other end of a Unix socket.
pub(super) fn peer_pid(fd: RawFd) -> Option<i32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` describe a writable ucred of the right size.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some(cred.pid)
}

/// The socket `WAYLAND_DISPLAY` names (relative to `XDG_RUNTIME_DIR`).
pub fn wayland_socket() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let display = PathBuf::from(display);
    if display.is_absolute() {
        return Some(display);
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display))
}

impl Board {
    /// Connects to the Wayland socket at `path`, if process `compositor`
    /// serves it, and binds data control on its seat.
    pub(super) fn open(path: &Path, compositor: i32) -> Result<Board, String> {
        let stream = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if peer_pid(stream.as_raw_fd()) != Some(compositor) {
            return Err(format!("{} is another compositor's", path.display()));
        }
        let conn = Connection::from_socket(stream).map_err(wl_err)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(wl_err)?;
        let qh = queue.handle();
        let seat: WlSeat = globals.bind(&qh, 1..=1, ()).map_err(wl_err)?;
        let manager: ExtDataControlManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("no ext_data_control_manager_v1: {e}"))?;
        let device = manager.get_data_device(&seat, &qh, ());
        let mut state = State::default();
        // The device's first events: the selection as it is now (Start's
        // caller tells the session itself, after its answer).
        queue.roundtrip(&mut state).map_err(wl_err)?;
        state.notes.clear();
        Ok(Board {
            conn,
            queue,
            state,
            manager,
            device,
            source: None,
            transfers: Vec::new(),
            next_serial: 0,
        })
    }

    pub(super) fn fd(&self) -> RawFd {
        self.conn.backend().poll_fd().as_raw_fd()
    }

    /// Reads and handles what arrived; the notes for the portal. An error
    /// means the connection is gone.
    pub(super) fn dispatch(&mut self) -> Result<Vec<Note>, String> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(wl_err(e)),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(wl_err)?;
        if self.state.finished {
            return Err("the compositor withdrew data control".into());
        }
        Ok(std::mem::take(&mut self.state.notes))
    }

    /// The current selection's mime types (none when it is empty).
    pub(super) fn mime_types(&self) -> Vec<String> {
        self.state
            .current
            .as_ref()
            .and_then(|o| self.state.offers.get(&o.id()))
            .cloned()
            .unwrap_or_default()
    }

    /// The session whose selection is current, if it is ours.
    pub(super) fn owner(&self) -> Option<&str> {
        self.source.as_ref().map(|(_, s)| s.as_str())
    }

    /// `SelectionRead`: the read end of a pipe the selection's owner writes
    /// `mime` into.
    pub(super) fn read(&mut self, mime: &str) -> Result<OwnedFd, String> {
        let offer = self
            .state
            .current
            .as_ref()
            .filter(|o| {
                self.state
                    .offers
                    .get(&o.id())
                    .is_some_and(|m| m.iter().any(|t| t == mime))
            })
            .ok_or_else(|| format!("the clipboard does not offer {mime}"))?;
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe2 writes.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(format!("pipe: {}", io::Error::last_os_error()));
        }
        // SAFETY: pipe2 succeeded; both are new descriptors owned here.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // The request carries a duplicate of `w`; ours closes on return.
        offer.receive(mime.to_owned(), w.as_fd());
        self.conn.flush().map_err(wl_err)?;
        Ok(r)
    }

    /// `SetSelection`: session `session` owns the selection with `mimes`;
    /// none clears it.
    pub(super) fn set(&mut self, session: &str, mimes: &[String]) -> Result<(), String> {
        let qh: QueueHandle<State> = self.queue.handle();
        let source = (!mimes.is_empty()).then(|| {
            let source = self.manager.create_data_source(&qh, ());
            for m in mimes {
                source.offer(m.clone());
            }
            source
        });
        self.device.set_selection(source.as_ref());
        if let Some((old, _)) = self.source.take() {
            old.destroy();
        }
        self.source = source.map(|s| (s, session.to_owned()));
        self.conn.flush().map_err(wl_err)
    }

    /// A request for source `source`'s data: a serial for
    /// `SelectionTransfer` and the session to tell, or `None` (the fd
    /// closes) when it is not our selection any more.
    pub(super) fn transfer(&mut self, source: &ObjectId, fd: OwnedFd) -> Option<(String, u32)> {
        let session = self
            .source
            .as_ref()
            .filter(|(s, _)| &s.id() == source)
            .map(|(_, session)| session.clone())?;
        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        self.transfers.push(Transfer {
            serial,
            session: session.clone(),
            fd,
            since: Instant::now(),
        });
        Some((session, serial))
    }

    /// Our source `source` was replaced by another client's selection.
    pub(super) fn cancelled(&mut self, source: &ObjectId) {
        if self.source.as_ref().is_some_and(|(s, _)| &s.id() == source)
            && let Some((s, _)) = self.source.take()
        {
            s.destroy();
            let _ = self.conn.flush();
        }
    }

    /// `SelectionWrite`: transfer `serial` of `session`, handed over (the
    /// portal keeps no copy).
    pub(super) fn take(&mut self, session: &str, serial: u32) -> Option<OwnedFd> {
        let i = self
            .transfers
            .iter()
            .position(|t| t.serial == serial && t.session == session)?;
        Some(self.transfers.remove(i).fd)
    }

    /// A session ended: its transfers close, and its selection with it
    /// (nobody is left to give the data).
    pub(super) fn session_gone(&mut self, session: &str) {
        self.transfers.retain(|t| t.session != session);
        if self.owner() == Some(session) {
            let _ = self.set(session, &[]);
        }
    }

    /// When the oldest unclaimed transfer expires.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.transfers.iter().map(|t| t.since + UNCLAIMED).min()
    }

    /// Closes the transfers nobody picked up in time.
    pub(super) fn expire(&mut self, now: Instant) {
        self.transfers.retain(|t| t.since + UNCLAIMED > now);
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut State,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut State,
        _: &WlSeat,
        _: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for State {
    fn event(
        _: &mut State,
        _: &ExtDataControlManagerV1,
        _: <ExtDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut State,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        use ext_data_control_device_v1::Event;
        match event {
            Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            Event::Selection { id } => {
                if let Some(old) = state.current.take() {
                    state.offers.remove(&old.id());
                    old.destroy();
                }
                state.current = id;
                state.notes.push(Note::Selection);
            }
            // Only the clipboard is shared, as in KDE's backend.
            Event::PrimarySelection { id: Some(o) } => {
                state.offers.remove(&o.id());
                o.destroy();
            }
            Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for State {
    fn event(
        state: &mut State,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            let types = state.offers.entry(offer.id()).or_default();
            if !types.contains(&mime_type) {
                types.push(mime_type);
            }
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for State {
    fn event(
        state: &mut State,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        use ext_data_control_source_v1::Event;
        match event {
            Event::Send { mime_type, fd } => state.notes.push(Note::Send {
                source: source.id(),
                mime: mime_type,
                fd,
            }),
            Event::Cancelled => state.notes.push(Note::Cancelled(source.id())),
            _ => {}
        }
    }
}

const INVALID: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const FAILED: &str = "org.freedesktop.DBus.Error.Failed";

impl Portal {
    /// A session that asked for the clipboard and has it.
    fn cb_enabled(&self, session: &str) -> bool {
        self.board.is_some()
            && self.sessions.iter().any(|s| {
                s.path == session && s.started && s.remote.as_ref().is_some_and(|r| r.clipboard_on)
            })
    }

    /// Opens the data-control connection to `compositor` (the process
    /// answering the IPC socket) if it is not open; whether it is.
    pub(super) fn cb_open(&mut self, compositor: Option<i32>) -> bool {
        if self.board.is_none() {
            let opened = match (&self.wayland, compositor) {
                (Some(path), Some(pid)) => Board::open(path, pid),
                _ => Err("no Wayland display".into()),
            };
            match opened {
                Ok(b) => self.board = Some(b),
                Err(e) => eprintln!("caelum-portal: clipboard: {e}"),
            }
        }
        self.board.is_some()
    }

    /// Session `path` is gone: its transfers and selection end, and the
    /// connection closes with the last clipboard session.
    pub(super) fn cb_session_gone(&mut self, path: &str) {
        if let Some(b) = self.board.as_mut() {
            b.session_gone(path);
        }
        let any = self
            .sessions
            .iter()
            .any(|s| s.remote.as_ref().is_some_and(|r| r.clipboard_on));
        if !any {
            self.board = None;
        }
    }

    pub(super) fn cb_fd(&self) -> Option<RawFd> {
        self.board.as_ref().map(Board::fd)
    }

    pub(super) fn cb_deadline(&self) -> Option<Instant> {
        self.board.as_ref().and_then(Board::deadline)
    }

    pub(super) fn cb_expire(&mut self, now: Instant) {
        if let Some(b) = self.board.as_mut() {
            b.expire(now);
        }
    }

    /// `SelectionOwnerChanged` to every clipboard session, or to `only`.
    pub(super) fn cb_owner_changed(&mut self, only: Option<&str>) {
        let Some(b) = &self.board else { return };
        let mimes = Value::Array(
            "s".into(),
            b.mime_types().into_iter().map(Value::str).collect(),
        );
        let owner = b.owner().map(str::to_owned);
        let sessions: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.started && s.remote.as_ref().is_some_and(|r| r.clipboard_on))
            .map(|s| s.path.clone())
            .filter(|p| only.is_none_or(|o| o == p))
            .collect();
        for s in sessions {
            let options = Value::dict_sv(vec![
                ("mime_types", mimes.clone()),
                (
                    "session_is_owner",
                    Value::Bool(owner.as_deref() == Some(s.as_str())),
                ),
            ]);
            let m = Message::signal(
                PORTAL_PATH,
                CLIPBOARD,
                "SelectionOwnerChanged",
                vec![Value::Path(s), options],
            );
            self.send(&m);
        }
    }

    /// The data-control connection is readable.
    pub(super) fn cb_dispatch(&mut self) {
        let Some(b) = self.board.as_mut() else { return };
        let notes = match b.dispatch() {
            Ok(notes) => notes,
            Err(e) => {
                eprintln!("caelum-portal: clipboard: {e}");
                self.board = None;
                return;
            }
        };
        // Cancellations first: an owner change read with them reflects them.
        let mut changed = false;
        let mut sends = Vec::new();
        for n in notes {
            match n {
                Note::Cancelled(source) => b.cancelled(&source),
                Note::Selection => changed = true,
                Note::Send { source, mime, fd } => {
                    if let Some((session, serial)) = b.transfer(&source, fd) {
                        sends.push((session, mime, serial));
                    }
                }
            }
        }
        if changed {
            self.cb_owner_changed(None);
        }
        for (session, mime, serial) in sends {
            let m = Message::signal(
                PORTAL_PATH,
                CLIPBOARD,
                "SelectionTransfer",
                vec![Value::Path(session), Value::str(mime), Value::U32(serial)],
            );
            self.send(&m);
        }
    }

    /// A method of the Clipboard interface.
    pub(super) fn cb_call(&mut self, call: Message) {
        let member = call.member.clone().unwrap_or_default();
        let session = arg_str(&call, 0);
        if member == "RequestClipboard" {
            // Before Start, on a remote-desktop session (the frontend
            // checks both too); anything else is ignored, as in KDE's.
            if let Some(r) = self
                .session(&session)
                .filter(|s| !s.started)
                .and_then(|s| s.remote.as_mut())
            {
                r.clipboard = true;
            }
            return self.send(&Message::reply_to(&call, vec![]));
        }
        if !self.cb_enabled(&session) {
            let r = Message::error(&call, INVALID, "Not a clipboard enabled session");
            return self.send(&r);
        }
        let fd = match member.as_str() {
            "SetSelection" => {
                let mimes: Vec<String> = match call.body.get(1).and_then(|o| o.get("mime_types")) {
                    Some(Value::Array(_, items)) => items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                    _ => Vec::new(),
                };
                let set = self.board.as_mut().map(|b| b.set(&session, &mimes));
                if let Some(Err(e)) = set {
                    return self.send(&Message::error(&call, FAILED, &e));
                }
                None
            }
            "SelectionWriteDone" => {
                // Handed over already, unless the app never asked for it.
                let serial = call.body.get(1).and_then(Value::as_u32).unwrap_or(u32::MAX);
                drop(self.board.as_mut().and_then(|b| b.take(&session, serial)));
                None
            }
            "SelectionWrite" => {
                let serial = call.body.get(1).and_then(Value::as_u32).unwrap_or(u32::MAX);
                match self.board.as_mut().and_then(|b| b.take(&session, serial)) {
                    Some(fd) => Some(fd),
                    None => {
                        let r =
                            Message::error(&call, INVALID, "No pending transfer with this serial");
                        return self.send(&r);
                    }
                }
            }
            "SelectionRead" => {
                let mime = arg_str(&call, 1);
                match self.board.as_mut().map(|b| b.read(&mime)) {
                    Some(Ok(fd)) => Some(fd),
                    Some(Err(e)) => return self.send(&Message::error(&call, INVALID, &e)),
                    None => return self.send(&Message::error(&call, FAILED, "no clipboard")),
                }
            }
            _ => return self.send(&caelum_sysui::bus::unknown_method(&call)),
        };
        match fd {
            Some(fd) => {
                let reply = Message::reply_to(&call, vec![Value::U32(0)]);
                if let Err(e) = self.conn.send_with_fds(&reply, "h", &[fd.as_raw_fd()]) {
                    eprintln!("caelum-portal: {member}: {e}");
                }
                // Ours closes here; the app holds the one it was sent.
            }
            None => self.send(&Message::reply_to(&call, vec![])),
        }
    }
}
