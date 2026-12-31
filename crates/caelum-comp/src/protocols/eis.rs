//! The EIS server: libei senders put input into the seat. There are two ways in.
//!
//! * **Xwayland's.** Xwayland turns an X11 client's XTEST requests
//!   (`xdotool`, python-xlib) into a libei context named after the client
//!   and connects to `$LIBEI_SOCKET`. As in KWin, that is
//!   `/proc/self/fd/N`, an `O_PATH` fd to a socket that is unlinked as soon
//!   as the fd exists. Only Xwayland and what it forks can reach the
//!   socket, and a peer must also be our Xwayland child. Names in
//!   `input.remote.xwayland_no_prompt_apps` (imported from kwinrc) connect
//!   at once. Any other name waits for the user's answer in
//!   `caelum-portal --input-prompt NAME`.
//! * **The portal's.** For `ConnectToEIS`, the portal's remote-desktop
//!   session announces its next connect on its IPC connection
//!   ([`State::remote_expect_eis`]). A connection to `caelum-<display>.eis`
//!   is accepted only from a process with such an announcement, and it
//!   lives no longer than the IPC connection that made it.
//!
//! The devices are KWin's: a relative pointer, an absolute pointer with one
//! region per output in global logical coordinates, a keyboard carrying the
//! current keymap, and a text device for keysyms and UTF-8. Events go
//! through `remote.rs`, so shortcuts, focus and the key merge behave as
//! for the hardware.

use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use reis::calloop::{EisRequestSource, EisRequestSourceEvent};
use reis::eis;
use reis::enumflags2::BitFlags;
use reis::request::{Connection, Device, DeviceCapability, EisRequest, Seat};
use smithay::input::keyboard::KeymapFile;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction, RegistrationToken};
use smithay::utils::Point;

use super::remote::Source;
use crate::state::State;

/// The exit status of `caelum-portal --input-prompt` that means "always
/// allow apps claiming to be this name"; 0 allows once.
pub const PROMPT_ALWAYS: i32 = 10;

/// What may connect through which way.
#[derive(Debug, Clone, PartialEq)]
enum Door {
    /// An X11 client through Xwayland, by the name Xwayland gives it.
    Xwayland,
    /// A portal remote-desktop session: the IPC connection that holds its
    /// grant, and the devices granted (1 keyboard, 2 pointer, 4 touch).
    Portal { grant: u64, devices: u32 },
}

/// One connected libei sender.
#[derive(Debug)]
struct Client {
    id: u64,
    door: Door,
    /// The key and button source (`remote.rs`).
    source: Source,
    token: Option<RegistrationToken>,
    connection: Option<Connection>,
    seat: Option<Seat>,
    /// Capabilities the client bound on the seat.
    bound: BitFlags<DeviceCapability>,
    pointer: Option<Device>,
    absolute: Option<Device>,
    keyboard: Option<Device>,
    text: Option<Device>,
    touch: Option<Device>,
}

/// A prompt waiting for the user, and the clients waiting on it.
#[derive(Debug)]
struct Prompt {
    name: String,
    child: Child,
    waiting: Vec<u64>,
}

/// The EIS server's state (`Remote::eis`).
#[derive(Debug, Default)]
pub struct Eis {
    /// `O_PATH` fd to Xwayland's socket (already unlinked).
    xwayland_socket: Option<OwnedFd>,
    /// The portal's socket, once a session asked for EIS.
    portal_socket: Option<PathBuf>,
    clients: Vec<Client>,
    prompts: Vec<Prompt>,
    /// Announced connects: peer pid → (grant, devices).
    expects: Vec<(i32, u64, u32)>,
    next_id: u64,
}

impl Drop for Eis {
    fn drop(&mut self) {
        if let Some(p) = &self.portal_socket {
            let _ = std::fs::remove_file(p);
        }
        // A prompt still open when the compositor exits has no one to answer.
        for p in &mut self.prompts {
            let _ = p.child.kill();
            let _ = p.child.wait();
        }
    }
}

/// The pid of a Unix socket's peer.
pub fn peer_pid(fd: RawFd) -> Option<i32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of the sizes given.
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

/// Whether `pid` is an Xwayland this compositor started.
fn is_our_xwayland(pid: i32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if comm.trim_end() != "Xwayland" {
        return false;
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let ppid = status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|v| v.trim().parse::<u32>().ok());
    ppid == Some(std::process::id())
}

/// Binds a listening socket at `path`, replacing a stale one.
fn bind(path: &Path) -> io::Result<UnixListener> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

impl State {
    /// `LIBEI_SOCKET` for an Xwayland about to start, and the fd to keep
    /// open (and then drop) around the spawn: a copy of the `O_PATH` fd
    /// that the child inherits.
    pub fn eis_xwayland_env(&mut self) -> Option<(String, OwnedFd)> {
        if self.protocols.remote.eis.xwayland_socket.is_none() {
            match self.eis_bind_xwayland() {
                Ok(fd) => self.protocols.remote.eis.xwayland_socket = Some(fd),
                Err(e) => {
                    tracing::warn!("EIS socket for Xwayland: {e}");
                    return None;
                }
            }
        }
        let fd = self.protocols.remote.eis.xwayland_socket.as_ref()?;
        // SAFETY: dup of a valid fd; the copy has no FD_CLOEXEC, so the
        // child inherits it. The caller drops it right after the spawn,
        // and the compositor forks nothing else in between.
        let copy = unsafe { libc::dup(fd.as_raw_fd()) };
        if copy < 0 {
            tracing::warn!("EIS socket for Xwayland: {}", io::Error::last_os_error());
            return None;
        }
        // SAFETY: `copy` is a new fd owned by nobody else.
        let copy = unsafe { OwnedFd::from_raw_fd(copy) };
        Some((format!("/proc/self/fd/{}", copy.as_raw_fd()), copy))
    }

    fn eis_bind_xwayland(&mut self) -> io::Result<OwnedFd> {
        let dir = caelum_config::paths::runtime_dir();
        let path = dir.join(format!("caelum-xwayland-eis.{}", std::process::id()));
        let listener = bind(&path)?;
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: a valid C string; the result is checked.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        let removed = std::fs::remove_file(&path);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new fd owned by nobody else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        removed?;
        self.eis_listen(listener, true)?;
        Ok(fd)
    }

    /// The portal's EIS socket, bound on first use.
    fn eis_portal_socket(&mut self) -> Result<PathBuf, String> {
        if let Some(p) = &self.protocols.remote.eis.portal_socket {
            return Ok(p.clone());
        }
        let path = self.ipc.path().with_extension("eis");
        let listener = bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.eis_listen(listener, false)
            .map_err(|e| format!("EIS listener: {e}"))?;
        self.protocols.remote.eis.portal_socket = Some(path.clone());
        Ok(path)
    }

    fn eis_listen(&mut self, listener: UnixListener, xwayland: bool) -> io::Result<()> {
        let source = Generic::new(listener, Interest::READ, Mode::Level);
        self.loop_handle
            .insert_source(source, move |_, listener, state| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => state.eis_accept(stream, xwayland),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            tracing::warn!("EIS accept: {e}");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(())
    }

    fn eis_accept(&mut self, stream: UnixStream, xwayland: bool) {
        let Some(pid) = peer_pid(stream.as_raw_fd()) else {
            return;
        };
        let door = if xwayland {
            if !is_our_xwayland(pid) {
                tracing::info!(pid, "EIS: refused a peer that is not our Xwayland");
                return;
            }
            Door::Xwayland
        } else {
            let eis = &mut self.protocols.remote.eis;
            let Some(i) = eis.expects.iter().position(|e| e.0 == pid) else {
                tracing::info!(pid, "EIS: refused an unannounced connection");
                return;
            };
            let (_, grant, devices) = eis.expects.remove(i);
            Door::Portal { grant, devices }
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let context = match eis::Context::new(stream) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("EIS context: {e}");
                return;
            }
        };
        let source = self.remote_new_source();
        let eis = &mut self.protocols.remote.eis;
        eis.next_id += 1;
        let id = eis.next_id;
        eis.clients.push(Client {
            id,
            door,
            source,
            token: None,
            connection: None,
            seat: None,
            bound: BitFlags::empty(),
            pointer: None,
            absolute: None,
            keyboard: None,
            text: None,
            touch: None,
        });
        let inserted = self.loop_handle.insert_source(
            EisRequestSource::new(context, 1),
            move |event, connection, state| {
                let action = match event {
                    Ok(EisRequestSourceEvent::Connected) => {
                        state.eis_connected(id, connection.clone())
                    }
                    Ok(EisRequestSourceEvent::Request(EisRequest::Disconnect)) => {
                        PostAction::Remove
                    }
                    Ok(EisRequestSourceEvent::Request(r)) => state.eis_request(id, r),
                    Err(e) => {
                        tracing::info!("EIS client: {e}");
                        PostAction::Remove
                    }
                };
                let _ = connection.flush();
                if action == PostAction::Remove {
                    state.eis_client_gone(id, false);
                }
                Ok(action)
            },
        );
        match inserted {
            Ok(token) => {
                if let Some(c) = self.eis_client(id) {
                    c.token = Some(token);
                }
            }
            Err(e) => {
                tracing::warn!("EIS client source: {e}");
                self.eis_client_gone(id, false);
            }
        }
    }

    fn eis_client(&mut self, id: u64) -> Option<&mut Client> {
        self.protocols
            .remote
            .eis
            .clients
            .iter_mut()
            .find(|c| c.id == id)
    }

    /// The handshake is done: a sender gets a seat now or after the prompt.
    fn eis_connected(&mut self, id: u64, connection: Connection) -> PostAction {
        if connection.context_type() != eis::handshake::ContextType::Sender {
            connection.disconnected(
                eis::connection::DisconnectReason::Value,
                Some("only sender contexts are supported"),
            );
            return PostAction::Remove;
        }
        let name = connection.name().unwrap_or("").to_owned();
        let Some(client) = self.eis_client(id) else {
            return PostAction::Remove;
        };
        client.connection = Some(connection);
        let door = client.door.clone();
        match door {
            Door::Portal { .. } => self.eis_add_seat(id, &name),
            Door::Xwayland => {
                let remote = &self.config.input.remote;
                if remote.xwayland_no_prompt || remote.xwayland_no_prompt_apps.contains(&name) {
                    self.eis_add_seat(id, &name);
                } else if !self.eis_prompt(id, name) {
                    if let Some(c) = self.eis_client(id).and_then(|c| c.connection.clone()) {
                        c.disconnected(eis::connection::DisconnectReason::Disconnected, None);
                    }
                    return PostAction::Remove;
                }
            }
        }
        PostAction::Continue
    }

    /// Offers the seat; devices follow the client's bind.
    fn eis_add_seat(&mut self, id: u64, name: &str) {
        let Some(client) = self.eis_client(id) else {
            return;
        };
        let Some(connection) = client.connection.clone() else {
            return;
        };
        let mut caps = BitFlags::empty();
        let (keyboard, pointer, touch) = match client.door {
            Door::Xwayland => (true, true, false),
            Door::Portal { devices, .. } => (
                devices & 1 != 0,
                devices & 2 != 0,
                devices & super::remote::DEVICE_TOUCH != 0,
            ),
        };
        if keyboard {
            caps |= DeviceCapability::Keyboard | DeviceCapability::Text;
        }
        if pointer {
            caps |= DeviceCapability::Pointer
                | DeviceCapability::PointerAbsolute
                | DeviceCapability::Button
                | DeviceCapability::Scroll;
        }
        if touch {
            caps |= DeviceCapability::Touch;
        }
        let seat_name = if name.is_empty() {
            "caelum seat".to_owned()
        } else {
            format!("{name} seat")
        };
        client.seat = Some(connection.add_seat(Some(&seat_name), caps));
        let _ = connection.flush();
        tracing::info!(name, "EIS: input allowed");
    }

    fn eis_request(&mut self, id: u64, request: EisRequest) -> PostAction {
        tracing::trace!(id, ?request, "EIS request");
        let Some(client) = self.eis_client(id) else {
            return PostAction::Remove;
        };
        let source = client.source;
        match request {
            EisRequest::Bind(bind) => {
                client.bound = bind.capabilities;
                self.eis_refresh_devices(id);
            }
            EisRequest::KeyboardKey(k) => {
                let pressed = k.state == eis::keyboard::KeyState::Press;
                self.remote_key(source, k.key, pressed);
            }
            EisRequest::PointerMotion(m) => self.remote_motion(f64::from(m.dx), f64::from(m.dy)),
            EisRequest::PointerMotionAbsolute(m) => self.remote_motion_to(Point::from((
                f64::from(m.dx_absolute),
                f64::from(m.dy_absolute),
            ))),
            EisRequest::Button(b) => {
                let pressed = b.state == eis::button::ButtonState::Press;
                self.remote_button(source, b.button, pressed);
            }
            EisRequest::ScrollDelta(s) => self.remote_scroll(
                Some((f64::from(s.dx), f64::from(s.dy))),
                None,
                (false, false),
            ),
            EisRequest::ScrollDiscrete(s) => {
                self.remote_scroll(None, Some((s.discrete_dx, s.discrete_dy)), (false, false))
            }
            EisRequest::ScrollStop(s) => self.remote_scroll(None, None, (s.x, s.y)),
            EisRequest::ScrollCancel(s) => self.remote_scroll(None, None, (s.x, s.y)),
            EisRequest::TextKeysym(t) => {
                let pressed = t.state == eis::keyboard::KeyState::Press;
                self.remote_keysym(source, t.keysym, pressed);
            }
            EisRequest::TextUtf8(t) => self.remote_text(source, &t.text),
            // Positions are in the regions, the layout's logical pixels.
            EisRequest::TouchDown(t) => self.remote_touch_down(
                source,
                t.touch_id,
                Point::from((f64::from(t.x), f64::from(t.y))),
            ),
            EisRequest::TouchMotion(t) => self.remote_touch_motion(
                source,
                t.touch_id,
                Point::from((f64::from(t.x), f64::from(t.y))),
            ),
            EisRequest::TouchUp(t) => self.remote_touch_up(source, t.touch_id),
            EisRequest::TouchCancel(t) => self.remote_touch_up(source, t.touch_id),
            _ => {}
        }
        PostAction::Continue
    }

    /// Creates the devices for what the client bound and removes the rest.
    fn eis_refresh_devices(&mut self, id: u64) {
        let regions = self.eis_regions();
        let keymap = self.eis_keymap();
        let Some(client) = self.eis_client(id) else {
            return;
        };
        let Some(seat) = client.seat.clone() else {
            return;
        };
        let bound = client.bound;
        let device_v2 = client
            .connection
            .as_ref()
            .and_then(|c| c.interface_version("ei_device"))
            .is_some_and(|v| v >= 2);
        let want = |cap: DeviceCapability| bound.contains(cap);
        // A device carries only capabilities the client bound, as in libeis.
        let buttons = bound & (DeviceCapability::Button | DeviceCapability::Scroll);
        sync_device(&mut client.pointer, want(DeviceCapability::Pointer), || {
            seat.add_device(
                Some("caelum pointer"),
                eis::device::DeviceType::Virtual,
                buttons | DeviceCapability::Pointer,
                |_| {},
            )
        });
        sync_device(
            &mut client.absolute,
            want(DeviceCapability::PointerAbsolute),
            || {
                seat.add_device(
                    Some("caelum absolute pointer"),
                    eis::device::DeviceType::Virtual,
                    buttons | DeviceCapability::PointerAbsolute,
                    |d| advertise_regions(d, &regions, device_v2),
                )
            },
        );
        sync_device(
            &mut client.keyboard,
            want(DeviceCapability::Keyboard),
            || {
                seat.add_device(
                    Some("caelum keyboard"),
                    eis::device::DeviceType::Virtual,
                    DeviceCapability::Keyboard.into(),
                    |d| {
                        if let (Some(k), Some(file)) = (d.interface::<eis::Keyboard>(), &keymap) {
                            let _ = file.with_fd(false, |fd, len| {
                                k.keymap(eis::keyboard::KeymapType::Xkb, len as u32, fd.as_fd());
                            });
                        }
                    },
                )
            },
        );
        sync_device(&mut client.text, want(DeviceCapability::Text), || {
            seat.add_device(
                Some("caelum text"),
                eis::device::DeviceType::Virtual,
                DeviceCapability::Text.into(),
                |_| {},
            )
        });
        sync_device(&mut client.touch, want(DeviceCapability::Touch), || {
            seat.add_device(
                Some("caelum touchscreen"),
                eis::device::DeviceType::Virtual,
                DeviceCapability::Touch.into(),
                |d| advertise_regions(d, &regions, device_v2),
            )
        });
        if let Some(c) = &client.connection {
            let _ = c.flush();
        }
    }

    /// One region per output: global logical offset and size, its scale,
    /// and its name as the mapping id (a client can match it to a stream).
    fn eis_regions(
        &self,
    ) -> Vec<(
        String,
        smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        f64,
    )> {
        self.outputs
            .iter()
            .filter_map(|o| {
                let geo = self.space.output_geometry(&o.output)?;
                Some((
                    o.output.name(),
                    geo,
                    o.output.current_scale().fractional_scale(),
                ))
            })
            .collect()
    }

    /// The keyboard's current keymap, as clients receive it.
    fn eis_keymap(&mut self) -> Option<KeymapFile> {
        let keyboard = self.seat.get_keyboard()?;
        Some(keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: the keymap reference does not outlive the lock.
            KeymapFile::new(unsafe { xkb.keymap() })
        }))
    }

    /// Hook: outputs changed; absolute devices get the new regions.
    pub fn eis_outputs_changed(&mut self) {
        self.eis_recreate(|c| &mut c.absolute);
        // A removed touchscreen ends its touches (libei): lift them here too.
        let touching: Vec<Source> = self
            .protocols
            .remote
            .eis
            .clients
            .iter()
            .filter(|c| c.touch.is_some())
            .map(|c| c.source)
            .collect();
        for source in touching {
            self.remote_touch_release(source);
        }
        self.eis_recreate(|c| &mut c.touch);
    }

    /// Hook: the keymap may have changed; keyboards get the new one.
    pub fn eis_keymap_changed(&mut self) {
        self.eis_recreate(|c| &mut c.keyboard);
    }

    fn eis_recreate(&mut self, slot: fn(&mut Client) -> &mut Option<Device>) {
        let ids: Vec<u64> = self
            .protocols
            .remote
            .eis
            .clients
            .iter_mut()
            .filter_map(|c| {
                let d = slot(c).take()?;
                d.remove();
                Some(c.id)
            })
            .collect();
        for id in ids {
            self.eis_refresh_devices(id);
        }
    }

    /// A client went away (`removed`: its event source is already gone
    /// from the loop): release its keys and buttons.
    fn eis_client_gone(&mut self, id: u64, remove_source: bool) {
        let eis = &mut self.protocols.remote.eis;
        let Some(i) = eis.clients.iter().position(|c| c.id == id) else {
            return;
        };
        let client = eis.clients.remove(i);
        for p in &mut eis.prompts {
            p.waiting.retain(|w| *w != id);
        }
        if remove_source && let Some(t) = client.token {
            if let Some(c) = &client.connection {
                c.disconnected(eis::connection::DisconnectReason::Disconnected, None);
                let _ = c.flush();
            }
            self.loop_handle.remove(t);
        }
        self.remote_source_gone(client.source);
    }

    /// Asks the user whether `name` may control input; false when the
    /// prompt cannot be shown (the client is refused).
    fn eis_prompt(&mut self, id: u64, name: String) -> bool {
        if let Some(p) = self
            .protocols
            .remote
            .eis
            .prompts
            .iter_mut()
            .find(|p| p.name == name)
        {
            p.waiting.push(id);
            return true;
        }
        let mut cmd = Command::new("caelum-portal");
        cmd.arg("--input-prompt")
            .arg(&name)
            .envs(self.child_env())
            .stdin(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("caelum-portal --input-prompt: {e}; refusing {name}");
                return false;
            }
        };
        let pid = child.id();
        // Exit is noticed through a pidfd; without one the prompt could
        // never answer, so the client is refused at once.
        // SAFETY: pidfd_open on our own child; the result is checked.
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
        let watched = pidfd >= 0 && {
            // SAFETY: a new fd owned by nobody else.
            let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
            self.loop_handle
                .insert_source(
                    Generic::new(pidfd, Interest::READ, Mode::Level),
                    move |_, _, state| {
                        state.eis_prompt_done(pid);
                        Ok(PostAction::Remove)
                    },
                )
                .is_ok()
        };
        if !watched {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        self.protocols.remote.eis.prompts.push(Prompt {
            name,
            child,
            waiting: vec![id],
        });
        true
    }

    /// The prompt with child `pid` exited: allow or refuse its clients.
    fn eis_prompt_done(&mut self, pid: u32) {
        let eis = &mut self.protocols.remote.eis;
        let Some(i) = eis.prompts.iter().position(|p| p.child.id() == pid) else {
            return;
        };
        let mut prompt = eis.prompts.remove(i);
        let code = prompt.child.wait().ok().and_then(|s| s.code());
        let allow = matches!(code, Some(0) | Some(PROMPT_ALWAYS));
        tracing::info!(name = prompt.name, ?code, allow, "EIS prompt answered");
        if code == Some(PROMPT_ALWAYS) {
            self.eis_always_allow(&prompt.name);
        }
        for id in prompt.waiting {
            if allow {
                self.eis_add_seat(id, &prompt.name);
            } else {
                self.eis_client_gone(id, true);
            }
        }
    }

    /// Adds `name` to the apps that never need the prompt, in memory and
    /// in the config file.
    fn eis_always_allow(&mut self, name: &str) {
        let apps = &mut self.config.input.remote.xwayland_no_prompt_apps;
        if !apps.iter().any(|a| a == name) {
            apps.push(name.to_owned());
        }
        let path = self
            .config_path
            .clone()
            .unwrap_or_else(caelum_config::paths::config_file);
        if let Err(e) = save_no_prompt_app(&path, name) {
            tracing::warn!("saving the always-allowed input app {name}: {e}");
        }
    }

    /// `ConnectToEIS`: the portal on IPC connection `grant` (process `pid`)
    /// will connect next. Answers the socket to connect to.
    pub fn remote_expect_eis(
        &mut self,
        grant: u64,
        pid: i32,
        devices: u32,
    ) -> Result<String, String> {
        let path = self.eis_portal_socket()?;
        self.protocols
            .remote
            .eis
            .expects
            .push((pid, grant, devices));
        Ok(path.to_string_lossy().into_owned())
    }

    /// IPC connection `grant` closed: its announcements and EIS clients end.
    pub fn eis_grant_gone(&mut self, grant: u64) {
        let eis = &mut self.protocols.remote.eis;
        eis.expects.retain(|e| e.1 != grant);
        let ids: Vec<u64> = eis
            .clients
            .iter()
            .filter(|c| matches!(c.door, Door::Portal { grant: g, .. } if g == grant))
            .map(|c| c.id)
            .collect();
        for id in ids {
            self.eis_client_gone(id, true);
        }
    }
}

/// Keeps `slot` in step with `want`: creates a resumed device or removes it.
fn sync_device(slot: &mut Option<Device>, want: bool, create: impl FnOnce() -> Device) {
    match (slot.is_some(), want) {
        (false, true) => {
            let d = create();
            d.resumed();
            *slot = Some(d);
        }
        (true, false) => {
            if let Some(d) = slot.take() {
                d.remove();
            }
        }
        _ => {}
    }
}

/// `ei_device.region` events, sent before the device's `done`.
fn advertise_regions(
    device: &Device,
    regions: &[(
        String,
        smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        f64,
    )],
    mapping_ids: bool,
) {
    for (name, geo, scale) in regions {
        if mapping_ids {
            device.device().region_mapping_id(name);
        }
        device.device().region(
            geo.loc.x.max(0) as u32,
            geo.loc.y.max(0) as u32,
            geo.size.w.max(0) as u32,
            geo.size.h.max(0) as u32,
            *scale as f32,
        );
    }
}

/// `text` (a caelum.toml) with `name` in `input.remote.xwayland_no_prompt_apps`;
/// every other line, comment and key stays as it was.
pub fn with_no_prompt_app(text: &str, name: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let item = &mut doc["input"]["remote"]["xwayland_no_prompt_apps"];
    match item.as_array_mut() {
        Some(apps) => {
            if !apps.iter().any(|a| a.as_str() == Some(name)) {
                apps.push(name);
            }
        }
        None => {
            let mut apps = toml_edit::Array::new();
            apps.push(name);
            *item = toml_edit::value(apps);
        }
    }
    Ok(doc.to_string())
}

fn save_no_prompt_app(path: &std::path::Path, name: &str) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = with_no_prompt_app(&text, name)?;
    caelum_config::Config::write_text(path, &text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::with_no_prompt_app;

    #[test]
    fn always_allow_keeps_the_file() {
        let text = "# my config\n[input.keyboard]\nlayout = \"de\" # German\n\n[input.remote]\nxwayland_no_prompt_apps = [\"xdotool\"]\n";
        let out = with_no_prompt_app(text, "python3").unwrap();
        assert_eq!(
            out,
            "# my config\n[input.keyboard]\nlayout = \"de\" # German\n\n[input.remote]\nxwayland_no_prompt_apps = [\"xdotool\", \"python3\"]\n"
        );
        // Already there: unchanged.
        assert_eq!(with_no_prompt_app(&out, "xdotool").unwrap(), out);
        // No [input.remote] yet, or no file at all.
        for text in ["[windows]\nquick_tile = false\n", ""] {
            let out = with_no_prompt_app(text, "xdotool").unwrap();
            let cfg = caelum_config::Config::from_toml(&out).unwrap();
            assert_eq!(cfg.input.remote.xwayland_no_prompt_apps, ["xdotool"]);
            assert!(text.lines().all(|l| out.contains(l)), "{out}");
        }
    }
}
