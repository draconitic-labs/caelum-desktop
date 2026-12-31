//! The KWin D-Bus names Spectacle needs:
//! `org.kde.KWin.ScreenShot2` at `/org/kde/KWin/ScreenShot2` and the
//! window queries of `org.kde.KWin` at `/KWin`; and what System Settings
//! calls: `/KWin`'s `reconfigure` and
//! desktop methods, `/VirtualDesktopManager` and `/org/kde/KWin/InputDevice`
//! (`settings_dbus.rs`); KRunner's `org.kde.krunner1` on
//! `/WindowsRunner` (`windows_runner.rs`); and `/Scripting`'s `start`, which
//! setup scripts call after enabling a KWin script (`Scripting`).
//!
//! A thread owns the connection. Each call becomes a [`Call`] on the main
//! loop's channel and waits for its answer on a one-shot channel. The
//! pixels of a screenshot go to the caller's pipe from a thread of their
//! own, after the reply, as KWin's `ScreenShotWriter2` does: Spectacle
//! reads the pipe only once it has the reply, so writing first would stall
//! on a full pipe.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};

use smithay::reexports::calloop::channel::Sender;
use zbus::message::Header;
use zbus::zvariant::{OwnedValue, Value};

/// The interface version: 5 has `hide-caller-windows`.
const VERSION: u32 = 5;

/// What a screenshot shows.
#[derive(Debug)]
pub enum Target {
    Window(String),
    ActiveWindow,
    Area {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    },
    Screen(String),
    ActiveScreen,
    /// 0: a window the user clicks, 1: the screen the user clicks.
    Interactive(u32),
    Workspace,
}

/// The `a{sv}` options KWin reads (defaults as in KWin).
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub cursor: bool,
    pub decoration: bool,
    pub shadow: bool,
    pub native: bool,
    pub hide_caller: bool,
}

impl Options {
    fn parse(o: &HashMap<String, OwnedValue>) -> Options {
        let flag = |k: &str, default: bool| match o.get(k).map(|v| &**v) {
            Some(Value::Bool(b)) => *b,
            _ => default,
        };
        Options {
            cursor: flag("include-cursor", false),
            decoration: flag("include-decoration", false),
            shadow: flag("include-shadow", true),
            native: flag("native-resolution", false),
            hide_caller: flag("hide-caller-windows", true),
        }
    }
}

/// A finished screenshot: tightly packed rows of 32-bit pixels.
#[derive(Debug)]
pub struct Shot {
    pub width: u32,
    pub height: u32,
    /// A `QImage::Format` value.
    pub format: u32,
    pub scale: f64,
    pub screen: Option<String>,
    pub window: Option<String>,
    pub pixels: Vec<u8>,
}

/// `QImage::Format_RGB32`: B, G, R, 0xff in memory.
pub const FORMAT_RGB32: u32 = 4;
/// `QImage::Format_ARGB32_Premultiplied`: B, G, R, A in memory.
pub const FORMAT_ARGB32_PREMULTIPLIED: u32 = 6;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.kde.KWin.ScreenShot2.Error")]
pub enum ShotError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
    InvalidWindow(String),
    NoActiveWindow(String),
    InvalidArea(String),
    InvalidScreen(String),
    FileDescriptor(String),
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.kde.KWin.Error")]
pub enum KwinError {
    #[zbus(error)]
    ZBus(zbus::Error),
    UserCancel(String),
    InvalidWindow(String),
}

/// `org.kde.kwin.ColorPicker`'s errors; "already in progress" is the
/// generic `org.freedesktop.DBus.Error.Failed`, as KWin's.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.kde.kwin.ColorPicker.Error")]
pub enum PickError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
}

impl PickError {
    pub fn cancelled() -> PickError {
        PickError::Cancelled("Color picking got cancelled".into())
    }

    pub fn failed(why: &str) -> PickError {
        PickError::ZBus(zbus::fdo::Error::Failed(why.into()).into())
    }
}

/// A value in a window description.
#[derive(Clone, Debug, PartialEq)]
pub enum V {
    S(String),
    D(f64),
    I(i32),
    B(bool),
}

/// A window as `org.kde.KWin.getWindowInfo` describes it (empty: none).
pub type Info = Vec<(&'static str, V)>;

/// A request for the main loop.
pub enum Call {
    Shot {
        target: Target,
        options: Options,
        /// The caller's process, whose windows `hide-caller-windows` hides.
        caller: Option<u32>,
        reply: async_channel::Sender<Result<Shot, ShotError>>,
    },
    WindowInfo {
        uuid: String,
        reply: async_channel::Sender<Info>,
    },
    /// `queryWindowInfo`: the user clicks a window.
    PickWindow {
        reply: async_channel::Sender<Result<Info, KwinError>>,
    },
    /// From the settings pages (`settings_dbus.rs`).
    Settings(super::settings::SettingsCall),
    /// The Windows runner's `Match`: the managed windows.
    Windows {
        reply: async_channel::Sender<Vec<super::windows_runner::Win>>,
    },
    /// The Windows runner's `Run` on window `id`.
    WindowsRun {
        id: u64,
        action: super::windows_runner::Action,
    },
    /// `org.kde.kwin.ColorPicker.pick`: the colour where the user clicks,
    /// `0xAARRGGBB` (`QColor::rgba`).
    PickColor {
        reply: async_channel::Sender<Result<u32, PickError>>,
    },
    /// `org.kde.KWin.Effect.OutputLocator1`: `show` (true) or `hide`.
    Locator(bool),
    /// `/Effects` (`effects_dbus.rs`).
    Effects(super::effects_dbus::EffectsCall),
    /// `org.kde.KWin.Effect.SystemBell1`: `triggerScreen` (true) or
    /// `triggerWindow`.
    Bell(bool),
}

fn owned(v: Value<'_>) -> OwnedValue {
    v.try_to_owned()
        .expect("no file descriptors in plain values")
}

fn info_map(info: Info) -> HashMap<String, OwnedValue> {
    info.into_iter()
        .map(|(k, v)| {
            let v = match v {
                V::S(s) => owned(Value::from(s)),
                V::D(d) => owned(Value::from(d)),
                V::I(i) => owned(Value::from(i)),
                V::B(b) => owned(Value::from(b)),
            };
            (k.to_string(), v)
        })
        .collect()
}

fn results(shot: &Shot) -> HashMap<String, OwnedValue> {
    let mut r = HashMap::new();
    r.insert("type".into(), owned(Value::from("raw")));
    r.insert("width".into(), owned(Value::from(shot.width)));
    r.insert("height".into(), owned(Value::from(shot.height)));
    r.insert("stride".into(), owned(Value::from(shot.width * 4)));
    r.insert("format".into(), owned(Value::from(shot.format)));
    r.insert("scale".into(), owned(Value::from(shot.scale)));
    if let Some(s) = &shot.screen {
        r.insert("screen".into(), owned(Value::from(s.as_str())));
    }
    if let Some(w) = &shot.window {
        r.insert("windowId".into(), owned(Value::from(w.as_str())));
    }
    r
}

/// The caller's process id, from the bus.
async fn caller_pid(conn: &zbus::Connection, hdr: &Header<'_>) -> Option<u32> {
    let sender = hdr.sender()?;
    let bus = zbus::fdo::DBusProxy::new(conn).await.ok()?;
    bus.get_connection_unix_process_id(zbus::names::BusName::Unique(sender.clone()))
        .await
        .ok()
}

/// Writes `bytes` to the pipe, waiting at most 60 s for room each time
/// (KWin's limits). The reader may go away at any point: the compositor
/// ignores SIGPIPE (Rust's runtime does), so that ends the write.
fn write_pipe(fd: OwnedFd, bytes: &[u8]) {
    let raw = fd.as_raw_fd();
    // SAFETY: plain fcntl calls on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut done = 0;
    while done < bytes.len() {
        let mut p = libc::pollfd {
            fd: raw,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut p, 1, 60_000) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if ready == 0 {
            tracing::info!("screenshot pipe: timed out");
            return;
        }
        if p.revents & libc::POLLOUT == 0 {
            return;
        }
        let rest = &bytes[done..];
        // SAFETY: `rest` is valid for its length.
        let n = unsafe { libc::write(raw, rest.as_ptr().cast(), rest.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error().kind();
            if matches!(
                e,
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        done += n as usize;
    }
}

struct ScreenShot2 {
    calls: Sender<Call>,
}

impl ScreenShot2 {
    async fn shoot(
        &self,
        conn: &zbus::Connection,
        hdr: &Header<'_>,
        target: Target,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        let pipe: OwnedFd = pipe.into();
        let caller = caller_pid(conn, hdr).await;
        let (reply, answer) = async_channel::bounded(1);
        let gone = || ShotError::Cancelled("Screenshot got cancelled".into());
        self.calls
            .send(Call::Shot {
                target,
                options: Options::parse(&options),
                caller,
                reply,
            })
            .map_err(|_| gone())?;
        let shot = answer.recv().await.map_err(|_| gone())??;
        let r = results(&shot);
        let pixels = shot.pixels;
        if let Err(e) = std::thread::Builder::new()
            .name("kwin-shot-pipe".into())
            .spawn(move || write_pipe(pipe, &pixels))
        {
            tracing::warn!("screenshot pipe thread: {e}");
        }
        Ok(r)
    }
}

#[zbus::interface(name = "org.kde.KWin.ScreenShot2")]
impl ScreenShot2 {
    #[zbus(property)]
    fn version(&self) -> u32 {
        VERSION
    }

    async fn capture_window(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        handle: String,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::Window(handle), options, pipe)
            .await
    }

    async fn capture_active_window(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::ActiveWindow, options, pipe)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn capture_area(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        let target = Target::Area {
            x,
            y,
            w: width,
            h: height,
        };
        self.shoot(conn, &hdr, target, options, pipe).await
    }

    async fn capture_screen(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        name: String,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::Screen(name), options, pipe)
            .await
    }

    async fn capture_active_screen(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::ActiveScreen, options, pipe)
            .await
    }

    async fn capture_interactive(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        kind: u32,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::Interactive(kind), options, pipe)
            .await
    }

    async fn capture_workspace(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: Header<'_>,
        options: HashMap<String, OwnedValue>,
        pipe: zbus::zvariant::OwnedFd,
    ) -> Result<HashMap<String, OwnedValue>, ShotError> {
        self.shoot(conn, &hdr, Target::Workspace, options, pipe)
            .await
    }
}

struct Kwin {
    calls: Sender<Call>,
    settings: super::settings_dbus::Shared,
}

#[zbus::interface(name = "org.kde.KWin")]
impl Kwin {
    /// The window the user clicks.
    #[zbus(name = "queryWindowInfo")]
    async fn query_window_info(&self) -> Result<HashMap<String, OwnedValue>, KwinError> {
        let (reply, answer) = async_channel::bounded(1);
        let gone = || KwinError::UserCancel("User cancelled the query".into());
        self.calls
            .send(Call::PickWindow { reply })
            .map_err(|_| gone())?;
        let info = answer.recv().await.map_err(|_| gone())??;
        Ok(info_map(info))
    }

    /// The window with this uuid (empty when there is none).
    #[zbus(name = "getWindowInfo")]
    async fn get_window_info(&self, uuid: String) -> HashMap<String, OwnedValue> {
        let (reply, answer) = async_channel::bounded(1);
        if self.calls.send(Call::WindowInfo { uuid, reply }).is_err() {
            return HashMap::new();
        }
        info_map(answer.recv().await.unwrap_or_default())
    }

    /// What every settings page's Apply ends with: Plasma's files are read
    /// again and applied.
    #[zbus(name = "reconfigure")]
    async fn reconfigure(&self) {
        super::settings_dbus::reconfigure(&self.calls).await;
    }

    #[zbus(name = "currentDesktop")]
    fn current_desktop(&self) -> i32 {
        super::settings_dbus::current_desktop(&self.settings)
    }

    #[zbus(name = "setCurrentDesktop")]
    fn set_current_desktop(&self, desktop: i32) -> bool {
        super::settings_dbus::switch_desktop(&self.settings, &self.calls, Some(desktop), 0)
    }

    #[zbus(name = "nextDesktop")]
    fn next_desktop(&self) {
        super::settings_dbus::switch_desktop(&self.settings, &self.calls, None, 1);
    }

    #[zbus(name = "previousDesktop")]
    fn previous_desktop(&self) {
        super::settings_dbus::switch_desktop(&self.settings, &self.calls, None, -1);
    }
}

/// KWin's `colorpicker` effect on D-Bus (`/ColorPicker`), which GTK's
/// colour chooser calls under Plasma.
struct ColorPicker {
    calls: Sender<Call>,
}

#[zbus::interface(name = "org.kde.kwin.ColorPicker")]
impl ColorPicker {
    /// The colour at the position the user picks: a `QColor`, which KWin
    /// marshals as a struct of its `rgba()` (`(u)`).
    #[zbus(name = "pick")]
    async fn pick(&self) -> Result<((u32,),), PickError> {
        let (reply, answer) = async_channel::bounded(1);
        self.calls
            .send(Call::PickColor { reply })
            .map_err(|_| PickError::cancelled())?;
        let rgba = answer.recv().await.map_err(|_| PickError::cancelled())??;
        Ok(((rgba,),))
    }
}

/// KWin's `systembell` effect on D-Bus: a ring for the active window or
/// the whole screen (`wm::visible_bell`).
struct SystemBell {
    calls: Sender<Call>,
}

#[zbus::interface(name = "org.kde.KWin.Effect.SystemBell1")]
impl SystemBell {
    #[zbus(name = "triggerScreen")]
    fn trigger_screen(&self) {
        let _ = self.calls.send(Call::Bell(true));
    }

    #[zbus(name = "triggerWindow")]
    fn trigger_window(&self) {
        let _ = self.calls.send(Call::Bell(false));
    }
}

/// KWin's `outputlocator` effect on D-Bus: System Settings' "Identify".
struct OutputLocator {
    calls: Sender<Call>,
}

#[zbus::interface(name = "org.kde.KWin.Effect.OutputLocator1")]
impl OutputLocator {
    #[zbus(name = "show")]
    fn show(&self) {
        let _ = self.calls.send(Call::Locator(true));
    }

    #[zbus(name = "hide")]
    fn hide(&self) {
        let _ = self.calls.send(Call::Locator(false));
    }
}

/// KWin's scripting manager, `org.kde.kwin.Scripting` at `/Scripting`. Its
/// `start` re-reads kwinrc's `[Plugins]` and loads the scripts enabled there
/// (KWin 6.8.4 `scripting.cpp`, `Scripting::start`, `queryScriptsToLoad`).
/// Caelum runs the scripts it knows natively from that same group when it
/// reads Plasma's files (the Market Trading dock: `caelum-config`
/// `plasma.rs`, `WindowRule::CompanionDock`), so `start` is a reconfigure.
/// KWin's JavaScript is not run; the other methods are not offered.
struct Scripting {
    calls: Sender<Call>,
}

#[zbus::interface(name = "org.kde.kwin.Scripting")]
impl Scripting {
    #[zbus(name = "start")]
    async fn start(&self) {
        super::settings_dbus::reconfigure(&self.calls).await;
    }
}

/// Connects to the session bus on a thread of its own and serves both
/// names until the compositor exits. A name already taken (KWin's, in a
/// Plasma session) leaves both unserved. `settings` brings the main loop's
/// snapshots for the settings objects.
pub fn start(calls: Sender<Call>, settings: async_channel::Receiver<super::settings::Snapshot>) {
    let run = move || {
        async_io::block_on(async move {
            let mirror = super::settings_dbus::Shared::default();
            let built = async {
                zbus::connection::Builder::session()?
                    .serve_at(
                        "/org/kde/KWin/ScreenShot2",
                        ScreenShot2 {
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        "/KWin",
                        Kwin {
                            calls: calls.clone(),
                            settings: mirror.clone(),
                        },
                    )?
                    .serve_at(
                        super::settings_dbus::DESKTOPS_PATH,
                        super::settings_dbus::VirtualDesktops {
                            mirror: mirror.clone(),
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        super::settings_dbus::DEVICES_PATH,
                        super::settings_dbus::DeviceManager {
                            mirror: mirror.clone(),
                        },
                    )?
                    .serve_at(
                        "/WindowsRunner",
                        super::windows_runner::WindowsRunner {
                            calls: calls.clone(),
                            mirror: mirror.clone(),
                        },
                    )?
                    .serve_at(
                        "/ColorPicker",
                        ColorPicker {
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        "/org/kde/KWin/Effect/OutputLocator1",
                        OutputLocator {
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        "/org/kde/KWin/Effect/SystemBell1",
                        SystemBell {
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        "/Effects",
                        super::effects_dbus::Effects {
                            calls: calls.clone(),
                        },
                    )?
                    .serve_at(
                        "/Scripting",
                        Scripting {
                            calls: calls.clone(),
                        },
                    )?
                    .name("org.kde.KWin.ScreenShot2")?
                    .name("org.kde.KWin")?
                    .build()
                    .await
            };
            match built.await {
                Ok(conn) => {
                    tracing::info!("serving org.kde.KWin.ScreenShot2 and org.kde.KWin");
                    // zbus's executor thread serves; this one keeps the
                    // connection and sends the settings objects' changes.
                    super::settings_dbus::run(&conn, mirror, calls, settings).await;
                }
                Err(e) => tracing::info!("not serving KWin's D-Bus names: {e}"),
            }
        });
    };
    if let Err(e) = std::thread::Builder::new()
        .name("kwin-dbus".into())
        .spawn(run)
    {
        tracing::warn!("kwin-dbus thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_as_kwin() {
        let o = Options::parse(&HashMap::new());
        assert!(!o.cursor && !o.decoration && o.shadow && !o.native && o.hide_caller);
        let mut m = HashMap::new();
        m.insert("include-cursor".to_string(), owned(Value::from(true)));
        m.insert("include-shadow".to_string(), owned(Value::from(false)));
        m.insert("native-resolution".to_string(), owned(Value::from(1u32)));
        let o = Options::parse(&m);
        assert!(o.cursor && !o.shadow && !o.native);
    }

    #[test]
    fn pipe_gets_every_byte_after_the_reader_starts() {
        let mut fds = [0; 2];
        // SAFETY: a fresh pipe.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both ends are ours.
        let (r, w) = unsafe {
            use std::os::fd::FromRawFd;
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        // More than a pipe holds: the writer must wait for the reader.
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let sent = data.clone();
        let t = std::thread::spawn(move || write_pipe(w, &sent));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut std::fs::File::from(r), &mut got).unwrap();
        t.join().unwrap();
        assert_eq!(got, data);
    }
}
