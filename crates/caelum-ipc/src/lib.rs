//! The messages between Caelum's compositor and its clients (the shell, the
//! session manager and command-line tools).
//!
//! The compositor listens on a Unix socket, [`caelum_config::paths::ipc_socket`].
//! Each message is one line of JSON. A client sends [`Request`]s; after
//! [`Request::Subscribe`] the compositor sends a [`Event::Snapshot`] and then
//! an [`Event`] for every change, so a panel never has to poll.
//!
//! JSON lines cost microseconds per message at the rates involved (window
//! and title changes, a few per second at most) and can be read with
//! `socat`, so the format is chosen for debugging rather than speed.

use caelum_config::{Action, TileNode};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

pub use caelum_config::{ScreenshotRegion, Vrr};

/// Bumped when a message changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 1;

/// A rectangle in global logical coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// A toplevel window, as the taskbar, pager and window list see it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Stable for the window's lifetime, never reused within a session.
    pub id: u64,
    /// Wayland app id, or the X11 WM_CLASS class for Xwayland windows.
    pub app_id: String,
    pub title: String,
    pub pid: Option<i32>,
    /// The virtual desktop it is on; `None` means all desktops.
    pub desktop: Option<u32>,
    /// Connector name of the output holding most of it.
    pub output: Option<String>,
    /// Frame geometry, including server-side decorations.
    pub geometry: Rect,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub urgent: bool,
    pub keep_above: bool,
    pub xwayland: bool,
    /// Ids of the activities it is on; empty means all of them.
    #[serde(default)]
    pub activities: Vec<String>,
    /// Left out of the taskbar, the window list and the pager (Plasma's
    /// `set_skip_taskbar`, as Plasma's task models read KWin's flag).
    #[serde(default)]
    pub skip_taskbar: bool,
    /// Left out of the window switcher and the overview (Plasma's
    /// `set_skip_switcher`).
    #[serde(default)]
    pub skip_switcher: bool,
    /// Kept below other windows (KWin's `keepBelow`).
    #[serde(default)]
    pub keep_below: bool,
    /// Left out of the pager (X11's `_NET_WM_STATE_SKIP_PAGER`).
    #[serde(default)]
    pub skip_pager: bool,
    /// The window this one is a transient (dialog) of, if that window is
    /// managed: its xdg_toplevel parent or X11 `WM_TRANSIENT_FOR`.
    #[serde(default)]
    pub parent: Option<u64>,
    /// Without title bar and frame (KWin's `noBorder`).
    #[serde(default)]
    pub no_border: bool,
    /// Left out of screenshots and screen recordings (KWin's
    /// `excludeFromCapture`).
    #[serde(default)]
    pub exclude_from_capture: bool,
    /// The window's own icon as a PNG file: an X11 window's
    /// `_NET_WM_ICON` (Wine and Proton windows have no desktop entry).
    /// KWin shows it when the desktop entry names no icon.
    #[serde(default)]
    pub icon: Option<String>,
}

/// An activity (Plasma's activities: sets of windows to switch between).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityInfo {
    pub id: String,
    pub name: String,
    /// Freedesktop icon name.
    pub icon: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DesktopInfo {
    pub index: u32,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub preferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// Connector name, e.g. `DP-3`.
    pub name: String,
    pub make: String,
    pub model: String,
    pub enabled: bool,
    /// Position and size in the global logical layout.
    pub logical: Rect,
    /// The area left for windows after panels' exclusive zones.
    pub work_area: Rect,
    pub mode: Mode,
    pub modes: Vec<Mode>,
    pub scale: f64,
    pub vrr_capable: bool,
    pub vrr: Vrr,
    /// Its place in KWin's output order, from 1 (the primary screen); 0:
    /// not in it.
    #[serde(default)]
    pub priority: u32,
}

/// Client to compositor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum Request {
    /// Start receiving a [`Event::Snapshot`] and every later change.
    Subscribe {
        client: String,
        version: u32,
    },
    ActivateWindow {
        id: u64,
    },
    CloseWindow {
        id: u64,
    },
    SetMinimized {
        id: u64,
        minimized: bool,
    },
    ToggleMaximize {
        id: u64,
    },
    /// `None` toggles.
    ShowDesktop {
        show: Option<bool>,
    },
    SwitchDesktop {
        index: u32,
    },
    /// `None` puts the window on all desktops.
    MoveWindowToDesktop {
        id: u64,
        desktop: Option<u32>,
    },
    /// Run any shortcut action as if its keys were pressed.
    RunAction {
        action: Action,
    },
    /// Keep the screens on and unlocked while set (the "block sleep" toggle).
    InhibitIdle {
        inhibit: bool,
    },
    ConfigureOutput {
        name: String,
        enabled: Option<bool>,
        mode: Option<Mode>,
        scale: Option<f64>,
        position: Option<[i32; 2]>,
        vrr: Option<Vrr>,
    },
    /// Offer `text` as the clipboard selection (restoring a history entry).
    SetClipboard {
        text: String,
    },
    /// Write a PNG of `region` to `path`; answered with [`Event::Reply`].
    Screenshot {
        region: ScreenshotRegion,
        path: String,
    },
    SetDwellClick {
        enabled: bool,
    },
    ReloadConfig,
    /// End the session: the compositor closes its clients and exits.
    Quit,
    // Added for window management.
    /// Run an action on window `id` as if it were active (the window menu).
    WindowAction {
        id: u64,
        action: Action,
        /// Chosen in the window menu: Fullscreen and No Titlebar and Frame
        /// first show KWin's prompt (`UserActionsMenu::slotWindowOperation`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        menu: bool,
    },
    /// Select `id` in the open switcher (pointer over the shell's list).
    SwitcherSelect {
        id: u64,
    },
    /// Close the switcher; `activate` activates the selection (a click).
    SwitcherClose {
        #[serde(default)]
        activate: bool,
    },
    /// Cast `source` to a PipeWire stream the compositor produces. Answered
    /// with [`Event::ScreencastStarted`], or a failed [`Event::Reply`]. The
    /// cast lasts until [`Request::StopScreencast`] or until this connection
    /// closes, so a client that dies cannot leave a cast running.
    StartScreencast {
        source: CastSource,
        #[serde(default)]
        cursor: CursorMode,
    },
    /// Answered with [`Event::ScreencastStopped`].
    StopScreencast {
        stream: u64,
    },
    /// Let the user drag out a rectangle on screen; answered with [`Event::AreaPicked`].
    PickArea,
    /// Let the user click a pixel on screen; answered with [`Event::ColorPicked`].
    PickColor,
    /// Write a PNG of `source` to `path`: [`Request::Screenshot`] for any cast
    /// source (an output, a window's contents, a rectangle the user picked).
    /// Answered with [`Event::Reply`] carrying the path.
    ScreenshotSource {
        source: CastSource,
        path: String,
    },
    /// Use this custom tile layout now (the tile editor). `remap[i]` is the
    /// new leaf of windows in old leaf `i`; `None` (or past the end) puts
    /// them in the leaf under their centre. Not saved to the config file.
    SetTileLayout {
        tiles: TileNode,
        padding: u32,
        #[serde(default)]
        remap: Vec<Option<u32>>,
    },
    /// Make this activity current.
    SwitchActivity {
        id: String,
    },
    /// Put a window on these activities (empty: all).
    SetWindowActivities {
        id: u64,
        activities: Vec<String>,
    },
    // Added for remote input (the portal's RemoteDesktop sessions).
    /// This connection drives a remote-desktop session that may put input
    /// into the seat; `devices` are the portal's bits (1 keyboard, 2
    /// pointer). The grant lasts until the connection closes, which also
    /// releases every key and button the session still holds.
    RemoteDesktop {
        devices: u32,
    },
    /// Input from this connection's session; needs [`Request::RemoteDesktop`].
    RemoteInput {
        input: RemoteInput,
    },
    /// The next connection from this process to the compositor's EIS
    /// socket belongs to this connection's session (`ConnectToEIS`).
    /// Answered with an [`Event::Reply`] carrying the socket's path; the
    /// EIS connection ends when this connection does.
    ExpectEis,
    // Added for the lock screen.
    /// Turn every screen off once no key is held (kscreenlocker does this
    /// on Escape's release); the next input turns them on again.
    ScreensOff,
    // Added for motion and the overview's search (gap-switcher-thumbs).
    /// An application is starting: the cursor shows its icon bouncing (KWin's
    /// startup feedback) until a window of `app_id` is active, or 5 s.
    StartupFeedback {
        app_id: String,
    },
    /// The launcher's matches for [`Event::OverviewSearch`] `serial`, in
    /// order; the overview shows the latest serial's. Later answers for the
    /// same serial follow as runners reply.
    OverviewResults {
        serial: u64,
        #[serde(default)]
        matches: Vec<SearchMatch>,
        /// Runners are still answering: another answer for `serial` will
        /// follow (Kickoff's `runnerModel.querying`, for its Enter wait).
        #[serde(default)]
        pending: bool,
    },
    // Added for shortcuts applications register at runtime.
    /// Replace this connection's global shortcut grabs. A key that matches
    /// one is kept from clients and answered on this connection with
    /// [`Event::GlobalShortcut`]; the compositor's own shortcuts come
    /// first. The grabs end with the connection.
    SetGlobalShortcuts { grabs: Vec<GlobalGrab> },
    // Added for tile layouts per desktop and output.
    /// As [`Request::SetTileLayout`], for virtual desktop `desktop` on the
    /// output named `output` only (KWin keeps a layout per pair).
    SetTileSet {
        desktop: u32,
        output: String,
        tiles: TileNode,
        padding: u32,
        #[serde(default)]
        remap: Vec<Option<u32>>,
    },
    // Added for the launcher.
    /// An xdg-activation token that may activate a window, answered with an
    /// [`Event::Reply`] carrying it (KRunner hands a D-Bus runner its
    /// window's token with `SetActivationToken` before `Run`).
    ActivationToken,
    /// How the session's frames went: frames, late frames, their times, and
    /// the slowest turns of the event loop. Answered with an
    /// [`Event::Reply`] carrying text for people.
    Frames,
    // Added for Plasma's activity manager.
    /// Create an activity in Plasma's activity manager (while
    /// [`Event::ActivitiesChanged`] says `managed`).
    AddActivity { name: String },
    /// Remove an activity from Plasma's activity manager; it keeps the
    /// last one.
    RemoveActivity { id: String },
    // Added for the window menu's Set Window Shortcut….
    /// Give window `id` this shortcut (Caelum's key syntax), or none. It is
    /// taken only when free (no shortcut, grab or other window has it);
    /// otherwise the window is left without one, and a rule that forces
    /// one wins (KWin's `Window::setShortcut`).
    SetWindowShortcut {
        id: u64,
        #[serde(default)]
        keys: Option<String>,
    },
}

/// One input event of a remote-desktop session (the portal's `Notify*`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteInput {
    /// Relative motion in logical pixels.
    PointerMotion { dx: f64, dy: f64 },
    /// To a point of the global layout, in logical pixels.
    PointerMotionAbsolute { x: f64, y: f64 },
    /// An evdev button code (`BTN_LEFT` is 0x110).
    PointerButton { button: u32, pressed: bool },
    /// Smooth scrolling in logical pixels; `finish` ends the scroll.
    PointerAxis {
        dx: f64,
        dy: f64,
        #[serde(default)]
        finish: bool,
    },
    /// Wheel notches; `axis` 0 is vertical, 1 horizontal (the portal's numbering).
    PointerAxisDiscrete { axis: u32, steps: i32 },
    /// An evdev key code.
    KeyboardKeycode { keycode: u32, pressed: bool },
    /// A keysym, typed with the key (and Shift or AltGr) that makes it.
    KeyboardKeysym { keysym: u32, pressed: bool },
    /// A finger down at a point of the global layout; `slot` is the
    /// sender's own number for it (needs the touch device, 4).
    TouchDown { slot: u32, x: f64, y: f64 },
    /// Finger `slot` moves to a point of the global layout.
    TouchMotion { slot: u32, x: f64, y: f64 },
    /// Finger `slot` lifts.
    TouchUp { slot: u32 },
}

/// One key sequence a client grabs ([`Request::SetGlobalShortcuts`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalGrab {
    /// The client's name for it, echoed in [`Event::GlobalShortcut`].
    pub id: u32,
    /// One to four chords pressed in turn, in the config's key notation
    /// (`Super+Shift+k`, `XF86AudioPlay`, a lone `Super`). Earlier chords
    /// of a sequence still reach the focused client.
    pub keys: Vec<String>,
    /// It may fire while the session is locked (the lock screen's
    /// allow-list), except from a printable key without a modifier.
    #[serde(default)]
    pub while_locked: bool,
}

/// What happened to a grabbed key ([`Event::GlobalShortcut`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyPhase {
    Pressed,
    /// Auto-repeat while held, at the keyboard's repeat delay and rate.
    Repeated,
    Released,
}

/// What a screen cast shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CastSource {
    /// A whole output, by connector name.
    Output { name: String },
    /// One window's contents (without what overlaps it), following it as it
    /// moves and resizes.
    Window { id: u64 },
    /// A fixed rectangle of the global layout, in logical pixels.
    Area { rect: Rect },
}

/// How a screen cast shows the pointer (the portal's cursor modes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorMode {
    #[default]
    Hidden,
    /// Drawn into the frames.
    Embedded,
    /// Sent beside the frames as PipeWire cursor metadata.
    Metadata,
}

/// Compositor to client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The full state, sent once after [`Request::Subscribe`].
    Snapshot {
        version: u32,
        windows: Vec<WindowInfo>,
        desktops: Vec<DesktopInfo>,
        current_desktop: u32,
        active_window: Option<u64>,
        outputs: Vec<OutputInfo>,
        show_desktop: bool,
        locked: bool,
    },
    WindowAdded {
        window: WindowInfo,
    },
    WindowChanged {
        window: WindowInfo,
    },
    WindowRemoved {
        id: u64,
    },
    ActiveWindow {
        id: Option<u64>,
    },
    DesktopsChanged {
        desktops: Vec<DesktopInfo>,
        current: u32,
    },
    OutputsChanged {
        outputs: Vec<OutputInfo>,
    },
    ShowDesktopChanged {
        shown: bool,
    },
    /// A shortcut whose action belongs to the shell (launcher, volume, media).
    Action {
        action: Action,
    },
    /// The clipboard now holds this text.
    Clipboard {
        text: String,
    },
    Locked {
        locked: bool,
    },
    /// The answer to a request that has one, or to a malformed request.
    Reply {
        ok: bool,
        message: Option<String>,
    },
    // Added for window management.
    /// Alt+Tab: the switcher is open (or its selection moved). `windows`
    /// are ids in focus-chain order; `selected` indexes into them. The
    /// shell draws it; the compositor keeps the keyboard and the order.
    Switcher {
        #[serde(default)]
        windows: Vec<u64>,
        #[serde(default)]
        selected: u32,
    },
    /// The switcher closed (committed or cancelled).
    SwitcherClosed,
    /// Show the window operations menu for `id` at `x, y` (global logical).
    WindowMenu {
        id: u64,
        #[serde(default)]
        x: i32,
        #[serde(default)]
        y: i32,
        /// The window cannot be resized (KWin's `isResizable`): the menu's
        /// Resize and Maximize are disabled.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fixed_size: bool,
        /// A window rule decides the decoration: the menu's No Titlebar and
        /// Frame is disabled (KWin's `userCanSetNoBorder`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_border_fixed: bool,
        /// A window rule forces the window's shortcut: the menu's Set Window
        /// Shortcut… is disabled (KWin's `checkShortcut`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shortcut_fixed: bool,
    },
    /// The answer to [`Request::StartScreencast`]: the stream exists and
    /// consumers may connect to PipeWire node `node_id`.
    ScreencastStarted {
        stream: u64,
        node_id: u32,
        /// The node's `object.serial`, when PipeWire has told it.
        #[serde(default)]
        serial: Option<u64>,
        /// Where the cast's source is in the global layout (for a window, its
        /// size), in logical pixels.
        logical: Rect,
    },
    /// The cast ended: stopped, or its source went away (output unplugged,
    /// window closed). Sent on the connection that started it.
    ScreencastStopped {
        stream: u64,
    },
    /// The answer to [`Request::PickArea`]; `None` when the user cancelled.
    AreaPicked {
        rect: Option<Rect>,
    },
    /// The answer to [`Request::PickColor`] as sRGB channels in 0..=1;
    /// `None` when the user cancelled.
    ColorPicked {
        color: Option<[f64; 3]>,
    },
    /// The activities, the current one, and their last-used order (most
    /// recent first; kept as it was while a walk is going on). Sent after
    /// the snapshot and on every change. `walking`: the walk shortcut's
    /// modifier is held (Plasma shows its activity switcher meanwhile).
    ActivitiesChanged {
        activities: Vec<ActivityInfo>,
        current: String,
        recent: Vec<String>,
        walking: bool,
        /// Plasma's activity manager keeps the list: activities are created
        /// and removed with [`Request::AddActivity`] and
        /// [`Request::RemoveActivity`], not in the config file.
        #[serde(default)]
        managed: bool,
    },
    /// A key grabbed with [`Request::SetGlobalShortcuts`] went down,
    /// repeated or came up; sent only on the grabbing connection. A
    /// modifier-only grab is pressed and released when the modifiers are
    /// let go. `time_ms`: the compositor's monotonic clock.
    GlobalShortcut {
        id: u32,
        phase: KeyPhase,
        #[serde(default)]
        time_ms: u32,
    },
    // Added for the overview's search (gap-switcher-thumbs).
    /// The overview's search text changed. KWin's overview shows KRunner's
    /// matches when no window matches; answer with
    /// [`Request::OverviewResults`] for `serial`. An empty query clears.
    OverviewSearch {
        serial: u64,
        query: String,
    },
    /// The user picked match `id` of the results for `serial`: run it (the
    /// overview closes).
    OverviewRun {
        serial: u64,
        id: String,
    },
    // Added for System Settings.
    /// The compositor has re-read caelum.toml and applied it (a System
    /// Settings change, `caelum-msg reload`): clients re-read what they
    /// take from it, as Plasma's follow KGlobalSettings' `notifyChange`.
    ConfigReloaded,
    /// A window rang the system bell (`xdg_system_bell_v1`), as KWin's
    /// `systembell` effect counts a ring: at most one per 100 ms. The shell
    /// plays the sound (`kaccessrc [Bell]`).
    Bell,
    // Added for the window menu's Set Window Shortcut….
    /// Ask for window `id`'s own shortcut, which activates it: a key
    /// recorder with its top-left at `x, y` (global logical: the window's
    /// client area, KWin's `setupWindowShortcut`), showing `keys`, the one
    /// it has. OK answers with [`Request::SetWindowShortcut`]; cancelling
    /// sends nothing.
    WindowShortcutDialog {
        id: u64,
        x: i32,
        y: i32,
        #[serde(default)]
        keys: Option<String>,
    },
    // Added for the wallpaper (wp-deskloop).
    /// Whether any pixel of `output`'s background layer (the wallpaper) is
    /// on screen, from the compositor's occlusion of its last frame: false
    /// while windows cover it, the screen is locked or the output is off.
    /// Sent after the snapshot for every output that has drawn a frame,
    /// then on every change. A live wallpaper animates only while true.
    BackgroundVisible {
        output: String,
        visible: bool,
    },
}

/// One launcher match shown in the overview.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    /// What [`Event::OverviewRun`] names it by.
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub subtext: String,
    /// An icon name from the icon theme.
    #[serde(default)]
    pub icon: String,
    /// The group it is shown under (KRunner's match category).
    #[serde(default)]
    pub category: String,
    /// `QueryMatch::isMultiLine()`: Milou word-wraps `text` with no line
    /// limit (it may hold `\n` line breaks); otherwise it is one line.
    #[serde(default)]
    pub multiline: bool,
}

/// One message as a JSON line.
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    // Serializing these plain enums cannot fail.
    let mut v = serde_json::to_vec(msg).unwrap_or_default();
    v.push(b'\n');
    v
}

/// Splits a byte stream into JSON lines and decodes each.
#[derive(Debug, Default)]
pub struct LineBuffer {
    buf: Vec<u8>,
}

impl LineBuffer {
    /// The most a line may hold before the peer is considered broken.
    pub const MAX_LINE: usize = 16 << 20;

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, if one has arrived. A line that does not
    /// decode yields `Some(Err(..))` and is dropped.
    pub fn pop<T: for<'de> Deserialize<'de>>(&mut self) -> Option<Result<T, serde_json::Error>> {
        let end = self.buf.iter().position(|&b| b == b'\n')?;
        let msg = serde_json::from_slice(&self.buf[..end]);
        self.buf.drain(..=end);
        Some(msg)
    }

    /// True when a line has grown past [`LineBuffer::MAX_LINE`] without ending.
    pub fn overflowed(&self) -> bool {
        self.buf.len() > Self::MAX_LINE
    }
}

/// A client connection to the compositor.
#[cfg(unix)]
#[derive(Debug)]
pub struct Client {
    pub stream: UnixStream,
    lines: LineBuffer,
}

#[cfg(unix)]
impl Client {
    /// Connects to the running compositor's socket.
    pub fn connect() -> io::Result<Client> {
        Ok(Client {
            stream: UnixStream::connect(caelum_config::paths::ipc_socket())?,
            lines: LineBuffer::default(),
        })
    }

    pub fn send(&mut self, req: &Request) -> io::Result<()> {
        self.stream.write_all(&encode(req))
    }

    /// Reads what has arrived and returns every complete event. Blocks until
    /// something arrives unless the stream is non-blocking; returns
    /// `UnexpectedEof` when the compositor has gone.
    pub fn read_events(&mut self) -> io::Result<Vec<Event>> {
        let mut chunk = [0u8; 16 * 1024];
        let n = match self.stream.read(&mut chunk) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => return Err(e),
        };
        self.lines.push(&chunk[..n]);
        let mut out = Vec::new();
        while let Some(msg) = self.lines.pop::<Event>() {
            // An event from a newer compositor that this client does not know is skipped.
            if let Ok(ev) = msg {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Sends `req` and waits for its [`Event::Reply`], skipping other events.
    pub fn request(&mut self, req: &Request) -> io::Result<(bool, Option<String>)> {
        self.send(req)?;
        loop {
            for ev in self.read_events()? {
                if let Event::Reply { ok, message } = ev {
                    return Ok((ok, message));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_round_trip() {
        let reqs = [
            Request::Subscribe {
                client: "shell".into(),
                version: PROTOCOL_VERSION,
            },
            Request::RunAction {
                action: Action::ToggleLauncher,
            },
            Request::ShowDesktop { show: None },
        ];
        let mut lb = LineBuffer::default();
        for r in &reqs {
            let bytes = encode(r);
            // Arrives in two pieces.
            let (a, b) = bytes.split_at(bytes.len() / 2);
            lb.push(a);
            assert!(lb.pop::<Request>().is_none());
            lb.push(b);
            assert_eq!(&lb.pop::<Request>().unwrap().unwrap(), r);
        }
        lb.push(b"{not json}\n");
        assert!(lb.pop::<Request>().unwrap().is_err());
        assert!(lb.pop::<Request>().is_none());
    }

    /// An answer from a shell without the Enter wait reads as finished.
    #[test]
    fn overview_results_without_pending_are_finished() {
        let req: Request = serde_json::from_str(r#"{"request":"overview_results","serial":3,"matches":[]}"#).unwrap();
        assert_eq!(req, Request::OverviewResults { serial: 3, matches: Vec::new(), pending: false });
    }

    #[test]
    fn background_visible_shape() {
        let e = Event::BackgroundVisible {
            output: "DP-3".into(),
            visible: false,
        };
        assert_eq!(
            String::from_utf8(encode(&e)).unwrap(),
            "{\"event\":\"background_visible\",\"output\":\"DP-3\",\"visible\":false}\n"
        );
        let mut lb = LineBuffer::default();
        lb.push(&encode(&e));
        assert_eq!(lb.pop::<Event>().unwrap().unwrap(), e);
    }

    #[test]
    fn the_bell_is_a_bare_event() {
        assert_eq!(encode(&Event::Bell), b"{\"event\":\"bell\"}\n");
    }

    #[test]
    fn window_management_shapes() {
        let line = |e: &Event| String::from_utf8(encode(e)).unwrap();
        assert_eq!(
            line(&Event::Switcher {
                windows: vec![3, 1],
                selected: 1
            }),
            "{\"event\":\"switcher\",\"windows\":[3,1],\"selected\":1}\n"
        );
        assert_eq!(
            line(&Event::SwitcherClosed),
            "{\"event\":\"switcher_closed\"}\n"
        );
        assert_eq!(
            line(&Event::WindowMenu {
                id: 4,
                x: 10,
                y: 20,
                fixed_size: false,
                no_border_fixed: false,
                shortcut_fixed: false
            }),
            "{\"event\":\"window_menu\",\"id\":4,\"x\":10,\"y\":20}\n"
        );
        assert_eq!(
            line(&Event::WindowShortcutDialog {
                id: 4,
                x: 10,
                y: 20,
                keys: Some("Super+Ctrl+a".into())
            }),
            "{\"event\":\"window_shortcut_dialog\",\"id\":4,\"x\":10,\"y\":20,\"keys\":\"Super+Ctrl+a\"}\n"
        );
        let req: Request =
            serde_json::from_str(r#"{"request":"set_window_shortcut","id":4}"#).unwrap();
        assert_eq!(req, Request::SetWindowShortcut { id: 4, keys: None });
        let req: Request = serde_json::from_str(
            r#"{"request":"window_action","id":4,"action":{"action":"window_to_desktop","index":1}}"#,
        )
        .unwrap();
        assert_eq!(
            req,
            Request::WindowAction {
                id: 4,
                action: Action::WindowToDesktop { index: 1 },
                menu: false
            }
        );
        let req: Request = serde_json::from_str(r#"{"request":"switcher_close"}"#).unwrap();
        assert_eq!(req, Request::SwitcherClose { activate: false });
        let req: Request = serde_json::from_str(r#"{"request":"switcher_select","id":9}"#).unwrap();
        assert_eq!(req, Request::SwitcherSelect { id: 9 });
        let req: Request =
            serde_json::from_str(r#"{"request":"run_action","action":{"action":"reboot"}}"#)
                .unwrap();
        assert_eq!(
            req,
            Request::RunAction {
                action: Action::Reboot
            }
        );
    }

    #[test]
    fn screencast_messages() {
        let r = Request::StartScreencast {
            source: CastSource::Output {
                name: "DP-3".into(),
            },
            cursor: CursorMode::Metadata,
        };
        let line = String::from_utf8(encode(&r)).unwrap();
        assert_eq!(
            line,
            "{\"request\":\"start_screencast\",\"source\":{\"kind\":\"output\",\"name\":\"DP-3\"},\"cursor\":\"metadata\"}\n"
        );
        // The cursor mode may be left out.
        let mut lb = LineBuffer::default();
        lb.push(b"{\"request\":\"start_screencast\",\"source\":{\"kind\":\"window\",\"id\":9}}\n");
        assert_eq!(
            lb.pop::<Request>().unwrap().unwrap(),
            Request::StartScreencast {
                source: CastSource::Window { id: 9 },
                cursor: CursorMode::Hidden
            }
        );
        lb.push(b"{\"event\":\"screencast_started\",\"stream\":1,\"node_id\":42,\"logical\":{\"x\":0,\"y\":0,\"w\":1920,\"h\":1080}}\n");
        let started = Event::ScreencastStarted {
            stream: 1,
            node_id: 42,
            serial: None,
            logical: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
        };
        assert_eq!(lb.pop::<Event>().unwrap().unwrap(), started);
        let e = Event::ColorPicked {
            color: Some([1.0, 0.5, 0.0]),
        };
        lb.push(&encode(&e));
        assert_eq!(lb.pop::<Event>().unwrap().unwrap(), e);
        let r = Request::ScreenshotSource {
            source: CastSource::Area {
                rect: Rect {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4,
                },
            },
            path: "/p.png".into(),
        };
        let line = String::from_utf8(encode(&r)).unwrap();
        assert_eq!(
            line,
            "{\"request\":\"screenshot_source\",\"source\":{\"kind\":\"area\",\"rect\":{\"x\":1,\"y\":2,\"w\":3,\"h\":4}},\"path\":\"/p.png\"}\n"
        );
    }

    #[test]
    fn tile_and_activity_messages() {
        let req: Request = serde_json::from_str(
            r#"{"request":"set_tile_layout","tiles":{"children":[{"size":0.5},{"size":0.5,"direction":"vertical","children":[{},{}]}]},"padding":4}"#,
        )
        .unwrap();
        let Request::SetTileLayout {
            tiles,
            padding: 4,
            remap,
        } = req
        else {
            panic!("{req:?}")
        };
        assert!(remap.is_empty());
        assert_eq!(tiles.leaf_count(), 3);
        assert_eq!(tiles.children[1].children[0].size, 1.0);
        let req: Request = serde_json::from_str(r#"{"request":"set_tile_set","desktop":1,"output":"DP-3","tiles":{"children":[{},{}]},"padding":0,"remap":[1,null]}"#).unwrap();
        let Request::SetTileSet { desktop: 1, output, tiles, padding: 0, remap } = req else { panic!("{req:?}") };
        assert_eq!((output.as_str(), tiles.leaf_count(), remap), ("DP-3", 2, vec![Some(1), None]));
        let e = Event::ActivitiesChanged {
            activities: vec![ActivityInfo {
                id: "a".into(),
                name: "Default".into(),
                icon: "activities".into(),
            }],
            current: "a".into(),
            recent: vec!["a".into()],
            walking: false,
            managed: true,
        };
        let mut lb = LineBuffer::default();
        lb.push(&encode(&e));
        assert_eq!(lb.pop::<Event>().unwrap().unwrap(), e);
        // From an older compositor: the list is the config's.
        let old: Event = serde_json::from_str(r#"{"event":"activities_changed","activities":[],"current":"a","recent":[],"walking":false}"#).unwrap();
        assert!(matches!(old, Event::ActivitiesChanged { managed: false, .. }));
        let req: Request = serde_json::from_str(r#"{"request":"add_activity","name":"Work"}"#).unwrap();
        assert_eq!(req, Request::AddActivity { name: "Work".into() });
        let req: Request = serde_json::from_str(r#"{"request":"remove_activity","id":"77ff"}"#).unwrap();
        assert_eq!(req, Request::RemoveActivity { id: "77ff".into() });
        // A window from an older compositor is on all activities.
        let w: WindowInfo = serde_json::from_str(
            r#"{"id":1,"app_id":"a","title":"t","pid":null,"desktop":0,"output":null,"geometry":{"x":0,"y":0,"w":1,"h":1},"minimized":false,"maximized":false,"fullscreen":false,"urgent":false,"keep_above":false,"xwayland":false}"#,
        )
        .unwrap();
        assert!(w.activities.is_empty());
        assert!(!w.skip_taskbar && !w.skip_switcher && !w.skip_pager, "and shown everywhere");
        assert_eq!(w.parent, None);
    }

    #[test]
    fn remote_input_messages() {
        let r = Request::RemoteInput {
            input: RemoteInput::PointerButton {
                button: 0x110,
                pressed: true,
            },
        };
        let line = String::from_utf8(encode(&r)).unwrap();
        assert_eq!(
            line,
            "{\"request\":\"remote_input\",\"input\":{\"kind\":\"pointer_button\",\"button\":272,\"pressed\":true}}\n"
        );
        let mut lb = LineBuffer::default();
        lb.push(b"{\"request\":\"remote_input\",\"input\":{\"kind\":\"pointer_axis\",\"dx\":0.0,\"dy\":2.5}}\n");
        lb.push(b"{\"request\":\"remote_desktop\",\"devices\":3}\n{\"request\":\"expect_eis\"}\n");
        assert_eq!(
            lb.pop::<Request>().unwrap().unwrap(),
            Request::RemoteInput {
                input: RemoteInput::PointerAxis {
                    dx: 0.0,
                    dy: 2.5,
                    finish: false
                }
            }
        );
        assert_eq!(
            lb.pop::<Request>().unwrap().unwrap(),
            Request::RemoteDesktop { devices: 3 }
        );
        assert_eq!(lb.pop::<Request>().unwrap().unwrap(), Request::ExpectEis);
        let t = Request::RemoteInput {
            input: RemoteInput::TouchDown {
                slot: 1,
                x: 10.5,
                y: 20.0,
            },
        };
        assert_eq!(
            String::from_utf8(encode(&t)).unwrap(),
            "{\"request\":\"remote_input\",\"input\":{\"kind\":\"touch_down\",\"slot\":1,\"x\":10.5,\"y\":20.0}}\n"
        );
        lb.push(b"{\"request\":\"remote_input\",\"input\":{\"kind\":\"touch_up\",\"slot\":1}}\n");
        assert_eq!(
            lb.pop::<Request>().unwrap().unwrap(),
            Request::RemoteInput {
                input: RemoteInput::TouchUp { slot: 1 }
            }
        );
    }

    #[test]
    fn screens_off_message() {
        assert_eq!(String::from_utf8(encode(&Request::ScreensOff)).unwrap(), "{\"request\":\"screens_off\"}\n");
    }

    #[test]
    fn global_shortcut_messages() {
        let r = Request::SetGlobalShortcuts {
            grabs: vec![GlobalGrab { id: 3, keys: vec!["Super+k".into()], while_locked: false }],
        };
        let line = String::from_utf8(encode(&r)).unwrap();
        assert_eq!(line, "{\"request\":\"set_global_shortcuts\",\"grabs\":[{\"id\":3,\"keys\":[\"Super+k\"],\"while_locked\":false}]}\n");
        let r: Request = serde_json::from_str(r#"{"request":"set_global_shortcuts","grabs":[{"id":1,"keys":["Ctrl+x","Ctrl+y"]}]}"#).unwrap();
        let Request::SetGlobalShortcuts { grabs } = r else { panic!() };
        assert!(!grabs[0].while_locked);
        let e = Event::GlobalShortcut { id: 3, phase: KeyPhase::Released, time_ms: 9 };
        let line = String::from_utf8(encode(&e)).unwrap();
        assert_eq!(line, "{\"event\":\"global_shortcut\",\"id\":3,\"phase\":\"released\",\"time_ms\":9}\n");
    }

    #[test]
    fn activation_token_message() {
        assert_eq!(String::from_utf8(encode(&Request::ActivationToken)).unwrap(), "{\"request\":\"activation_token\"}\n");
    }

    #[test]
    fn event_shape_is_readable() {
        let s = String::from_utf8(encode(&Event::WindowRemoved { id: 7 })).unwrap();
        assert_eq!(s, "{\"event\":\"window_removed\",\"id\":7}\n");
    }
}
