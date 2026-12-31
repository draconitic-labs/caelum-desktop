//! Xwayland: X11 clients as managed windows.
//!
//! - Xwayland starts with the compositor (`wm_start_xwayland`); when it is
//!   up, the X server is set up as KWin sets it up for Plasma's apps
//!   ([`setup_programs`]: X resources, the root cursor, AT-SPI's address),
//!   then `DISPLAY=:N` goes to the session through `State::announce` and
//!   into the environment of the compositor's own children. The session's
//!   `READY` waits for it (`State::announce_ready`), so the apps it
//!   autostarts then have `DISPLAY` and find the resources set.
//! - The session's units start before that, so the first compositor of a
//!   session takes the display number and its sockets at once ([`reserve`])
//!   and names it before the units start (`Handoff::adopted`): each has
//!   `DISPLAY`, and an X11 client among them (kded6's xsettingsd) waits in
//!   the socket's backlog until Xwayland takes it.
//! - Managed X11 windows go through the same WM as Wayland toplevels: they
//!   are mapped on their map request (KWin maps X11 windows then too),
//!   get Breeze decorations unless they draw their own (Motif hints), and
//!   their state requests (`_NET_WM_STATE`, `_NET_WM_MOVERESIZE`, iconify)
//!   become WM actions. Configure requests are honoured for free windows
//!   and answered with the current geometry otherwise.
//! - Override-redirect windows (menus, tooltips, drag icons) are never
//!   managed or activated: they sit above every managed window at the
//!   position they choose.
//! - EWMH both ways (`vendor/smithay-x11-ewmh.patch`): activation, keep
//!   above/below, demands attention, close, desktop and current-desktop
//!   requests become WM actions (activation through KWin's focus-stealing
//!   rule, [`x11_activation`]); the WM's decisions, the active window, the
//!   desktops and the work area are mirrored onto X properties
//!   (`wm_x11_window_changed`, `wm_x11_active_changed`,
//!   `wm_x11_desktops_changed`). A new window gets the states its
//!   `_NET_WM_STATE` asked for before mapping, and the position it asked
//!   for when its size hints say so (KWin's `manage`).
//! - The clipboard and primary selection are bridged both ways; the
//!   compositor's own clipboard text (`Request::SetClipboard`) is offered
//!   to X11 clients too, and X11 clients' clipboard text reaches the
//!   history (`protocols/clipboard_x11.rs`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use smithay::delegate_xwayland_shell;
use smithay::desktop::Window;
use smithay::input::pointer::CursorIcon;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size};
use smithay::wayland::selection::SelectionSource;
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, current_data_device_selection_userdata,
    request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::selection::primary_selection::{
    clear_primary_selection, current_primary_selection_userdata, request_primary_client_selection,
    set_primary_selection,
};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{
    Desktops, Reorder, ResizeEdge, WmWindowProperty, WmWindowType, XwmId,
};
use smithay::backend::input::KeyState;
use smithay::input::keyboard::{Keycode, SerializedMods};
use smithay::reexports::wayland_server::protocol::{wl_keyboard, wl_pointer};
use smithay::reexports::wayland_server::{Client, Resource};
use smithay::reexports::x11rb::protocol::xproto::StackMode;
use smithay::utils::Serial;
use smithay::wayland::seat::WaylandFocus;
use smithay::xwayland::{X11Display, X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler};

use caelum_config::NVIDIA_NO_TIMES;
use caelum_config::paths::cache_home;

use crate::input::SurfaceHit;
use crate::protocols::clipboard::Offer;
use crate::seat::KeyboardFocusTarget;
use crate::shell::WindowData;
use crate::state::State;
use crate::wm::grabs::Kind;
use crate::wm::{Edges, Layout, WmData};

/// Xwayland's state.
#[derive(Default)]
pub struct Xwayland {
    /// The `xwayland_shell_v1` global (created when Xwayland starts).
    pub shell: Option<XWaylandShellState>,
    /// The X11 window manager connection, once Xwayland is ready.
    pub wm: Option<X11Wm>,
    /// The display number (`DISPLAY=:N`).
    pub display: Option<u32>,
    /// Override-redirect windows, bottom first.
    pub override_redirect: Vec<Window>,
    /// `CLOCK_MONOTONIC` milliseconds (32 bits, the X server's clock) of
    /// the user's last key or button press: an application's activation
    /// request no older than it may take focus.
    pub last_press: Option<u32>,
    /// The user data of the selections (clipboard, primary) an X11 client
    /// owns, told apart from the compositor's own text by identity.
    owned: [Option<Offer>; 2],
    /// Xwayland was started and `DISPLAY` is not announced yet.
    starting: bool,
    /// The event loop's hold on the server, which owns the display number.
    server: Option<RegistrationToken>,
    /// When it crashed, the last [`CRASH_WINDOW`] of it.
    crashes: Vec<Instant>,
    /// The display number and sockets the next Xwayland gets, if they were
    /// taken before its start ([`reserve`]).
    pub reserved: Option<X11Display>,
    /// `READY` waits for `DISPLAY` ([`State::announce_ready`]).
    ready_waits: bool,
    /// The globally active window last asked to take the focus
    /// (`wm_x11_ask_focus`): it becomes active when it does (`focus_in`).
    pub take_focus: Option<Window>,
    /// The PNG files written for X11 windows' `_NET_WM_ICON`s
    /// (`wm_x11_icon_file`), by icon list (held, so its address is not
    /// reused while listed).
    icon_files: RefCell<HashMap<usize, (crate::wm::net_icon::Icons, Option<PathBuf>)>>,
    /// Xwayland's Wayland client, once it is up.
    client: Option<Client>,
    /// What the last click was on, and when it ended
    /// (`wm_x11_after_click`).
    clicked: Option<(SurfaceHit, Instant)>,
    /// Keys sent to Xwayland while another client had the keyboard
    /// (`wm_x11_eavesdrop`), and the modifiers last sent with them.
    eaves_keys: HashSet<u32>,
    eaves_mods: SerializedMods,
}

/// How long the setup programs have before `DISPLAY` is announced
/// without them. KWin waits for them without a limit; one stuck (a bus
/// call that never returns) must not keep X11 from every app.
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long Xwayland may take to work through a button's release
/// (`State::wm_x11_after_click`).
const AFTER_CLICK: Duration = Duration::from_millis(200);

/// Xwayland is started again after a crash, up to [`MAX_CRASHES`] times in
/// [`CRASH_WINDOW`] (KWin's `XwaylandMaxCrashCount`, and when it starts
/// counting anew).
const MAX_CRASHES: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(10 * 60);

/// How long `READY` waits for Xwayland to start at all.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// The programs that set up a new X server for Plasma's apps, run as KWin
/// runs them (`Xwayland::runXWaylandStartupScripts`, 6.8): all at once,
/// with `DISPLAY` set, before `DISPLAY` is announced. They are every
/// executable in `/etc/xdg/Xwayland-session.d`, in name order (Fedora's:
/// AT-SPI's bus address as the root window's `AT_SPI_BUS`, which
/// accessibility in X11 apps reads, and ibus's X11 bridge), and
/// plasma-workspace's `plasma-setup-xwayland` (`Xft.dpi`, antialiasing,
/// hinting and subpixel order from `kdeglobals`, `Xcursor.theme` and
/// size from `kcminputrc`, through `xrdb -merge`; and the root cursor).
/// Without the resources X11 apps draw text unhinted at 96 dpi and pick
/// their own cursor. `CAELUM_XWAYLAND_SETUP_DIR` names a directory to run
/// instead, for tests.
fn setup_programs() -> Vec<PathBuf> {
    match std::env::var_os("CAELUM_XWAYLAND_SETUP_DIR") {
        Some(d) => programs_in(Path::new(&d), None),
        None => programs_in(
            Path::new("/etc/xdg/Xwayland-session.d"),
            Some(Path::new("/usr/libexec/plasma-setup-xwayland")),
        ),
    }
}

fn executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Whether there is an Xwayland to start.
pub fn installed() -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| executable(&d.join("Xwayland"))))
}

/// Takes a display number and its sockets for an Xwayland started later:
/// `display`, or the first free one.
pub fn reserve(display: Option<u32>) -> std::io::Result<X11Display> {
    X11Display::reserve(display, true)
}

/// The executable files in `dir` in name order, then `last` if it is one.
fn programs_in(dir: &Path, last: Option<&Path>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| executable(p))
        .collect();
    v.sort();
    v.extend(last.filter(|p| executable(p)).map(Path::to_path_buf));
    v
}

/// The `Xwayland::owned` slot of a selection.
fn slot(ty: SelectionTarget) -> usize {
    match ty {
        SelectionTarget::Clipboard => 0,
        SelectionTarget::Primary => 1,
    }
}

impl State {
    /// Spawns Xwayland; `DISPLAY` is announced when it is ready. After a
    /// crash it gets the display number it had, which the running apps and
    /// the session's environment know.
    pub fn wm_start_xwayland(&mut self) {
        let dh = self.display_handle.clone();
        if self.wm.xwayland.shell.is_none() {
            self.wm.xwayland.shell = Some(XWaylandShellState::new::<State>(&dh));
        }
        // XTEST reaches the whole seat through the EIS server (protocols/eis.rs);
        // `_eis_fd` is the inherited copy, closed once Xwayland has it.
        let (eis_env, _eis_fd) = self.eis_xwayland_env().unzip();
        // Smithay clears Xwayland's environment. Without a cache directory the
        // graphics driver compiles glamor's shaders anew at every start and
        // keeps the compiler's memory (NVIDIA: 50 MB, and 80 ms more to start).
        let (no_times, off) = NVIDIA_NO_TIMES;
        let env = [
            ("XDG_CACHE_HOME", cache_home().into_os_string()),
            (no_times, off.into()),
        ]
        .into_iter()
        .chain(eis_env.map(|v| ("LIBEI_SOCKET", v.into())));
        let display = match self.wm.xwayland.reserved.take() {
            Some(d) => Ok(d),
            None => reserve(self.wm.xwayland.display),
        };
        let spawned = display.and_then(|d| {
            self.wm.xwayland.display = Some(d.number());
            XWayland::spawn_on(
                &dh,
                d,
                env,
                Stdio::null(),
                Stdio::null(),
                |_| (),
            )
        });
        let (xwayland, client) = match spawned {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("Xwayland: {e}");
                return;
            }
        };
        let inserted =
            self.loop_handle
                .insert_source(xwayland, move |event, _, state| match event {
                    XWaylandEvent::Ready {
                        x11_socket,
                        display_number,
                    } => {
                        let dh = state.display_handle.clone();
                        crate::watchdog::x11_connection(Some(x11_socket.as_raw_fd()));
                        match X11Wm::start_wm(
                            state.loop_handle.clone(),
                            &dh,
                            x11_socket,
                            client.clone(),
                        ) {
                            Ok(mut wm) => {
                                set_root_cursor(
                                    &mut wm,
                                    &state.config.theme.cursor_theme,
                                    state.config.theme.cursor_size,
                                );
                                state.wm.xwayland.wm = Some(wm);
                                state.wm.xwayland.client = Some(client.clone());
                                state.wm_x11_desktops_changed();
                                state.wm_x11_active_changed();
                                state.wm_xwayland_setup(display_number);
                            }
                            Err(e) => {
                                tracing::warn!("X11 window manager: {e}");
                                state.wm_xwayland_started();
                            }
                        }
                    }
                    XWaylandEvent::Error => {
                        tracing::warn!("Xwayland exited during start-up");
                        state.wm_xwayland_started();
                    }
                });
        match inserted {
            Ok(token) => self.wm.xwayland.server = Some(token),
            Err(e) => {
                tracing::warn!("Xwayland event source: {e}");
                return;
            }
        }
        self.wm.xwayland.starting = true;
        let late = Timer::from_duration(START_TIMEOUT);
        let late = self.loop_handle.insert_source(late, |_, _, state| {
            if state.wm.xwayland.starting {
                tracing::warn!("Xwayland not ready after {START_TIMEOUT:?}; READY without DISPLAY");
                state.wm_xwayland_started();
            }
            TimeoutAction::Drop
        });
        if let Err(e) = late {
            tracing::warn!("Xwayland start timer: {e}");
        }
    }

    /// Announces `READY`, after `DISPLAY` while Xwayland starts: the
    /// session autostarts apps on `READY`, and X11 apps among them need
    /// `DISPLAY` in their environment and the X resources set.
    pub fn announce_ready(&mut self) {
        if self.wm.xwayland.starting {
            self.wm.xwayland.ready_waits = true;
        } else {
            self.announce("READY");
        }
    }

    /// Xwayland's start-up is over, with or without `DISPLAY`.
    fn wm_xwayland_started(&mut self) {
        self.wm.xwayland.starting = false;
        if std::mem::take(&mut self.wm.xwayland.ready_waits) {
            self.announce("READY");
        }
    }

    /// Runs [`setup_programs`] on the new X server, then announces
    /// `DISPLAY`. Their output is dropped: standard output is where the
    /// session reads start-up lines, and the log takes timestamped lines
    /// only, so a failure is logged as its exit status. Polled from the
    /// event loop; ones still running at [`SETUP_TIMEOUT`] are reaped
    /// later.
    fn wm_xwayland_setup(&mut self, number: u32) {
        let started = Instant::now();
        let env = self.child_env();
        let mut running: Vec<(PathBuf, Child)> = Vec::new();
        for p in setup_programs() {
            let spawned = Command::new(&p)
                .envs(env.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match spawned {
                Ok(c) => running.push((p, c)),
                Err(e) => tracing::warn!("Xwayland setup {}: {e}", p.display()),
            }
        }
        let count = running.len();
        let mut announced = false;
        let mut poll = move |state: &mut State| {
            running.retain_mut(|(p, c)| match c.try_wait() {
                Ok(None) => true,
                Ok(Some(st)) => {
                    if !st.success() {
                        tracing::warn!("Xwayland setup {}: {st}", p.display());
                    }
                    false
                }
                Err(e) => {
                    tracing::warn!("Xwayland setup {}: {e}", p.display());
                    false
                }
            });
            if !announced && (running.is_empty() || started.elapsed() >= SETUP_TIMEOUT) {
                announced = true;
                for (p, _) in &running {
                    tracing::warn!(
                        "Xwayland setup {} still running after {SETUP_TIMEOUT:?}",
                        p.display()
                    );
                }
                state.announce(&format!("DISPLAY=:{number}"));
                tracing::info!(
                    "Xwayland ready on DISPLAY=:{number} ({count} setup programs, {} ms)",
                    started.elapsed().as_millis()
                );
                state.wm_xwayland_started();
            }
            match (running.is_empty(), announced) {
                (true, _) => TimeoutAction::Drop,
                (false, false) => TimeoutAction::ToDuration(Duration::from_millis(10)),
                (false, true) => TimeoutAction::ToDuration(Duration::from_secs(1)),
            }
        };
        let timer = Timer::from_duration(Duration::from_millis(10));
        let cb = move |_: Instant, _: &mut (), state: &mut State| poll(state);
        if let Err(e) = self.loop_handle.insert_source(timer, cb) {
            tracing::warn!("Xwayland setup timer: {}", e.error);
            self.announce(&format!("DISPLAY=:{number}"));
            self.wm_xwayland_started();
        }
    }

    /// The managed window for an X11 surface.
    fn wm_x11_window(&self, x: &X11Surface) -> Option<Window> {
        self.wm
            .stack
            .iter()
            .find(|w| w.x11_surface() == Some(x))
            .cloned()
    }

    fn wm_x11_override(&self, x: &X11Surface) -> Option<Window> {
        self.wm
            .xwayland
            .override_redirect
            .iter()
            .find(|w| w.x11_surface() == Some(x))
            .cloned()
    }

    /// Whether a new window may take the focus when it maps: not a special
    /// X11 window, nor one whose `_NET_WM_USER_TIME` is 0, which asks not
    /// to be focused (KWin's `manage` with `allowWindowActivationOnMap`).
    pub fn wm_x11_focus_on_map(&self, w: &Window) -> bool {
        let Some(x) = w.x11_surface() else {
            return true;
        };
        !x11_special(x) && x.user_time().ok().flatten() != Some(0)
    }

    /// Asks a globally active X11 window to take the focus
    /// (`WM_TAKE_FOCUS`); it becomes active if it does (`focus_in`).
    pub fn wm_x11_ask_focus(&mut self, w: &Window) {
        if let Some(x) = w.x11_surface()
            && x.send_take_focus().is_ok()
        {
            self.wm.xwayland.take_focus = Some(w.clone());
        }
    }

    /// The work area `area` of an output at `geo` less the struts of the
    /// managed X11 windows not minimized (`strut_cut`).
    pub fn wm_x11_strut_area(
        &self,
        geo: Rectangle<i32, Logical>,
        mut area: Rectangle<i32, Logical>,
    ) -> Rectangle<i32, Logical> {
        let Some(screen) = self.layout_box() else {
            return area;
        };
        let root = Size::from((screen.loc.x + screen.size.w, screen.loc.y + screen.size.h));
        for w in &self.wm.stack {
            if let Some(s) = w.x11_surface().and_then(|x| x.strut())
                && !WmData::get(w).minimized.get()
            {
                area = strut_cut(area, geo, root, s);
            }
        }
        area
    }

    /// The PNG file the shell gets for an X11 window's `_NET_WM_ICON`
    /// (`WindowInfo::icon`, `wm::net_icon`), written once per icon list.
    /// Files no window shows any more go when the next one is written
    /// (the runtime directory goes at logout).
    pub fn wm_x11_icon_file(&self, w: &Window) -> Option<String> {
        let icons = w.x11_surface()?.icons()?;
        let key = Arc::as_ptr(&icons) as usize;
        let mut files = self.wm.xwayland.icon_files.borrow_mut();
        if !files.contains_key(&key) {
            let mut gone = Vec::new();
            files.retain(|_, (i, path)| {
                let held = Arc::strong_count(i) > 1;
                if !held {
                    gone.extend(path.take());
                }
                held
            });
            for path in gone {
                if !files.values().any(|(_, p)| p.as_ref() == Some(&path)) {
                    let _ = std::fs::remove_file(&path);
                }
            }
            let path = crate::wm::net_icon::pick(&icons, crate::wm::net_icon::SHELL_PX)
                .zip(crate::wm::net_icon::icon_dir())
                .and_then(|(image, dir)| crate::wm::net_icon::png_file(&dir, image));
            files.insert(key, (icons.clone(), path));
        }
        files[&key]
            .1
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
    }

    /// KWin's `XwaylandInputFilter`: a key the focused client got (no
    /// shortcut took it) goes to Xwayland too while another client has
    /// the keyboard, when `wanted` (`eavesdrops`), so X11 programs' global
    /// hotkeys (X grabs) fire; Xwayland takes keys without keyboard focus.
    /// A key sent down is sent up too, whatever the filter says; the
    /// modifiers follow when they changed. Xwayland holds exactly
    /// `eaves_keys`, none once an X11 window has the keyboard.
    pub fn wm_x11_eavesdrop(
        &mut self,
        code: Keycode,
        key_state: KeyState,
        serial: Serial,
        time: u32,
        wanted: bool,
    ) {
        let Some(client) = self.wm.xwayland.client.clone() else {
            return;
        };
        let key = code.raw();
        let x = &mut self.wm.xwayland;
        if !x.eaves_keys.contains(&key) && !wanted {
            return;
        }
        if key_state == KeyState::Released && !x.eaves_keys.remove(&key) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let focused = keyboard
            .current_focus()
            .and_then(|f| f.wl_surface().and_then(|s| s.client()));
        if focused.as_ref() == Some(&client) {
            return;
        }
        if key_state == KeyState::Pressed && !self.wm.xwayland.eaves_keys.insert(key) {
            return;
        }
        let mods = keyboard.modifier_state().serialized;
        let changed = std::mem::replace(&mut self.wm.xwayland.eaves_mods, mods) != mods;
        let state = match key_state {
            KeyState::Pressed => wl_keyboard::KeyState::Pressed,
            KeyState::Released => wl_keyboard::KeyState::Released,
        };
        for kbd in keyboard.client_keyboards(&client) {
            kbd.key(serial.into(), time, key - 8, state);
            if changed {
                kbd.modifiers(
                    serial.into(),
                    mods.depressed,
                    mods.latched,
                    mods.locked,
                    mods.layout_effective,
                );
            }
        }
    }

    /// The keyboard goes to `target`: if it is Xwayland's, the keys
    /// `wm_x11_eavesdrop` sent down are sent up first (Xwayland gets the
    /// keys still held with the focus), as KWin does.
    pub fn wm_x11_eavesdrop_focus(&mut self, target: Option<&KeyboardFocusTarget>) {
        let Some(client) = self.wm.xwayland.client.clone() else {
            return;
        };
        if self.wm.xwayland.eaves_keys.is_empty()
            || target.and_then(|t| t.wl_surface().and_then(|s| s.client())) != Some(client.clone())
        {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.monotonic_now().as_millis() as u32;
        for key in std::mem::take(&mut self.wm.xwayland.eaves_keys) {
            for kbd in keyboard.client_keyboards(&client) {
                kbd.key(
                    serial.into(),
                    time,
                    key - 8,
                    wl_keyboard::KeyState::Released,
                );
            }
        }
        self.wm.xwayland.eaves_mods = SerializedMods::default();
    }

    /// `XwaylandEavesdropsMouse`: a button other than left, right and
    /// middle goes to Xwayland too while the pointer is on another client.
    pub fn wm_x11_eavesdrop_button(
        &mut self,
        button: u32,
        pressed: bool,
        serial: Serial,
        time: u32,
    ) {
        let x = &self.config.input.xwayland;
        if !x.eavesdrops_mouse
            || x.eavesdrops == caelum_config::Eavesdrops::None
            || (0x110..=0x112).contains(&button)
        {
            return;
        }
        let Some(client) = self.wm.xwayland.client.clone() else {
            return;
        };
        let focused = self
            .pointer
            .current_focus()
            .and_then(|f| f.wl_surface().and_then(|s| s.client()));
        if focused.as_ref() == Some(&client) {
            return;
        }
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        for p in self.pointer.client_pointers(&client) {
            p.button(serial.into(), time, button, state);
            if p.version() >= 5 {
                p.frame();
            }
        }
    }

    /// Whether both are X11 windows that are still there.
    pub fn wm_x11_both(&self, a: &SurfaceHit, b: &SurfaceHit) -> bool {
        [a, b].into_iter().all(|hit| {
            hit.as_ref()
                .and_then(|(s, _)| s.is_alive().then(|| s.client()).flatten())
                .is_some_and(|c| Some(&c) == self.wm.xwayland.client.as_ref())
        })
    }

    /// The last button held down on `hit` was released.
    pub fn wm_x11_clicked(&mut self, hit: SurfaceHit) {
        self.wm.xwayland.clicked = Some((hit, Instant::now()));
    }

    /// Where the pointer goes for `hit`. Right after a click in an X11
    /// window it stays there, though a menu opened under it or it moved to
    /// another X11 window: Xwayland acts on a leave and an enter at once
    /// but queues the release sent before them. A GTK app then sees the
    /// pointer enter its new menu with the button down, and the release
    /// picks an item and closes it. The X server finds the window under
    /// the pointer by itself.
    pub fn wm_x11_after_click(&self, hit: SurfaceHit) -> SurfaceHit {
        let surface = |hit: &SurfaceHit| hit.as_ref().map(|(s, _)| s.clone());
        match &self.wm.xwayland.clicked {
            Some((on, at))
                if at.elapsed() < AFTER_CLICK
                    && !self.pointer.is_grabbed()
                    && self.pointer.current_focus() == surface(on)
                    && surface(on) != surface(&hit)
                    && self.wm_x11_both(on, &hit) =>
            {
                on.clone()
            }
            _ => hit,
        }
    }

    /// Hook (the active window changed): the menus and tooltips an X11 app
    /// has open go with it. X11 tells an app nothing it would close them
    /// for, so its menu stayed above the window switched to, a fullscreen
    /// one too (as KWin has it), until a click into the app. Now it stays
    /// right above its app's windows, and is on top again with them. One
    /// opened later is above everything: a tray icon's menu belongs to an
    /// app that is not active.
    pub fn wm_x11_popups_follow(&mut self, old: Option<&Window>, new: Option<&Window>) {
        let mut moved = false;
        for p in &self.wm.xwayland.override_redirect {
            let left = if new.is_some_and(|w| x11_popup_of(p, w)) {
                false
            } else if old.is_some_and(|w| x11_popup_of(p, w)) {
                true
            } else {
                continue;
            };
            if WmData::get(p).left_open.replace(left) == left {
                continue;
            }
            moved = true;
            // The X server keeps its own order, by which it gives a window
            // the pointer; one left open gets its place in it with each
            // restack (`wm_x11_restack`).
            if let (false, Some(x), Some(wm)) = (left, p.x11_surface(), &self.wm.xwayland.wm)
                && let Err(e) = wm.restack_override_redirect(x, None, StackMode::ABOVE)
            {
                tracing::debug!("X11 menu: {e}");
            }
        }
        if moved {
            self.wm_restack();
        }
    }

    /// Tells X11 a moved window's position (its popups are placed from
    /// it): `loc` is its client area's, inside the client's shadows.
    pub fn wm_x11_moved(&mut self, w: &Window, loc: Point<i32, Logical>) {
        let Some(x) = w.x11_surface().filter(|x| !x.is_override_redirect()) else {
            return;
        };
        let rect = x11_rect(
            x.gtk_frame_extents(),
            Rectangle::new(loc, w.geometry().size),
        );
        if x.geometry().loc != rect.loc
            && let Err(e) = x.configure(Rectangle::new(rect.loc, x.geometry().size))
        {
            tracing::debug!("X11 configure: {e}");
        }
    }

    /// Tells an X11 window the decoration drawn around it
    /// (`_NET_FRAME_EXTENTS`, which Java and GTK read): the title bar.
    pub fn wm_x11_frame_extents(&self, w: &Window) {
        let Some(x) = w
            .x11_surface()
            .filter(|x| !x.is_override_redirect() && x.alive())
        else {
            return;
        };
        let th = crate::shell::decoration::titlebar_height(&self.config, w);
        if let Err(e) = x.set_frame_extents([0, 0, th, 0]) {
            tracing::debug!("X11 frame extents: {e}");
        }
    }

    /// The client's shadows changed (GTK drops them when maximized or
    /// tiled): the X window is resized around the same client area, as
    /// KWin's `setClientFrameExtents` keeps the frame.
    fn wm_x11_extents_changed(&mut self, w: &Window) {
        let (Some(x), d) = (w.x11_surface(), WmData::get(w)) else {
            return;
        };
        let [l, r, t, b] = d.x11_extents.get();
        if x.gtk_frame_extents() == [l, r, t, b] {
            return;
        }
        let size = x.geometry().size;
        let client = Size::from(((size.w - l - r).max(1), (size.h - t - b).max(1)));
        let loc = self.wm_loc(w);
        self.wm_configure(w, Rectangle::new(loc, client), |_| ());
    }

    /// Gives X11's own window order the shown order (`shown`, bottom first).
    pub fn wm_x11_restack(&mut self, shown: &[Window]) {
        let x11: Vec<X11Surface> = shown
            .iter()
            .filter_map(|w| w.x11_surface().filter(|x| !x.is_override_redirect()).cloned())
            .collect();
        if let (false, Some(wm)) = (x11.is_empty(), self.wm.xwayland.wm.as_mut())
            && let Err(e) = wm.update_stacking_order_upwards(x11.iter())
        {
            tracing::debug!("X11 restack: {e}");
        }
        // Menus left open, each above the managed window it is shown above.
        let mut below = None;
        for w in shown {
            let (Some(x), Some(wm)) = (w.x11_surface(), &self.wm.xwayland.wm) else {
                continue;
            };
            if !x.is_override_redirect() {
                below = Some(x);
            } else if WmData::get(w).left_open.get() {
                let mode = below.map_or(StackMode::BELOW, |_| StackMode::ABOVE);
                if let Err(e) = wm.restack_override_redirect(x, below, mode) {
                    tracing::debug!("X11 menu: {e}");
                }
            }
        }
    }

    /// A Wayland client set a selection: offer it to X11 clients.
    pub fn wm_xwayland_new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<&SelectionSource>,
    ) {
        self.wm_xwayland_offer(ty, source.map(SelectionSource::mime_types));
    }

    /// Offers a Wayland-side selection with `mime_types` (None: cleared)
    /// to X11 clients.
    pub fn wm_xwayland_offer(&mut self, ty: SelectionTarget, mime_types: Option<Vec<String>>) {
        self.wm.xwayland.owned[slot(ty)] = None;
        let Some(wm) = self.wm.xwayland.wm.as_mut() else {
            return;
        };
        if let Err(e) = wm.new_selection(ty, mime_types) {
            tracing::warn!("X11 selection: {e}");
        }
        // `new_selection` leaves its request in the connection's buffer
        // until the next X11 event; an empty restack is the public call that
        // flushes, so X11 clients see the new owner at once.
        if let Err(e) = wm.update_stacking_order_upwards(std::iter::empty::<&X11Surface>()) {
            tracing::debug!("X11 flush: {e}");
        }
    }

    /// Whether the selection with user data `data` is one an X11 client owns.
    pub fn wm_x11_owns(&self, ty: SelectionTarget, data: &Offer) -> bool {
        self.wm.xwayland.owned[slot(ty)]
            .as_ref()
            .is_some_and(|o| Arc::ptr_eq(o, data))
    }

    /// A Wayland client reads a selection an X11 client owns.
    pub fn wm_xwayland_send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        if let Some(wm) = self.wm.xwayland.wm.as_mut()
            && let Err(e) = wm.send_selection(ty, mime_type, fd)
        {
            tracing::warn!("X11 selection transfer: {e}");
        }
    }

    /// `_NET_WM_MOVERESIZE` while a button is held.
    fn wm_x11_grab(&mut self, x: &X11Surface, kind: Kind) {
        let Some(w) = self.wm_x11_window(x) else {
            return;
        };
        let pointer = self.pointer.clone();
        if let Some(start) = pointer.grab_start_data() {
            self.wm_begin_grab(&w, kind, start, SERIAL_COUNTER.next_serial(), true);
        }
    }

    /// Input hook: a key or button was pressed (the X server's user time).
    pub fn wm_x11_user_press(&mut self) {
        self.wm.xwayland.last_press = Some(self.monotonic_now().as_millis() as u32);
    }

    /// Mirrors the WM's state of a managed X11 window onto it: keep
    /// above/below, demands attention, minimized (`_NET_WM_STATE_HIDDEN`)
    /// and its desktop. Called with every window change (`ipc_window_changed`).
    pub fn wm_x11_window_changed(&mut self, w: &Window) {
        let Some(x) = w.x11_surface() else {
            return;
        };
        let d = WmData::get(w);
        if x.is_override_redirect() || !x.alive() || !d.managed.get() {
            return;
        }
        let r = x
            .set_keep_above(d.keep_above.get())
            .and_then(|()| x.set_keep_below(d.keep_below.get()))
            .and_then(|()| x.set_demands_attention(d.urgent.get()))
            .and_then(|()| x.set_suspended(d.minimized.get()))
            .and_then(|()| x.set_desktop(d.desktop.get()));
        if let Err(e) = r {
            tracing::debug!("X11 window state: {e}");
        }
        self.wm_x11_frame_extents(w);
    }

    /// The active window changed: `_NET_ACTIVE_WINDOW` on the root names it
    /// when it is an X11 window.
    pub fn wm_x11_active_changed(&mut self) {
        let x = self
            .active_window
            .as_ref()
            .and_then(|w| w.x11_surface().cloned())
            .filter(|x| !x.is_override_redirect());
        if let Some(wm) = self.wm.xwayland.wm.as_mut()
            && let Err(e) = wm.set_active_window(x.as_ref())
        {
            tracing::debug!("X11 active window: {e}");
        }
    }

    /// The desktops or the work area changed: the root's EWMH desktop
    /// properties follow. The work area is the bounding box of the outputs'
    /// work areas (one rectangle per desktop, as EWMH has it).
    pub fn wm_x11_desktops_changed(&mut self) {
        if self.wm.xwayland.wm.is_none() {
            return;
        }
        let outputs: Vec<_> = self.outputs.iter().map(|o| o.output.clone()).collect();
        let (Some(screen), Some(work_area)) = (
            self.layout_box(),
            outputs
                .iter()
                .map(|o| self.work_area(o))
                .reduce(|a, b| a.merge(b)),
        ) else {
            return;
        };
        let desktops = Desktops {
            names: self
                .wm_desktop_infos()
                .into_iter()
                .map(|d| d.name)
                .collect(),
            current: self.wm.desktop,
            geometry: Size::from((screen.loc.x + screen.size.w, screen.loc.y + screen.size.h)),
            work_area,
        };
        if let Some(wm) = self.wm.xwayland.wm.as_mut()
            && let Err(e) = wm.set_desktops(&desktops)
        {
            tracing::debug!("X11 desktops: {e}");
        }
    }

    /// Where a new X11 window's frame goes when its size hints carry a
    /// position (USPosition or PPosition), as KWin's `manage` honours them
    /// for windows that are not dialogs of a main window or splashes: the
    /// client area where the window put itself (the coordinates of its
    /// configure requests), kept in the work area with its title bar.
    pub fn wm_x11_requested_frame(
        &self,
        w: &Window,
        frame: Size<i32, Logical>,
        titlebar: i32,
    ) -> Option<Point<i32, Logical>> {
        let x = w.x11_surface()?;
        x.size_hints()?.position?;
        if self.wm_parent(w).is_some() || x.window_type() == Some(WmWindowType::Splash) {
            return None;
        }
        let client = x.geometry().loc + w.geometry().loc;
        let loc = Point::from((client.x, client.y - titlebar));
        // A dock or a desktop window stays where it put itself (KWin keeps
        // only other windows in the work area).
        if x11_special(x) {
            return Some(loc);
        }
        let centre = loc + Point::from((frame.w / 2, frame.h / 2));
        let area = self.work_area(&self.output_at(centre.to_f64())?);
        let right = area.loc.x + area.size.w - frame.w;
        let bottom = area.loc.y + area.size.h - frame.h;
        let x = loc.x.min(right).max(area.loc.x);
        let y = loc.y.min(bottom).max(area.loc.y);
        Some((x, y).into())
    }
}

/// How an X11 window takes the keyboard (ICCCM 4.1.7): KWin's
/// `acceptsFocus` (the input hint) and `wantsInput` (the hint or
/// `WM_TAKE_FOCUS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X11Focus {
    /// The input hint: the compositor gives it the focus.
    Give,
    /// No input hint, `WM_TAKE_FOCUS` (globally active): asked to take
    /// the focus, and active once it does (`focus_in`). Java's windows
    /// take it; a Qt window that accepts no focus (the bridge) ignores it.
    Ask,
    /// Neither: never focused nor activated, only raised.
    Never,
}

pub fn x11_focus(accepts_input: bool, take_focus: bool) -> X11Focus {
    match (accepts_input, take_focus) {
        (true, _) => X11Focus::Give,
        (false, true) => X11Focus::Ask,
        (false, false) => X11Focus::Never,
    }
}

/// How `w` takes the keyboard (`Give` for Wayland windows).
pub fn window_focus(w: &Window) -> X11Focus {
    w.x11_surface().map_or(X11Focus::Give, |x| {
        x11_focus(x.accepts_input(), x.supports_take_focus())
    })
}

/// KWin's `isSpecialWindow` for an X11 window's type: never focused when
/// it maps, kept out of the taskbar, pager and switcher (`wm::ipc::skips`;
/// Plasma's task manager lists normal windows and dialogs), and placed
/// where it put itself.
pub fn x11_special(x: &X11Surface) -> bool {
    use smithay::xwayland::xwm::WmWindowType as T;
    matches!(
        x.window_type(),
        Some(
            T::Splash
                | T::Notification
                | T::Toolbar
                | T::Tooltip
                | T::Dock
                | T::Desktop
                | T::OnScreenDisplay
                | T::CriticalNotification
                | T::AppletPopup
        )
    )
}

/// KWin's `detectNoBorder`: the X11 types drawn without a border, and
/// KDE's `_KDE_NET_WM_WINDOW_TYPE_OVERRIDE` flag.
pub fn x11_no_border(x: &X11Surface) -> bool {
    use smithay::xwayland::xwm::WmWindowType as T;
    x.is_override_type()
        || matches!(
            x.window_type(),
            Some(
                T::Desktop
                    | T::Dock
                    | T::Splash
                    | T::Notification
                    | T::CriticalNotification
                    | T::OnScreenDisplay
                    | T::AppletPopup
            )
        )
}

/// KWin's `belongsToLayer` for an X11 window's type; `None` leaves it to
/// the keep states (a splash stays in the normal layer).
pub fn x11_layer(w: &Window) -> Option<caelum_config::StackLayer> {
    use caelum_config::StackLayer as L;
    use smithay::xwayland::xwm::WmWindowType as T;
    match w.x11_surface()?.window_type()? {
        T::Desktop => Some(L::Desktop),
        T::Dock | T::AppletPopup => Some(L::Above),
        T::Tooltip => Some(L::Popup),
        T::OnScreenDisplay => Some(L::Osd),
        T::Notification => Some(L::Notification),
        T::CriticalNotification => Some(L::CriticalNotification),
        _ => None,
    }
}

/// Whether the override-redirect window `p` is part of `w`'s app, made for
/// it or by the same process, and not one meant to be seen over others.
pub fn x11_popup_of(p: &Window, w: &Window) -> bool {
    use smithay::xwayland::xwm::WmWindowType as T;
    let (Some(p), Some(w)) = (p.x11_surface(), w.x11_surface()) else {
        return false;
    };
    let shown_over_others = matches!(
        p.window_type(),
        Some(T::Notification | T::CriticalNotification | T::OnScreenDisplay | T::Dock | T::Desktop)
    );
    !shown_over_others
        && (p.is_transient_for() == Some(w.window_id())
            || p.pid().is_some_and(|pid| w.pid() == Some(pid)))
}

/// Whether an X11 window maps on every desktop: its type puts it there,
/// as Plasma's roles do (`plasma_shell::on_all_desktops`), or it asked.
pub fn x11_on_all_desktops(w: &Window) -> bool {
    use smithay::xwayland::xwm::WmWindowType as T;
    let Some(x) = w.x11_surface() else {
        return false;
    };
    let special = x.window_type().is_some_and(|t| {
        matches!(
            t,
            T::Desktop | T::Dock | T::Notification | T::CriticalNotification | T::OnScreenDisplay
        )
    });
    // Or it asked for all desktops before mapping (`_NET_WM_DESKTOP`
    // 0xFFFFFFFF, KWin's `NET::OnAllDesktops` at manage).
    special || x.requested_desktop().is_ok_and(|d| d == Some(None))
}

/// `area` (the work area of an output at `geo`) less the space one X11
/// window reserves, `strut` as `_NET_WM_STRUT_PARTIAL` orders it, on an X
/// screen of size `root` with its origin at the layout's: each edge's
/// strut is a rectangle of the screen, and one that meets the output
/// moves that edge of its work area (KWin 5's `updateClientArea`; KWin 6
/// ignores X11 struts).
pub fn strut_cut(
    area: Rectangle<i32, Logical>,
    geo: Rectangle<i32, Logical>,
    root: Size<i32, Logical>,
    s: [i32; 12],
) -> Rectangle<i32, Logical> {
    let rect = |x0: i32, y0: i32, x1: i32, y1: i32| {
        Rectangle::<i32, Logical>::from_extremities((x0, y0), (x1, y1))
    };
    let (mut l, mut t) = (area.loc.x, area.loc.y);
    let (mut r, mut b) = (l + area.size.w, t + area.size.h);
    let meets = |e: Rectangle<i32, Logical>| e.size.w > 0 && e.size.h > 0 && e.overlaps(geo);
    let left = rect(0, s[4], s[0], s[5] + 1);
    if s[0] > 0 && meets(left) {
        l = l.max(left.loc.x + left.size.w);
    }
    let right = rect(root.w - s[1], s[6], root.w, s[7] + 1);
    if s[1] > 0 && meets(right) {
        r = r.min(right.loc.x);
    }
    let top = rect(s[8], 0, s[9] + 1, s[2]);
    if s[2] > 0 && meets(top) {
        t = t.max(top.loc.y + top.size.h);
    }
    let bottom = rect(s[10], root.h - s[3], s[11] + 1, root.h);
    if s[3] > 0 && meets(bottom) {
        b = b.min(bottom.loc.y);
    }
    if r <= l || b <= t {
        return area;
    }
    rect(l, t, r, b)
}

/// Whether focus may fall back to `w` when the active window goes: not an
/// X11 window that takes no input, nor a special one.
pub fn takes_fallback_focus(w: &Window) -> bool {
    window_focus(w) != X11Focus::Never && !w.x11_surface().is_some_and(x11_special)
}

/// The X window's rectangle for the client area `rect` (global): the
/// client's shadows (`_GTK_FRAME_EXTENTS`, `ext`) go around it, as an xdg
/// window's geometry sits inside its surface.
pub fn x11_rect(ext: [i32; 4], rect: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    let [l, r, t, b] = ext;
    Rectangle::new(
        (rect.loc.x - l, rect.loc.y - t).into(),
        (rect.size.w + l + r, rect.size.h + t + b).into(),
    )
}

/// An X11 size hint (`size`, its X window's, 0 for none) as a client-area
/// size, less the client's shadows (`ext`).
pub fn x11_client_size(ext: [i32; 4], size: Size<i32, Logical>) -> Size<i32, Logical> {
    let [l, r, t, b] = ext;
    let less = |v: i32, by: i32| if v > 0 { (v - by).max(1) } else { v };
    (less(size.w, l + r), less(size.h, t + b)).into()
}

/// KWin's eavesdropping filter (`XwaylandInputFilter::setMode`): whether
/// X11 clients see the key `sym`, pressed with Ctrl, Alt or Meta held or
/// not, while another client has the keyboard.
pub fn eavesdrops(mode: caelum_config::Eavesdrops, sym: u32, ctrl_alt_meta: bool) -> bool {
    use caelum_config::Eavesdrops as E;
    match mode {
        E::None => false,
        E::NonCharacterKeys => non_character(sym),
        E::Combinations => ctrl_alt_meta || non_character(sym),
        E::All => true,
    }
}

/// The keys KWin counts as non-character (Qt's keys from `Key_Escape`
/// up): keysyms that type no printable character (modifiers, function,
/// navigation and media keys, Return, Tab, Escape), less the input
/// method keys and dead keys KWin leaves out.
fn non_character(sym: u32) -> bool {
    let c = smithay::input::keyboard::xkb::keysym_to_utf32(sym.into());
    let printable = c >= 0x20 && c != 0x7f;
    // Multi_key, Kanji to Eisu_toggle, the Hangul keys and the candidate
    // keys; Mode_switch; the dead keys.
    let input_method =
        (0xff20..=0xff3f).contains(&sym) || sym == 0xff7e || (0xfe50..=0xfe93).contains(&sym);
    !printable && !input_method
}

/// What an X11 activation request (`_NET_ACTIVE_WINDOW`) gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grant {
    Activate,
    Attention,
    Nothing,
}

/// KWin's `RootInfo::changeActiveWindow` with `allowWindowActivation` at
/// KWin's default focus-stealing prevention (Low): a pager or tool
/// (`source` ≠ 1: wmctrl sends 0, xdotool 2) always activates; an
/// application's request activates when no window is active, when the
/// active window is its own, when it gives no timestamp ("when unsure,
/// activation is allowed"), or when its timestamp is no older than the
/// user's last press; else the window demands attention. An application's
/// request for the window that is already active does nothing.
fn x11_activation(
    source: u32,
    already_active: bool,
    someone_active: bool,
    same_app: bool,
    timestamp: u32,
    last_press: Option<u32>,
) -> Grant {
    if source != 1 {
        return Grant::Activate;
    }
    if already_active {
        return Grant::Nothing;
    }
    let fresh = last_press.is_none_or(|p| not_older(timestamp, p));
    if !someone_active || same_app || timestamp == 0 || fresh {
        Grant::Activate
    } else {
        Grant::Attention
    }
}

/// KWin's `NET::timestampCompare(a, b) >= 0` on 32-bit millisecond
/// timestamps that wrap: `a` is not older than `b` when it is equal or at
/// most `2^31 - 2` ms after it.
fn not_older(a: u32, b: u32) -> bool {
    a == b || a.wrapping_sub(b) < 0x7fff_ffff
}

/// The root window's cursor, shown over X11 windows that set none.
fn set_root_cursor(wm: &mut X11Wm, theme: &str, size: u32) {
    let theme = xcursor::CursorTheme::load(theme);
    let image = [CursorIcon::Default.name(), "left_ptr"]
        .iter()
        .find_map(|name| {
            let data = std::fs::read(theme.load_icon(name)?).ok()?;
            let images = xcursor::parser::parse_xcursor(&data)?;
            images
                .into_iter()
                .min_by_key(|i| (i.size as i64 - size as i64).unsigned_abs())
        });
    let Some(img) = image else {
        return;
    };
    let size = Size::from((img.width as u16, img.height as u16));
    let hotspot = Point::from((img.xhot as u16, img.yhot as u16));
    if let Err(e) = wm.set_cursor(&img.pixels_rgba, size, hotspot) {
        tracing::debug!("X11 root cursor: {e}");
    }
}

fn edges(e: ResizeEdge) -> Edges {
    let (left, right, top, bottom) = match e {
        ResizeEdge::Top => (false, false, true, false),
        ResizeEdge::Bottom => (false, false, false, true),
        ResizeEdge::Left => (true, false, false, false),
        ResizeEdge::Right => (false, true, false, false),
        ResizeEdge::TopLeft => (true, false, true, false),
        ResizeEdge::TopRight => (false, true, true, false),
        ResizeEdge::BottomLeft => (true, false, false, true),
        ResizeEdge::BottomRight => (false, true, false, true),
    };
    Edges {
        left,
        right,
        top,
        bottom,
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        // The global exists before Xwayland (its only client) can bind it.
        self.wm
            .xwayland
            .shell
            .as_mut()
            .expect("xwayland_shell global")
    }
}
delegate_xwayland_shell!(State);

impl XwmHandler for State {
    fn xwm_state(&mut self, xwm: XwmId) -> Option<&mut X11Wm> {
        // `None` after `disconnected`; the id check keeps a leftover callback
        // off a later WM, should Xwayland ever be restarted.
        self.wm.xwayland.wm.as_mut().filter(|wm| wm.id() == xwm)
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, x: X11Surface) {
        crate::stats::part("a new X11 window");
        if let Err(e) = x.set_mapped(true) {
            tracing::warn!("mapping X11 window: {e}");
            return;
        }
        let asked = x.requested_states();
        let w = Window::new_x11_window(x);
        WindowData::attach(&w);
        self.wm_icons_ahead(&w);
        // The keep states the client set before mapping, which the rules
        // then check (`wm_rules_mapping`), as KWin's
        // `checkKeepAbove(info->state() & KeepAbove, !isMapped)`.
        let d = WmData::get(&w);
        d.keep_above.set(asked.above);
        d.keep_below.set(asked.below && !asked.above);
        if let Some(x) = w.x11_surface() {
            d.x11_extents.set(x.gtk_frame_extents());
        }
        self.wm_map(w.clone());
        let loc = self.wm_loc(&w);
        self.wm_x11_moved(&w, loc);
        if asked.fullscreen {
            self.wm_set_fullscreen(&w, true, None);
        } else if asked.maximized_horizontal || asked.maximized_vertical {
            self.wm_maximize(&w, asked.maximized_horizontal, asked.maximized_vertical);
        }
        if asked.demands_attention {
            self.wm_set_urgent(&w, true);
        }
        self.wm_x11_window_changed(&w);
        // A dock's strut (`wm_x11_strut_area`).
        self.check_work_areas();
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, x: X11Surface) {
        let loc = x.geometry().loc;
        let w = Window::new_x11_window(x);
        WindowData::attach(&w);
        // The space places its geometry, inside the client's shadows.
        self.space
            .map_element(w.clone(), loc + w.geometry().loc, false);
        self.wm.xwayland.override_redirect.push(w.clone());
        self.fx_popup_added(crate::wm::fx::Key::Window(w));
        self.queue_redraw_all();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_override(&x) {
            self.fx_override_redirect_closed(&w);
            self.space.unmap_elem(&w);
            self.wm.xwayland.override_redirect.retain(|o| *o != w);
            self.queue_redraw_all();
        } else if let Some(w) = self.wm_x11_window(&x) {
            self.wm_unmanage(&w);
            self.check_work_areas();
        }
        if !x.is_override_redirect() {
            let _ = x.set_mapped(false);
        }
    }

    fn destroyed_window(&mut self, xwm: XwmId, x: X11Surface) {
        self.unmapped_window(xwm, x);
    }

    fn ping_acked(&mut self, _xwm: XwmId, x: X11Surface, timestamp: u32) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_pong_x11(&w, timestamp);
        }
    }

    /// A globally active window asked to take the focus took it: it gets
    /// the keyboard and becomes active. Focus a client takes unasked is
    /// left alone.
    fn focus_in(&mut self, _xwm: XwmId, x: X11Surface) {
        let Some(w) = self.wm_x11_window(&x) else {
            return;
        };
        if self.wm.xwayland.take_focus.as_ref() != Some(&w) {
            return;
        }
        self.wm.xwayland.take_focus = None;
        let serial = SERIAL_COUNTER.next_serial();
        self.set_keyboard_focus(Some(KeyboardFocusTarget::Window(w.clone())), serial);
        self.set_active_window(Some(w));
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        x: X11Surface,
        req_x: Option<i32>,
        req_y: Option<i32>,
        req_w: Option<u32>,
        req_h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let Some(w) = self.wm_x11_window(&x) else {
            // Not mapped yet: it may have any geometry it likes.
            let mut g = x.geometry();
            g.loc.x = req_x.unwrap_or(g.loc.x);
            g.loc.y = req_y.unwrap_or(g.loc.y);
            g.size.w = req_w.map_or(g.size.w, |v| v as i32);
            g.size.h = req_h.map_or(g.size.h, |v| v as i32);
            let _ = x.configure(g);
            return;
        };
        let d = WmData::get(&w);
        if d.layout.get() != Layout::Free || d.fullscreen.get() || self.wm.grab.as_ref() == Some(&w)
        {
            // The WM owns its geometry: answer with the current one.
            let _ = x.configure(None);
            return;
        }
        // The request is the X window's; the client area is inside the
        // client's shadows.
        let [l, r, t, b] = x.gtk_frame_extents();
        let loc = self.wm_loc(&w);
        let size = w.geometry().size;
        let size = self.wm_rules_constrain(
            &w,
            (
                req_w.map_or(size.w, |v| v as i32 - l - r),
                req_h.map_or(size.h, |v| v as i32 - t - b),
            )
                .into(),
        );
        let rect = Rectangle::new(
            (
                req_x.map_or(loc.x, |v| v + l),
                req_y.map_or(loc.y, |v| v + t),
            )
                .into(),
            size,
        );
        self.wm_configure(&w, rect, |_| ());
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        x: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        if let Some(w) = self.wm_x11_override(&x) {
            let loc = geometry.loc + w.geometry().loc;
            self.space.map_element(w, loc, false);
            self.wm_restack();
            self.queue_redraw_all();
        }
    }

    fn property_notify(&mut self, _xwm: XwmId, x: X11Surface, property: WmWindowProperty) {
        // `_NET_WM_WINDOW_OPACITY` (`fx::alpha`), override-redirect
        // windows' too: xembedsniproxy's containers set 0. The bounding
        // shape too (`wm::shape`).
        if matches!(
            property,
            WmWindowProperty::Opacity | WmWindowProperty::Shape
        ) {
            self.queue_redraw_all();
        }
        let Some(w) = self.wm_x11_window(&x) else {
            return;
        };
        match property {
            WmWindowProperty::Title => {
                self.wm_title_changed(&w);
                self.ipc_window_changed(&w);
            }
            WmWindowProperty::Class => {
                self.wm_rules_class_changed(&w);
                self.ipc_window_changed(&w);
            }
            WmWindowProperty::MotifHints => {
                self.wm_redraw_window(&w);
                self.wm_x11_frame_extents(&w);
            }
            WmWindowProperty::GtkFrameExtents => self.wm_x11_extents_changed(&w),
            WmWindowProperty::NormalHints => self.wm_limits_changed(&w),
            // ICCCM's urgency hint (GTK's `set_urgency_hint`, Chromium's
            // flash frame) asks for attention; activation ends it (KWin's
            // `updateUrgency`).
            WmWindowProperty::Hints => {
                if x.hints().is_some_and(|h| h.urgent) {
                    self.wm_set_urgent(&w, true);
                }
            }
            WmWindowProperty::TransientFor => self.ipc_window_changed(&w),
            WmWindowProperty::Strut => self.check_work_areas(),
            // Its title bar's icon, the switcher's and the shell's.
            WmWindowProperty::Icon => {
                self.wm_redraw_window(&w);
                self.ipc_window_changed(&w);
            }
            // A type set after mapping: its layer, border and lists.
            WmWindowProperty::WindowType => {
                self.wm_update_layer(&w);
                self.wm_restack();
                self.wm_redraw_window(&w);
                self.wm_skips_changed(&w);
            }
            _ => {}
        }
    }

    fn skip_state_changed(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_skips_changed(&w);
        }
    }

    fn modal_state_changed(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.modality_changed(&w, x.is_popup());
        }
    }

    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        x: X11Surface,
        source: u32,
        timestamp: u32,
        current: Option<X11Surface>,
    ) {
        let Some(w) = self.wm_x11_window(&x) else {
            return;
        };
        let active = self.active_window.clone();
        let pid = self.wm_pid(&w);
        // Its own process has the active window, or it names the active
        // window as its own (KWin's second `allowWindowActivation`).
        let same_app = active.as_ref().is_some_and(|a| {
            (pid.is_some() && self.wm_pid(a) == pid)
                || current.as_ref().is_some_and(|c| a.x11_surface() == Some(c))
        });
        let grant = x11_activation(
            source,
            active.as_ref() == Some(&w),
            active.is_some(),
            same_app,
            timestamp,
            self.wm.xwayland.last_press,
        );
        match grant {
            Grant::Activate => self.wm_activate(&w),
            Grant::Attention => self.wm_set_urgent(&w, true),
            Grant::Nothing => {}
        }
    }

    fn keep_above_request(&mut self, _xwm: XwmId, x: X11Surface, above: bool) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_keep_above(&w, above);
        }
    }

    fn keep_below_request(&mut self, _xwm: XwmId, x: X11Surface, below: bool) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_keep_below(&w, below);
        }
    }

    fn demands_attention_request(&mut self, _xwm: XwmId, x: X11Surface, demands: bool) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_urgent(&w, demands);
        }
    }

    fn close_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_close(&w);
        }
    }

    fn desktop_request(&mut self, _xwm: XwmId, x: X11Surface, desktop: Option<u32>) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_window_to_desktop(&w, desktop);
        }
    }

    fn current_desktop_request(&mut self, _xwm: XwmId, desktop: u32) {
        self.wm_switch_desktop(desktop);
    }

    fn maximize_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_maximized(&w, true);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_maximized(&w, false);
        }
    }

    /// One axis (`vendor/smithay-x11-maximize-axes.patch`): KWin's
    /// `X11Window::maximize(mode)` from `NETWinInfo::changeState`.
    fn maximize_axes_request(&mut self, _xwm: XwmId, x: X11Surface, h: bool, v: bool) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_maximize(&w, h, v);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_fullscreen(&w, true, None);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_fullscreen(&w, false, None);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_set_minimized(&w, true);
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, x: X11Surface) {
        if let Some(w) = self.wm_x11_window(&x) {
            self.wm_activate(&w);
        }
    }

    fn resize_request(&mut self, _xwm: XwmId, x: X11Surface, _button: u32, edge: ResizeEdge) {
        self.wm_x11_grab(&x, Kind::Resize(edges(edge)));
    }

    fn move_request(&mut self, _xwm: XwmId, x: X11Surface, _button: u32) {
        self.wm_x11_grab(&x, Kind::Move);
    }

    /// X11 clients may read or take a selection only while one of their
    /// windows has the keyboard.
    fn allow_selection_access(&mut self, xwm: XwmId, _selection: SelectionTarget) -> bool {
        let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
        matches!(focus, Some(KeyboardFocusTarget::Window(w))
            if w.x11_surface().is_some_and(|x| x.xwm_id() == Some(xwm)))
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        let result = match selection {
            SelectionTarget::Clipboard => {
                // The compositor's own text (`SetClipboard`), else a client's.
                let offer = current_data_device_selection_userdata(&self.seat).map(|o| o.clone());
                if let Some(offer) = offer
                    && !self.wm_x11_owns(selection, &offer)
                {
                    self.clipboard_send(selection, mime_type, fd, &offer);
                    return;
                }
                request_data_device_client_selection(&self.seat, mime_type, fd)
                    .map_err(|e| e.to_string())
            }
            SelectionTarget::Primary => request_primary_client_selection(&self.seat, mime_type, fd)
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = result {
            tracing::debug!("selection for X11: {e}");
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        let dh = self.display_handle.clone();
        let marker: Offer = Arc::default();
        self.wm.xwayland.owned[slot(selection)] = Some(marker.clone());
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(&dh, &self.seat, mime_types, marker);
                // A compositor-side selection: Smithay runs no
                // `SelectionHandler::new_selection`, so the history is told here.
                self.clipboard_x11_selection(true);
            }
            SelectionTarget::Primary => set_primary_selection(&dh, &self.seat, mime_types, marker),
        }
    }

    /// Clears the Wayland selection only while it is still the X11 one.
    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        let dh = self.display_handle.clone();
        let current = match selection {
            SelectionTarget::Clipboard => {
                current_data_device_selection_userdata(&self.seat).map(|o| o.clone())
            }
            SelectionTarget::Primary => {
                current_primary_selection_userdata(&self.seat).map(|o| o.clone())
            }
        };
        if !current.is_some_and(|o| self.wm_x11_owns(selection, &o)) {
            return;
        }
        self.wm.xwayland.owned[slot(selection)] = None;
        match selection {
            SelectionTarget::Clipboard => {
                clear_data_device_selection(&dh, &self.seat);
                self.clipboard_x11_selection(false);
            }
            SelectionTarget::Primary => clear_primary_selection(&dh, &self.seat),
        }
    }

    /// Xwayland is gone, and the X11 apps with it: their windows close,
    /// and it is started again for the next ones, as KWin does. Without
    /// that no X11 app would start until the next login.
    fn disconnected(&mut self, xwm: XwmId) {
        crate::watchdog::x11_connection(None);
        self.cleared_selection(xwm, SelectionTarget::Clipboard);
        self.cleared_selection(xwm, SelectionTarget::Primary);
        let gone: Vec<X11Surface> = (self.wm.stack.iter())
            .chain(&self.wm.xwayland.override_redirect)
            .filter_map(|w| w.x11_surface().cloned())
            .collect();
        for x in gone {
            self.destroyed_window(xwm, x);
        }
        let s = &mut self.wm.xwayland;
        s.wm = None;
        s.client = None;
        s.take_focus = None;
        s.eaves_keys.clear();
        s.eaves_mods = SerializedMods::default();
        // The lock of the display number goes with it.
        if let Some(token) = s.server.take() {
            self.loop_handle.remove(token);
        }
        let now = Instant::now();
        s.crashes.retain(|t| now - *t < CRASH_WINDOW);
        s.crashes.push(now);
        let n = s.crashes.len();
        if n > MAX_CRASHES {
            tracing::warn!("Xwayland is gone {n} times in {CRASH_WINDOW:?}: not started again");
            return;
        }
        tracing::warn!("Xwayland is gone; starting it again");
        self.wm_start_xwayland();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn struts_cut_the_outputs_they_meet() {
        let root = Size::from((3840, 1080));
        let left_out = r(0, 0, 1920, 1080);
        let right_out = r(1920, 0, 1920, 1080);
        // A bottom dock 40 high along the left output only.
        let mut s = [0; 12];
        s[3] = 40;
        s[10] = 0;
        s[11] = 1919;
        assert_eq!(strut_cut(left_out, left_out, root, s), r(0, 0, 1920, 1040));
        assert_eq!(strut_cut(right_out, right_out, root, s), right_out);
        // A top strut along the whole screen (`_NET_WM_STRUT`) cuts both.
        let mut s = [0; 12];
        s[2] = 30;
        s[9] = 0x7fff;
        assert_eq!(
            strut_cut(right_out, right_out, root, s),
            r(1920, 30, 1920, 1050)
        );
        // A left strut moves the left edge; an area already smaller keeps
        // its own edge when the strut lies inside it.
        let mut s = [0; 12];
        s[0] = 50;
        s[5] = 1079;
        assert_eq!(
            strut_cut(r(0, 0, 1920, 1040), left_out, root, s),
            r(50, 0, 1870, 1040)
        );
        assert_eq!(
            strut_cut(r(100, 0, 1820, 1080), left_out, root, s),
            r(100, 0, 1820, 1080)
        );
    }

    #[test]
    fn client_areas_sit_inside_the_shadows() {
        // gtk3-widget-factory's extents and frame in the headless session.
        let ext = [26, 26, 23, 29];
        let client = Rectangle::new((292, 170).into(), (1336, 740).into());
        assert_eq!(
            x11_rect(ext, client),
            Rectangle::new((266, 147).into(), (1388, 792).into())
        );
        assert_eq!(x11_rect([0; 4], client), client);
        // A hint of 0 stays "none"; one inside the shadows keeps a pixel.
        assert_eq!(x11_client_size(ext, (400, 0).into()), (348, 0).into());
        assert_eq!(x11_client_size(ext, (10, 10).into()), (1, 1).into());
    }

    #[test]
    fn eavesdrop_filters_are_kwins() {
        use caelum_config::Eavesdrops as E;
        let (a, ctrl_l, f5, ret, dead_acute, kanji) =
            (0x61, 0xffe3, 0xffc2, 0xff0d, 0xfe51, 0xff21);
        // Combinations (the default): non-character keys, and any key
        // with Ctrl, Alt or Meta; not a plain letter.
        assert!(!eavesdrops(E::Combinations, a, false));
        assert!(eavesdrops(E::Combinations, a, true));
        for k in [ctrl_l, f5, ret] {
            assert!(eavesdrops(E::Combinations, k, false));
        }
        // Dead keys and input-method keys stay with the focused client.
        assert!(!eavesdrops(E::NonCharacterKeys, dead_acute, false));
        assert!(!eavesdrops(E::NonCharacterKeys, kanji, false));
        assert!(!eavesdrops(E::NonCharacterKeys, a, true));
        assert!(eavesdrops(E::All, a, false));
        assert!(!eavesdrops(E::None, f5, true));
        // Space and keypad digits type characters.
        assert!(!eavesdrops(E::NonCharacterKeys, 0x20, false));
        assert!(!eavesdrops(E::NonCharacterKeys, 0xffb0, false));
    }

    #[test]
    fn icccm_focus_models() {
        // Passive and locally active: given the focus.
        assert_eq!(x11_focus(true, false), X11Focus::Give);
        assert_eq!(x11_focus(true, true), X11Focus::Give);
        // Globally active (Java, the bridge): asked.
        assert_eq!(x11_focus(false, true), X11Focus::Ask);
        // No input: never.
        assert_eq!(x11_focus(false, false), X11Focus::Never);
    }

    #[test]
    fn setup_programs_run_in_name_order_then_plasmas() {
        let dir = std::env::temp_dir().join(format!("caelum-xsetup-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let make = |name: &str, mode: u32| {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        let b = make("20-b", 0o755);
        let a = make("10-a", 0o755);
        let note = make("README", 0o644);
        let last = std::env::temp_dir().join(format!("caelum-plasma-{}", std::process::id()));
        std::fs::write(&last, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&last, std::fs::Permissions::from_mode(0o755)).unwrap();

        let want = [a.clone(), b.clone(), last.clone()];
        assert_eq!(programs_in(&dir, Some(&last)), want);
        // A missing directory or program is no program.
        let none = dir.join("none");
        assert!(programs_in(&none, Some(&none)).is_empty());

        for p in [&a, &b, &note, &last] {
            std::fs::remove_file(p).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn tools_always_activate() {
        // wmctrl sends source 0, xdotool 2; a stale timestamp does not matter.
        for source in [0, 2] {
            assert_eq!(
                x11_activation(source, false, true, false, 5, Some(1000)),
                Grant::Activate
            );
            assert_eq!(
                x11_activation(source, true, true, true, 0, None),
                Grant::Activate
            );
        }
    }

    #[test]
    fn applications_follow_focus_stealing_prevention() {
        let app =
            |active, someone, same, ts, press| x11_activation(1, active, someone, same, ts, press);
        assert_eq!(app(true, true, true, 10, Some(5)), Grant::Nothing);
        assert_eq!(app(false, false, false, 10, Some(500)), Grant::Activate);
        assert_eq!(app(false, true, true, 10, Some(500)), Grant::Activate);
        assert_eq!(app(false, true, false, 0, Some(500)), Grant::Activate);
        assert_eq!(app(false, true, false, 500, Some(500)), Grant::Activate);
        assert_eq!(app(false, true, false, 501, Some(500)), Grant::Activate);
        assert_eq!(app(false, true, false, 499, Some(500)), Grant::Attention);
        assert_eq!(app(false, true, false, 10, None), Grant::Activate);
    }

    #[test]
    fn timestamps_wrap_as_kwin_compares_them() {
        // Across the 2^32 wrap: 5 ms after the wrap is newer than 6 ms before it.
        assert!(not_older(5, u32::MAX - 5));
        assert!(!not_older(u32::MAX - 5, 5));
        // KWin's bound: 2^31 - 2 ms newer still reads as newer, 2^31 - 1 does not.
        assert!(not_older(0x7fff_fffe, 0));
        assert!(!not_older(0x7fff_ffff, 0));
        // Past the bound the comparison is wrong:
        // 0 reads as newer than 2^31 + 2.
        assert!(not_older(0, 0x8000_0002));
    }
}
