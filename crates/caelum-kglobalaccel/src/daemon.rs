//! The service: the session bus, the compositor's socket and
//! `caelum.toml`, in one thread that sleeps in `poll`.

use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use caelum_config::plasma::{Sources, kde_services};
use caelum_ipc::{Event, GlobalGrab, LineBuffer, Request, encode};
use caelum_sysui::bus::bus_call;
use wisp::dbus::{Connection, Message, Value};

use crate::dbus;
use crate::ini::Ini;
use crate::registry::{Effect, Registry};
use crate::table;

/// The files and the socket.
#[derive(Clone, Debug)]
pub struct Paths {
    /// `kglobalshortcutsrc`.
    pub rc: PathBuf,
    /// `kglobalshortcutsstaterc`.
    pub state: PathBuf,
    pub caelum_toml: PathBuf,
    /// The compositor's IPC socket.
    pub socket: PathBuf,
}

impl Paths {
    pub fn from_env() -> Paths {
        Paths {
            rc: caelum_config::paths::config_home().join("kglobalshortcutsrc"),
            state: caelum_config::paths::state_home().join("kglobalshortcutsstaterc"),
            caelum_toml: caelum_config::paths::config_file(),
            socket: caelum_config::paths::ipc_socket(),
        }
    }
}

/// kglobalacceld's write delay.
const SAVE_DELAY: Duration = Duration::from_millis(500);
/// An installation writes many files: they are read once it has been quiet
/// for this long.
const INSTALL: Duration = Duration::from_millis(700);
const RETRY: Duration = Duration::from_secs(1);
/// The first wait for a compositor that is not up yet, doubled up to
/// [`RETRY`]: at login this service starts beside it.
const FIRST_RETRY: Duration = Duration::from_millis(50);

struct Link {
    stream: UnixStream,
    lines: LineBuffer,
}

pub struct Daemon {
    pub reg: Registry,
    bus: Connection,
    link: Option<Link>,
    paths: Paths,
    src: Sources,
    /// The grabs the compositor has.
    sent: Option<Vec<GlobalGrab>>,
    save_at: Option<Instant>,
    retry_at: Instant,
    retry: Duration,
    inotify: Option<OwnedFd>,
    watching: bool,
    /// The watches on the directories of desktop files.
    apps: Vec<i32>,
    /// Applications were installed or removed: when to look.
    scan_at: Option<Instant>,
}

fn inotify() -> Option<OwnedFd> {
    // SAFETY: plain syscall; a non-negative result is a new descriptor we own.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    // SAFETY: `fd` was just returned by inotify_init1 and is owned by nobody else.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Watches `dir` for files written, moved, linked or deleted.
fn add_watch(fd: &OwnedFd, dir: &Path) -> Option<i32> {
    let c = CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mask = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_CREATE
        | libc::IN_DELETE;
    // SAFETY: valid descriptor and NUL-terminated path.
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask) };
    (wd >= 0).then_some(wd)
}

impl Daemon {
    /// Loads the files, owns `org.kde.kglobalaccel` on the bus at
    /// `bus_address` (fails if another program has it: Plasma's KWin).
    pub fn start(paths: Paths, src: Sources, bus_address: &str) -> Result<Daemon, String> {
        let mut reg = Registry::new(src.clone());
        let rc = Ini::open(&paths.rc).map_err(|e| format!("{}: {e}", paths.rc.display()))?;
        let state =
            Ini::open(&paths.state).map_err(|e| format!("{}: {e}", paths.state.display()))?;
        reg.load(&rc, &state, &kde_services(&src));
        match table::load(&paths.caelum_toml) {
            Ok(t) => reg.set_table(t),
            Err(e) => tracing_warn(&format!("caelum.toml: {e}")),
        }
        let mut bus = Connection::open(bus_address).map_err(|e| format!("session bus: {e}"))?;
        // DBUS_NAME_FLAG_DO_NOT_QUEUE: never wait behind another daemon.
        let r = bus
            .call(
                bus_call("RequestName", vec![Value::str(dbus::NAME), Value::U32(4)]),
                Duration::from_secs(5),
            )
            .map_err(|e| format!("RequestName: {e}"))?;
        match r.body.first().and_then(Value::as_u32) {
            Some(1 | 4) => {}
            other => {
                return Err(format!(
                    "{} is owned by another program (reply {other:?})",
                    dbus::NAME
                ));
            }
        }
        let mut d = Daemon {
            reg,
            bus,
            link: None,
            paths,
            src,
            sent: None,
            save_at: None,
            retry_at: Instant::now(),
            retry: FIRST_RETRY,
            inotify: inotify(),
            watching: false,
            apps: Vec::new(),
            scan_at: None,
        };
        d.watch();
        d.watch_apps();
        d.connect();
        d.after_change();
        // Applications register again as soon as the name is taken, and
        // wait for the answer: calls that came in with `RequestName`'s
        // reply are read already, so no poll would tell of them.
        d.bus_ready().map_err(|e| format!("session bus: {e}"))?;
        Ok(d)
    }

    pub fn unique_name(&self) -> &str {
        &self.bus.unique_name
    }

    fn watch(&mut self) {
        let (Some(fd), Some(dir)) = (&self.inotify, self.paths.caelum_toml.parent()) else {
            return;
        };
        self.watching = add_watch(fd, dir).is_some();
    }

    /// Watches where applications put their desktop files.
    fn watch_apps(&mut self) {
        let Some(fd) = &self.inotify else { return };
        let dirs = self.src.data_dirs().into_iter();
        self.apps = dirs
            .flat_map(|d| [d.join("applications"), d.join("kglobalaccel")])
            .filter_map(|d| add_watch(fd, &d))
            .collect();
    }

    /// Applications were installed or removed.
    fn scan_apps(&mut self) {
        self.scan_at = None;
        if self.save_at.is_some() {
            self.save();
        }
        if let (Ok(rc), Ok(state)) = (Ini::open(&self.paths.rc), Ini::open(&self.paths.state)) {
            let services = kde_services(&self.src);
            self.reg.refresh_services(&services, &rc, &state);
        }
    }

    fn connect(&mut self) {
        self.retry_at = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(RETRY);
        let Ok(stream) = UnixStream::connect(&self.paths.socket) else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        self.link = Some(Link {
            stream,
            lines: LineBuffer::default(),
        });
        self.retry = FIRST_RETRY;
        self.sent = None;
    }

    fn send(&mut self, req: &Request) {
        let Some(link) = &mut self.link else { return };
        let bytes = encode(req);
        // A full socket waits briefly; the compositor reads promptly.
        let _ = link.stream.set_nonblocking(false);
        let _ = link.stream.set_write_timeout(Some(Duration::from_secs(1)));
        let ok = link.stream.write_all(&bytes).is_ok();
        let _ = link.stream.set_nonblocking(true);
        if !ok {
            self.lost();
        }
    }

    /// The compositor went away: everything held is released (R1).
    fn lost(&mut self) {
        self.link = None;
        self.sent = None;
        self.reg.release_all();
    }

    /// Sends what a change produced: signals, grabs, edits, a later save.
    fn after_change(&mut self) {
        for e in std::mem::take(&mut self.reg.effects) {
            match e {
                Effect::Signal {
                    component,
                    name,
                    phase,
                    time_ms,
                } => {
                    let _ = self
                        .bus
                        .send(&dbus::key_signal(&component, &name, phase, time_ms));
                }
                Effect::Run(action) => self.send(&Request::RunAction { action }),
                Effect::SetCaelumKeys { owner, keys } => {
                    match table::save_keys(&self.paths.caelum_toml, &self.reg, &owner, &keys) {
                        Ok(()) => self.send(&Request::ReloadConfig),
                        Err(e) => tracing_warn(&format!("caelum.toml: {e}")),
                    }
                }
            }
        }
        if self.reg.dirty && self.save_at.is_none() {
            self.save_at = Some(Instant::now() + SAVE_DELAY);
        }
        if self.link.is_some() {
            let grabs = self.reg.grabs();
            if self.sent.as_ref() != Some(&grabs) {
                self.send(&Request::SetGlobalShortcuts {
                    grabs: grabs.clone(),
                });
                if self.link.is_some() {
                    self.sent = Some(grabs);
                }
            }
        }
        // Released signals from a lost link.
        if !self.reg.effects.is_empty() {
            self.after_change();
        }
    }

    /// Writes the files now (kglobalacceld's `writeSettings`), over what
    /// is on disk so groups of other programs stay.
    pub fn save(&mut self) {
        self.save_at = None;
        let (mut rc, mut state) = match (Ini::open(&self.paths.rc), Ini::open(&self.paths.state)) {
            (Ok(r), Ok(s)) => (r, s),
            _ => return tracing_warn("cannot read the shortcut files to update them"),
        };
        self.reg.save(&mut rc, &mut state);
        for (ini, path) in [(&rc, &self.paths.rc), (&state, &self.paths.state)] {
            if let Err(e) = ini.save(path) {
                tracing_warn(&format!("{}: {e}", path.display()));
            }
        }
    }

    fn reload_table(&mut self) {
        match table::load(&self.paths.caelum_toml) {
            Ok(t) => self.reg.set_table(t),
            Err(e) => tracing_warn(&format!("caelum.toml: {e}")),
        }
    }

    /// Answers the calls that have arrived.
    fn bus_ready(&mut self) -> io::Result<()> {
        for m in self.bus.read_available()? {
            for reply in dbus::handle(&mut self.reg, &m) {
                let _ = self.bus.send(&reply);
            }
            self.after_change();
        }
        Ok(())
    }

    /// Waits up to `timeout` and handles what arrived. `Err`: the bus is gone.
    pub fn step(&mut self, timeout: Duration, extra: Option<RawFd>) -> io::Result<bool> {
        let now = Instant::now();
        let mut wait = timeout;
        for at in [self.save_at, self.scan_at].into_iter().flatten() {
            wait = wait.min(at.saturating_duration_since(now));
        }
        if self.link.is_none() || !self.watching {
            wait = wait.min(self.retry_at.saturating_duration_since(now));
        }
        let mut fds = vec![libc::pollfd {
            fd: self.bus.fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let link_fd = self.link.as_ref().map(|l| l.stream.as_raw_fd());
        let ino_fd = self.inotify.as_ref().map(AsRawFd::as_raw_fd);
        for fd in [link_fd, ino_fd, extra].into_iter().flatten() {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let ms = wait.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `fds` is a valid array of pollfd for the call's duration.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(true)
            } else {
                Err(e)
            };
        }
        let ready = |fd: Option<RawFd>| {
            fd.is_some_and(|fd| fds.iter().any(|p| p.fd == fd && p.revents != 0))
        };
        if fds[0].revents != 0 {
            self.bus_ready()?;
        }
        if ready(link_fd) {
            self.read_link();
            self.after_change();
        }
        if ready(ino_fd) && self.config_touched() {
            self.reload_table();
            self.after_change();
        }
        let now = Instant::now();
        if self.scan_at.is_some_and(|at| at <= now) {
            self.scan_apps();
            self.after_change();
        }
        if self.save_at.is_some_and(|at| at <= now) {
            self.save();
        }
        if now >= self.retry_at {
            self.retry_at = now + RETRY;
            if self.link.is_none() {
                self.connect();
                self.after_change();
            }
            if !self.watching {
                self.watch();
                if self.watching {
                    self.reload_table();
                    self.after_change();
                }
            }
        }
        Ok(true)
    }

    fn read_link(&mut self) {
        let mut events = Vec::new();
        let mut closed = false;
        if let Some(link) = &mut self.link {
            let mut buf = [0u8; 8192];
            loop {
                match link.stream.read(&mut buf) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => link.lines.push(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            while let Some(m) = link.lines.pop::<Event>() {
                if let Ok(ev) = m {
                    events.push(ev);
                }
            }
            closed |= link.lines.overflowed();
        }
        for ev in events {
            if let Event::GlobalShortcut { id, phase, time_ms } = ev {
                self.reg.key_event(id, phase, time_ms);
            }
        }
        if closed {
            self.lost();
        }
    }

    /// Drains the inotify queue; whether `caelum.toml` changed. A desktop
    /// file that did sets `scan_at`.
    fn config_touched(&mut self) -> bool {
        let Some(fd) = &self.inotify else {
            return false;
        };
        let name = self
            .paths
            .caelum_toml
            .file_name()
            .map(|n| n.as_encoded_bytes().to_vec())
            .unwrap_or_default();
        let mut hit = false;
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: reads into a buffer we own, of the length given.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            while off + header <= n as usize {
                // SAFETY: the kernel wrote a whole event header at `off`.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast()) };
                let start = off + header;
                let end = (start + ev.len as usize).min(n as usize);
                let raw = &buf[start..end];
                let evname = raw.split(|&b| b == 0).next().unwrap_or(&[]);
                if self.apps.contains(&ev.wd) {
                    if evname.ends_with(b".desktop") {
                        self.scan_at = Some(Instant::now() + INSTALL);
                    }
                } else {
                    hit |= evname == name.as_slice();
                    if ev.mask & libc::IN_IGNORED != 0 {
                        self.watching = false;
                    }
                }
                off = end;
            }
        }
        hit
    }

    /// Before exiting: a pending save is written, held keys released.
    pub fn finish(&mut self) {
        self.reg.release_all();
        for e in std::mem::take(&mut self.reg.effects) {
            if let Effect::Signal {
                component,
                name,
                phase,
                time_ms,
            } = e
            {
                let _ = self
                    .bus
                    .send(&dbus::key_signal(&component, &name, phase, time_ms));
            }
        }
        if self.save_at.is_some() || self.reg.dirty {
            self.save();
        }
    }

    /// Sends a message on the daemon's bus connection (tests).
    pub fn bus_send(&mut self, m: &Message) -> io::Result<u32> {
        self.bus.send(m)
    }
}

/// Logs to stderr (the journal under systemd).
pub fn tracing_warn(msg: &str) {
    eprintln!("caelum-kglobalaccel: {msg}");
}
