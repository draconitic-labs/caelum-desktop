//! The lock screen as Plasma's greeter shows it: one lock surface per output, each with
//! the wallpaper and the clock; the prompt (avatar, name, password field,
//! buttons) only on the active output, the one under the pointer, shown on
//! a key, a click or pointer motion and hidden again after ten idle
//! seconds. While it is shown the wallpaper blurs and darkens.
//!
//! Keys go straight to the app (no text field holds focus), so the password
//! lives in one buffer that never moves and is wiped after each attempt,
//! instead of being copied into a widget on every rebuild.

use crate::blur::{Key as FrameKey, Keyframes};
use crate::clock::{self, Clock};
use crate::greeter::{
    Avatar, Colors, Field, GRID, Icons, LAYOUT_SPACING, Label, Press, Screen, Slot, pt,
};
use crate::media::{self, Player};
use crate::pam::{self, Attempt, Password};
use crate::session;
use crate::wallpaper::{self, Pixels};
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wisp::event::PointerKind;
use wisp::prelude::*;

/// The process's exit status, set before the loop quits: 0 unlocked, 2 the
/// compositor refused the lock, 3 it never locked (no ext-session-lock, or
/// no answer within [`LOCK_DEADLINE`]). Any other end (a crash, a signal)
/// is a failure, and the session keeps the screen locked and starts the
/// locker again.
pub static EXIT: AtomicI32 = AtomicI32::new(1);
pub const EXIT_UNLOCKED: i32 = 0;
pub const EXIT_REFUSED: i32 = 2;
pub const EXIT_NOT_LOCKED: i32 = 3;

/// How long the compositor has to lock. Compositors answer within a frame
/// or two; one without ext-session-lock never answers, and wisp only logs
/// the failed lock window, so without a deadline the locker would wait
/// unseen while nothing is locked.
pub const LOCK_DEADLINE: Duration = Duration::from_secs(5);

/// The greeter's timings (Kirigami: veryLongDuration 400 ms).
const FADE_OUT: Duration = Duration::from_secs(10);
const NOTE_CLEAR: Duration = Duration::from_secs(3);
const LAUNCH: Duration = Duration::from_millis(800);
const FACTOR: Duration = Duration::from_millis(800);
const UI: Duration = Duration::from_millis(400);
const SHAKE: Duration = Duration::from_millis(600);
const BLINK: Duration = Duration::from_millis(500);
/// Animation frames (the backdrop changes at most 256 times per keyframe
/// segment, however often this ticks).
const FRAME: Duration = Duration::from_millis(16);
/// Processed keyframes besides the sharp picture.
pub const KEYFRAMES: u32 = 2;
/// Field and button height (Plasma's `TextField` at 11 pt).
const FIELD_H: f32 = 32.0;
/// The media controls' height (3 grid units) and how often they refresh.
const MEDIA_H: f32 = 3.0 * GRID;
const MEDIA_POLL: Duration = Duration::from_secs(1);

pub struct Settings {
    pub service: String,
    pub confdir: Option<PathBuf>,
    pub login: String,
    pub display_name: String,
    pub theme: Theme,
    /// `CAELUM_READY_FD`: told `LOCKED` once the compositor has locked.
    pub ready: Option<File>,
    pub look: Look,
    /// Plasma's `LockGrace` (`CAELUM_LOCK_GRACE_MS`, set by the session for
    /// an idle lock): input this soon after locking unlocks without the
    /// password.
    pub grace: Option<Duration>,
}

/// What the greeter shows besides the password: Plasma's defaults unless
/// the config says otherwise.
#[derive(Clone, Debug)]
pub struct Look {
    pub lock: caelum_config::Lock,
    pub colors: Colors,
    /// The colour scheme is dark: Plasma takes the wallpaper's dark variant.
    pub dark: bool,
    /// The Complementary background is light: the fader brightens.
    pub light: bool,
    pub icon_theme: String,
    /// Load the wallpaper (tests draw without one).
    pub wallpaper: bool,
    /// The system bus to ask logind and the display manager on (none: no
    /// Sleep or Switch User buttons).
    pub system_bus: Option<String>,
    /// `$XDG_SEAT_PATH`, the seat Switch User switches on.
    pub seat: Option<String>,
    /// The session bus, for the media players.
    pub session_bus: Option<String>,
    /// Escape asks the compositor to turn the screens off.
    pub screens_off: bool,
    /// Where processed wallpapers are kept between locks (none: always
    /// decode).
    pub cache: Option<PathBuf>,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            lock: caelum_config::Lock::default(),
            colors: Colors::default(),
            dark: true,
            light: false,
            icon_theme: "breeze-dark".into(),
            wallpaper: false,
            system_bus: None,
            seat: None,
            session_bus: None,
            screens_off: false,
            cache: None,
        }
    }
}

impl Look {
    /// The configured greeter, colours from `kdeglobals` as Plasma's.
    pub fn from_config(cfg: &caelum_config::Config) -> Look {
        let colors = Colors::complementary(&wallpaper::kdeglobals());
        let w = cfg.theme.window;
        Look {
            lock: cfg.lock.clone(),
            colors,
            dark: wallpaper::is_dark(w),
            light: colors.light(),
            icon_theme: cfg.theme.icon_theme.clone(),
            wallpaper: true,
            system_bus: Some(session::system_bus()),
            seat: std::env::var("XDG_SEAT_PATH")
                .ok()
                .filter(|s| !s.is_empty()),
            session_bus: std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .ok()
                .filter(|s| !s.is_empty()),
            screens_off: true,
            cache: Some(crate::cache::dir()),
        }
    }
}

/// The buttons under the field, as logind and the display manager allow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Actions {
    pub suspend: bool,
    pub hibernate: bool,
    pub switch_user: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Suspend,
    Hibernate,
    SwitchUser,
}

#[derive(Clone, Debug)]
pub enum Msg {
    Tick,
    /// A key on an output's surface (any edit is already in the buffer).
    Key(WindowId),
    /// Escape: hides the prompt and clears the password.
    Escape(WindowId),
    Submit,
    Checked(Attempt),
    /// The session asked for an unlock (logind's Unlock, as SIGUSR1).
    Unlock,
    /// The session asked for the lock to need the password now (a lock
    /// request or sleep during the grace period, as SIGUSR2).
    EndGrace,
    /// [`LOCK_DEADLINE`] has passed.
    LockDeadline,
    /// The next frame of a running fade.
    Frame,
    /// The pointer over an output's lock surface.
    Pointer(WindowId, PointerKind),
    /// The ten-second fade-out timer (its generation).
    FadeOut(u64),
    /// The notification's three-second timer (its generation).
    ClearNote(u64),
    Blink,
    /// The picture for an output, scaled, and its cache key.
    Sharp(String, Arc<Pixels>, Option<String>),
    /// Its processed keyframes, and the cache key to store them under
    /// (none when they came from the cache).
    Processed(String, Arc<Keyframes>, Option<String>),
    Stored(Result<(), String>),
    NoWallpaper(String, String),
    /// Which session buttons to show.
    Actions(Actions),
    Action(Action),
    ActionDone(Action, Result<(), String>),
    ScreensOffSent(Result<(), String>),
    /// Read the media players again (its generation).
    MediaPoll(u64),
    MediaNow(Option<Player>),
    /// `Previous`, `PlayPause` or `Next`.
    MediaCommand(&'static str),
    MediaArt(PathBuf, Option<Image>),
}

/// A value animated from where it is to a target, as a QML `Behavior`.
#[derive(Clone, Copy, Debug)]
struct Anim {
    from: f32,
    to: f32,
    start: Instant,
    dur: Duration,
    quad: bool,
}

impl Anim {
    fn new(v: f32, dur: Duration, quad: bool) -> Anim {
        Anim {
            from: v,
            to: v,
            start: Instant::now(),
            dur,
            quad,
        }
    }
    fn value(&self, now: Instant) -> f32 {
        let t = if self.dur.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32())
                .min(1.0)
        };
        // Easing.InOutQuad, or linear.
        let e = if !self.quad {
            t
        } else if t < 0.5 {
            2.0 * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
        };
        self.from + (self.to - self.from) * e
    }
    fn go(&mut self, to: f32, now: Instant) {
        if self.to != to {
            self.from = self.value(now);
            self.to = to;
            self.start = now;
        }
    }
    fn running(&self, now: Instant) -> bool {
        self.from != self.to && now < self.start + self.dur
    }
}

/// One output's lock surface.
struct Surface {
    output: String,
    window: WindowId,
    scale: f32,
    keys: Option<Arc<Keyframes>>,
    /// The last backdrop frame, by key.
    frame: RefCell<Option<(FrameKey, Image)>>,
    /// The wallpaper will not come (none, or it failed).
    plain: bool,
    seen_move: bool,
    launch: Anim,
    /// The picture fading in once decoded (it can take a second).
    picture: Anim,
    factor: Anim,
    ui: Anim,
    shadow: Anim,
    icons: Arc<Icons>,
}

impl Surface {
    fn backdrop(&self, f: f32, opacity: f32) -> Option<Image> {
        let keys = self.keys.as_ref()?;
        let key = keys.key(f, opacity);
        if let Some((k, img)) = &*self.frame.borrow()
            && *k == key
        {
            return Some(img.clone());
        }
        let img = Image::from_premul(keys.width, keys.height, keys.frame(key));
        *self.frame.borrow_mut() = Some((key, img.clone()));
        Some(img)
    }
    fn animating(&self, now: Instant) -> bool {
        [self.launch, self.picture, self.factor, self.ui, self.shadow]
            .iter()
            .any(|a| a.running(now))
    }
}

/// `Request::ScreensOff` to the compositor this locker runs on.
fn screens_off() -> Result<(), String> {
    let mut c = caelum_ipc::Client::connect().map_err(|e| e.to_string())?;
    c.send(&caelum_ipc::Request::ScreensOff)
        .map_err(|e| e.to_string())
}

/// The clock stays while the prompt is hidden (Plasma passes the greeter
/// `alwaysShowClock && !hideClockWhenIdle`).
fn idle_clock(lock: &caelum_config::Lock) -> bool {
    lock.always_show_clock && !lock.hide_clock_when_idle
}

/// `RejectPasswordPathAnimation`: 600 ms OutCubic along 0 → −15 → 15 → −15
/// → 15 → −15 → 15 → 0 (180 px of path).
fn shake_offset(t: f32) -> f32 {
    let p = 1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3);
    let mut d = p * 180.0;
    const POINTS: [f32; 8] = [0.0, -15.0, 15.0, -15.0, 15.0, -15.0, 15.0, 0.0];
    for w in POINTS.windows(2) {
        let len = (w[1] - w[0]).abs();
        if d <= len {
            return w[0] + (w[1] - w[0]) * d / len;
        }
        d -= len;
    }
    0.0
}

pub struct Lock {
    s: Settings,
    clock: Clock,
    time: String,
    date: String,
    password: Password,
    /// Dots shown while PAM checks a password already taken from the buffer.
    checking: Option<usize>,
    locked: bool,
    surfaces: Vec<Surface>,
    /// The output the prompt belongs to (Plasma's active screen).
    active: Option<WindowId>,
    /// `uiVisible` of the active output.
    visible: bool,
    /// The surface the pointer is over (`containsMouse`).
    hover: Option<WindowId>,
    /// `blockUI`: the pointer is over the prompt's output and a password
    /// is typed, so the prompt stays.
    blocked: bool,
    fade_gen: u64,
    note: String,
    note_gen: u64,
    shake: Option<Instant>,
    caps: bool,
    caret: bool,
    ticking: bool,
    actions: Actions,
    player: Option<Player>,
    art: Option<(PathBuf, Option<Image>)>,
    media_gen: u64,
    /// The decoded wallpaper, shared by the outputs' loaders.
    source: Source,
    grace: Grace,
}

/// An idle lock's grace period (Plasma's `LockGrace`). The session offers
/// it, it starts when the lock holds, and the session can end it at any
/// point, before the lock holds too.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Grace {
    Offered(Duration),
    /// Input before this time, on [`boot_time`]'s clock, unlocks.
    Until(Duration),
    Off,
}

impl Grace {
    fn new(offer: Option<Duration>) -> Grace {
        offer
            .filter(|g| !g.is_zero())
            .map_or(Grace::Off, Grace::Offered)
    }

    /// The lock holds: an offered grace starts (once).
    fn start(&mut self, now: Duration) -> Option<Duration> {
        let Grace::Offered(g) = *self else {
            return None;
        };
        *self = Grace::Until(now + g);
        Some(g)
    }

    /// The session ends it. Returns whether there was one.
    fn end(&mut self) -> bool {
        std::mem::replace(self, Grace::Off) != Grace::Off
    }

    fn free(&self, now: Duration) -> bool {
        matches!(*self, Grace::Until(t) if now < t)
    }
}

/// `CLOCK_BOOTTIME`: unlike `Instant`'s clock it runs on through suspend,
/// so a grace period never survives a sleep.
fn boot_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: fills a valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// The last decoded wallpaper and its path.
type Source = Arc<Mutex<Option<(PathBuf, Arc<Pixels>)>>>;

impl Lock {
    pub fn new(s: Settings) -> Lock {
        let clock = Clock::from_locale();
        let (time, date) = clock.now();
        let grace = Grace::new(s.grace);
        Lock {
            s,
            clock,
            time,
            date,
            password: Password::default(),
            checking: None,
            locked: false,
            surfaces: Vec::new(),
            active: None,
            visible: false,
            hover: None,
            blocked: false,
            fade_gen: 0,
            note: String::new(),
            note_gen: 0,
            shake: None,
            caps: false,
            caret: true,
            ticking: false,
            actions: Actions::default(),
            player: None,
            art: None,
            media_gen: 0,
            source: Arc::new(Mutex::new(None)),
            grace,
        }
    }

    /// Input during the grace period unlocks without the password, as
    /// kscreenlocker's `userActivity` does (keys, buttons, wheel, motion,
    /// as KWin reports them). Returns whether it did.
    fn grace_unlock(&mut self, cx: &mut Ctx<Msg>) -> bool {
        if !self.locked || !self.grace.free(boot_time()) {
            return false;
        }
        eprintln!("caelum-lock: input within the grace period; unlocking without a password");
        self.finish(EXIT_UNLOCKED, cx);
        true
    }

    /// Every output has its blurred keyframes, or will show no picture.
    pub fn backdrops_ready(&self) -> bool {
        self.surfaces
            .iter()
            .all(|s| s.plain || s.keys.as_ref().is_some_and(|k| k.count() > 1))
    }

    /// Whether the prompt is shown (for tests).
    pub fn prompt_on(&self) -> Option<WindowId> {
        self.active.filter(|_| self.visible)
    }

    fn finish(&mut self, code: i32, cx: &mut Ctx<Msg>) {
        self.password.clear();
        if code == EXIT_UNLOCKED {
            cx.unlock_session();
        }
        EXIT.store(code, Ordering::SeqCst);
        cx.quit();
    }

    /// Start the frame ticks if something animates.
    fn tick(&mut self, cx: &mut Ctx<Msg>) {
        if !self.ticking {
            self.ticking = true;
            cx.after(FRAME, Msg::Frame);
        }
    }

    fn restart_fade(&mut self, cx: &mut Ctx<Msg>) {
        self.fade_gen += 1;
        cx.after(FADE_OUT, Msg::FadeOut(self.fade_gen));
    }

    /// Every output's fades toward the current `active`/`visible` (the
    /// `WallpaperFader` states "on" and "off").
    fn retarget(&mut self, cx: &mut Ctx<Msg>) {
        let now = Instant::now();
        let always = idle_clock(&self.s.look.lock);
        for s in &mut self.surfaces {
            let on = self.visible && self.active == Some(s.window);
            s.factor.go(f32::from(u8::from(on)), now);
            s.ui.go(f32::from(u8::from(on)), now);
            s.shadow.go(if on || !always { 0.0 } else { 1.0 }, now);
        }
        self.tick(cx);
    }

    fn set_visible(&mut self, v: bool, cx: &mut Ctx<Msg>) {
        if self.visible == v {
            return;
        }
        self.visible = v;
        if v && !self.blocked {
            self.restart_fade(cx);
            cx.after(BLINK, Msg::Blink);
        }
        self.media_gen += 1;
        if v {
            self.poll_media(cx);
        }
        self.retarget(cx);
    }

    /// The pointer entered `w`'s output: it becomes the active one and
    /// the prompt leaves the others (`ActiveScreenMonitor`).
    fn activate(&mut self, w: WindowId, cx: &mut Ctx<Msg>) {
        if self.active != Some(w) {
            self.active = Some(w);
            self.visible = false;
            self.retarget(cx);
        }
    }

    fn check_block(&mut self, cx: &mut Ctx<Msg>) {
        let b = self.hover.is_some() && self.hover == self.active && !self.password.is_empty();
        if b != self.blocked {
            self.blocked = b;
            if b {
                self.fade_gen += 1;
                self.set_visible(true, cx);
            } else {
                self.restart_fade(cx);
            }
        }
    }

    /// `handleMessage`: a new line, or the bounce when it repeats.
    fn notify(&mut self, msg: &str, cx: &mut Ctx<Msg>) {
        if msg.is_empty() || self.note.lines().any(|l| l == msg) {
            return;
        }
        if !self.note.is_empty() {
            self.note.push('\n');
        }
        self.note.push_str(msg);
        self.set_visible(true, cx);
    }

    fn add_output(&mut self, o: OutputInfo, cx: &mut Ctx<Msg>) {
        let opts = WindowOptions::new("Caelum lock").lock();
        let opts = if o.name.is_empty() {
            opts
        } else {
            opts.output(o.name.clone())
        };
        let window = cx.open_window(opts);
        let scale = o.scale.max(1) as f32;
        let px = (o.width.max(1) as u32, o.height.max(1) as u32);
        let icons = Icons::load(&self.s.look.icon_theme, scale, self.s.look.colors.text);
        let mut launch = Anim::new(0.0, LAUNCH, false);
        launch.go(1.0, Instant::now());
        let always = idle_clock(&self.s.look.lock);
        self.surfaces.push(Surface {
            output: o.name.clone(),
            window,
            scale,
            keys: None,
            frame: RefCell::new(None),
            plain: !self.s.look.wallpaper,
            seen_move: false,
            launch,
            picture: Anim::new(0.0, UI, true),
            factor: Anim::new(0.0, FACTOR, true),
            ui: Anim::new(0.0, UI, true),
            shadow: Anim::new(if always { 1.0 } else { 0.0 }, FACTOR, true),
            icons,
        });
        if self.s.look.wallpaper {
            let look = &self.s.look;
            let (cfg, dark, light, cache) =
                (look.lock.clone(), look.dark, look.light, look.cache.clone());
            let (name, source) = (o.name, self.source.clone());
            cx.spawn(move || load_backdrop(name, &cfg, dark, light, px, cache.as_deref(), &source));
        }
        self.tick(cx);
    }

    /// Read the players now and again in a second while the prompt shows.
    fn poll_media(&mut self, cx: &mut Ctx<Msg>) {
        let Some(bus) = self
            .s
            .look
            .session_bus
            .clone()
            .filter(|_| self.s.look.lock.show_media_controls)
        else {
            return;
        };
        cx.spawn(move || Msg::MediaNow(media::current(&bus)));
        cx.after(MEDIA_POLL, Msg::MediaPoll(self.media_gen));
    }

    fn surface(&mut self, output: &str) -> Option<&mut Surface> {
        self.surfaces.iter_mut().find(|s| s.output == output)
    }
}

/// One output's background: the cached keyframes when the cache holds
/// them, else the picture scaled (and its cache key).
fn load_backdrop(
    name: String,
    cfg: &caelum_config::Lock,
    dark: bool,
    light: bool,
    px: (u32, u32),
    cache: Option<&std::path::Path>,
    source: &Mutex<Option<(PathBuf, Arc<Pixels>)>>,
) -> Msg {
    let Some(path) = wallpaper::resolve(cfg.wallpaper.as_deref(), dark, px) else {
        return Msg::NoWallpaper(name, "no wallpaper found".into());
    };
    let key = cache.and_then(|_| crate::cache::key(&path, px, cfg.fill, light, KEYFRAMES));
    if let (Some(dir), Some(key)) = (cache, &key) {
        let t = Instant::now();
        if let Some(k) = crate::cache::load(dir, key) {
            eprintln!(
                "caelum-lock: keyframes for {} from the cache in {:?}",
                path.display(),
                t.elapsed()
            );
            return Msg::Processed(name, Arc::new(k), None);
        }
    }
    match load_sharp(cfg, &path, px, source) {
        Ok(p) => Msg::Sharp(name, Arc::new(p), key),
        Err(e) => Msg::NoWallpaper(name, e),
    }
}

/// The wallpaper for one output, decoded once for all of them.
fn load_sharp(
    cfg: &caelum_config::Lock,
    path: &std::path::Path,
    px: (u32, u32),
    source: &Mutex<Option<(PathBuf, Arc<Pixels>)>>,
) -> Result<Pixels, String> {
    let src = {
        let mut cached = source.lock().unwrap_or_else(|e| e.into_inner());
        match &*cached {
            Some((p, img)) if p == path => img.clone(),
            _ => {
                let t = Instant::now();
                let img = Arc::new(wallpaper::decode(path)?);
                eprintln!(
                    "caelum-lock: wallpaper {} ({}x{}) decoded in {:?}",
                    path.display(),
                    img.width,
                    img.height,
                    t.elapsed()
                );
                *cached = Some((path.to_path_buf(), img.clone()));
                img
            }
        }
    };
    let t = Instant::now();
    let placed = wallpaper::place(&src, cfg.fill, px.0, px.1);
    eprintln!(
        "caelum-lock: wallpaper scaled to {}x{} in {:?}",
        px.0,
        px.1,
        t.elapsed()
    );
    Ok(placed)
}

impl App for Lock {
    type Message = Msg;

    fn init(&mut self, cx: &mut Ctx<Msg>) {
        cx.after(clock::until_next_minute(), Msg::Tick);
        cx.after(LOCK_DEADLINE, Msg::LockDeadline);
        crate::signals::forward_unlock(cx.proxy());
        if let Some(bus) = self.s.look.system_bus.clone() {
            let seat = self.s.look.seat.clone();
            cx.spawn(move || Msg::Actions(session::probe(&bus, seat.as_deref())));
        }
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        match msg {
            Msg::Tick => {
                (self.time, self.date) = self.clock.now();
                cx.after(clock::until_next_minute(), Msg::Tick);
            }
            Msg::Key(_) | Msg::Escape(_) | Msg::Submit if self.grace_unlock(cx) => {}
            Msg::Key(w) => {
                // `Keys.onPressed: uiVisible = true` on the focused output.
                self.activate(w, cx);
                self.set_visible(true, cx);
                self.check_block(cx);
            }
            Msg::Escape(w) => {
                if self.visible && self.active == Some(w) {
                    self.password.clear();
                    self.set_visible(false, cx);
                    self.check_block(cx);
                }
                // kscreenlocker turns the screens off on Escape's release;
                // the compositor waits for the key to come up.
                if self.s.look.screens_off {
                    cx.spawn(|| Msg::ScreensOffSent(screens_off()));
                }
            }
            Msg::ScreensOffSent(r) => {
                if let Err(e) = r {
                    eprintln!("caelum-lock: cannot turn the screens off: {e}");
                }
            }
            Msg::Submit => {
                if self.checking.is_some() {
                    return;
                }
                self.checking = Some(self.password.chars());
                let password = std::mem::take(&mut self.password);
                let (service, user, confdir) = (
                    self.s.service.clone(),
                    self.s.login.clone(),
                    self.s.confdir.clone(),
                );
                cx.spawn(move || {
                    Msg::Checked(pam::authenticate(
                        &service,
                        &user,
                        confdir.as_deref(),
                        password,
                    ))
                });
            }
            Msg::Checked(a) => {
                self.checking = None;
                if a.ok {
                    eprintln!("caelum-lock: authenticated; unlocking");
                    self.finish(EXIT_UNLOCKED, cx);
                } else {
                    eprintln!("caelum-lock: {}", a.message);
                    // `onFailed`: the message, a cleared field, the shake.
                    self.notify("Unlocking failed", cx);
                    for n in &a.notes {
                        self.notify(n, cx);
                    }
                    self.note_gen += 1;
                    cx.after(NOTE_CLEAR, Msg::ClearNote(self.note_gen));
                    self.shake = Some(Instant::now());
                    self.check_block(cx);
                    self.tick(cx);
                }
            }
            Msg::Unlock => {
                eprintln!("caelum-lock: unlock requested by the session");
                self.finish(EXIT_UNLOCKED, cx);
            }
            Msg::EndGrace => {
                if self.grace.end() {
                    eprintln!("caelum-lock: the grace period ends at the session's request");
                }
            }
            Msg::LockDeadline => {
                if !self.locked {
                    eprintln!(
                        "caelum-lock: the compositor did not lock within {LOCK_DEADLINE:?} (no ext-session-lock?)"
                    );
                    self.finish(EXIT_NOT_LOCKED, cx);
                }
            }
            Msg::Frame => {
                let now = Instant::now();
                let shaking = self.shake.is_some_and(|t| now < t + SHAKE);
                if !shaking {
                    self.shake = None;
                }
                self.ticking = false;
                if shaking || self.surfaces.iter().any(|s| s.animating(now)) {
                    self.tick(cx);
                }
            }
            // The first motion on a surface may be the pointer entering it
            // as it maps, not the user: as for the prompt, it only arms.
            Msg::Pointer(w, PointerKind::Move)
                if self.surfaces.iter().any(|s| s.window == w && s.seen_move)
                    && self.grace_unlock(cx) => {}
            Msg::Pointer(
                _,
                PointerKind::Down(_) | PointerKind::Up(_) | PointerKind::Wheel { .. },
            ) if self.grace_unlock(cx) => {}
            Msg::Pointer(w, kind) => match kind {
                PointerKind::Leave => {
                    if self.hover == Some(w) {
                        self.hover = None;
                        self.check_block(cx);
                    }
                }
                PointerKind::Move => {
                    self.hover = Some(w);
                    self.activate(w, cx);
                    // `uiVisible = seenPositionChange`: the first motion
                    // only arms it.
                    let seen = self
                        .surfaces
                        .iter()
                        .find(|s| s.window == w)
                        .is_some_and(|s| s.seen_move);
                    if let Some(s) = self.surfaces.iter_mut().find(|s| s.window == w) {
                        s.seen_move = true;
                    }
                    self.set_visible(seen, cx);
                    self.check_block(cx);
                }
                PointerKind::Down(_) => {
                    self.hover = Some(w);
                    self.activate(w, cx);
                    self.set_visible(true, cx);
                    self.check_block(cx);
                }
                _ => {}
            },
            Msg::FadeOut(g) => {
                if g == self.fade_gen && !self.blocked {
                    self.set_visible(false, cx);
                }
            }
            Msg::ClearNote(g) => {
                if g == self.note_gen {
                    self.note.clear();
                }
            }
            Msg::Blink => {
                if self.visible {
                    self.caret = !self.caret;
                    cx.after(BLINK, Msg::Blink);
                } else {
                    self.caret = true;
                }
            }
            Msg::Sharp(output, p, key) => {
                let Some(s) = self.surface(&output) else {
                    return;
                };
                s.keys = Some(Arc::new(Keyframes::sharp((*p).clone())));
                *s.frame.borrow_mut() = None;
                s.picture.go(1.0, Instant::now());
                let light = self.s.look.light;
                self.tick(cx);
                cx.spawn(move || {
                    let t = Instant::now();
                    let k = Keyframes::new((*p).clone(), KEYFRAMES, light);
                    eprintln!(
                        "caelum-lock: {KEYFRAMES} blurred keyframes at {}x{} in {:?}",
                        k.width,
                        k.height,
                        t.elapsed()
                    );
                    Msg::Processed(output, Arc::new(k), key)
                });
            }
            Msg::Processed(output, k, key) => {
                let Some(s) = self.surface(&output) else {
                    return;
                };
                s.keys = Some(k.clone());
                *s.frame.borrow_mut() = None;
                s.picture.go(1.0, Instant::now());
                self.tick(cx);
                if let (Some(key), Some(dir)) = (key, self.s.look.cache.clone()) {
                    cx.spawn(move || {
                        Msg::Stored(crate::cache::store(&dir, &key, &k).map_err(|e| e.to_string()))
                    });
                }
            }
            Msg::Stored(r) => {
                if let Err(e) = r {
                    eprintln!("caelum-lock: cannot cache the wallpaper: {e}");
                }
            }
            Msg::NoWallpaper(output, e) => {
                eprintln!("caelum-lock: no wallpaper on {output}: {e}");
                if let Some(s) = self.surface(&output) {
                    s.plain = true;
                }
            }
            // Plasma's `canSwitchUser` also needs the `start_new_session`
            // action allowed.
            Msg::Actions(a) => {
                self.actions = Actions {
                    switch_user: a.switch_user && self.s.look.lock.allow_switch_user,
                    ..a
                }
            }
            Msg::Action(a) => {
                let Some(bus) = self.s.look.system_bus.clone() else {
                    return;
                };
                let seat = self.s.look.seat.clone();
                eprintln!("caelum-lock: {a:?}");
                cx.spawn(move || Msg::ActionDone(a, session::run(&bus, seat.as_deref(), a)));
            }
            Msg::ActionDone(a, r) => {
                if let Err(e) = r {
                    eprintln!("caelum-lock: {a:?} failed: {e}");
                }
            }
            Msg::MediaPoll(g) => {
                if g == self.media_gen && self.visible {
                    self.poll_media(cx);
                }
            }
            Msg::MediaNow(p) => {
                let want = p.as_ref().and_then(|p| p.art.clone());
                if want.as_ref() != self.art.as_ref().map(|a| &a.0) {
                    self.art = None;
                    if let Some(path) = want {
                        let px = (MEDIA_H
                            * self.surfaces.iter().map(|s| s.scale).fold(1.0, f32::max))
                        .round() as u32;
                        cx.spawn(move || {
                            let img = wallpaper::decode(&path).ok().map(|src| {
                                let p = wallpaper::place(&src, caelum_config::Fill::Cover, px, px);
                                Image::from_premul(p.width, p.height, p.data)
                            });
                            Msg::MediaArt(path, img)
                        });
                    }
                }
                self.player = p;
            }
            Msg::MediaArt(path, img) => {
                if self.player.as_ref().and_then(|p| p.art.as_ref()) == Some(&path) {
                    self.art = Some((path, img));
                }
            }
            Msg::MediaCommand(member) => {
                let (Some(bus), Some(p)) = (self.s.look.session_bus.clone(), self.player.as_ref())
                else {
                    return;
                };
                let name = p.bus_name.clone();
                cx.spawn(move || {
                    if let Err(e) = media::command(&bus, &name, member) {
                        eprintln!("caelum-lock: {member} failed: {e}");
                    }
                    Msg::MediaNow(media::current(&bus))
                });
            }
        }
    }

    fn on_key(&mut self, key: &KeyEvent, window: WindowId) -> Option<Msg> {
        if self.checking.is_some() {
            return None;
        }
        let m = key.mods;
        // A letter tells the Caps Lock state: upper case without Shift, or
        // lower case with it.
        if let Some(c) = key
            .text
            .as_deref()
            .and_then(|t| t.chars().next())
            .filter(|c| c.is_lowercase() != c.is_uppercase())
        {
            self.caps = c.is_uppercase() != m.shift;
        }
        match key.key {
            Key::CapsLock => self.caps = !self.caps,
            Key::Enter => return Some(Msg::Submit),
            Key::Escape if key.repeat => return None,
            Key::Escape => return Some(Msg::Escape(window)),
            Key::Backspace if m.ctrl => self.password.clear(),
            Key::Backspace => self.password.pop(),
            Key::Char('u') if m.ctrl => self.password.clear(),
            _ => {
                if let Some(text) = key
                    .text
                    .as_deref()
                    .filter(|t| !m.ctrl && !m.alt && !m.logo && !t.chars().any(char::is_control))
                {
                    self.password.push_str(text);
                }
            }
        }
        Some(Msg::Key(window))
    }

    fn display(&mut self, event: DisplayEvent, cx: &mut Ctx<Msg>) {
        match event {
            DisplayEvent::Outputs(list) => {
                // One lock surface per output, as ext-session-lock asks; the
                // first one asks the compositor to lock.
                let gone: Vec<WindowId> = self
                    .surfaces
                    .iter()
                    .filter(|s| !list.iter().any(|o| o.name == s.output))
                    .map(|s| s.window)
                    .collect();
                for w in gone {
                    cx.close_window(w);
                    if self.active == Some(w) {
                        self.active = None;
                        self.visible = false;
                    }
                }
                self.surfaces
                    .retain(|s| list.iter().any(|o| o.name == s.output));
                for o in list {
                    if !self.surfaces.iter().any(|s| s.output == o.name) {
                        self.add_output(o, cx);
                    }
                }
            }
            DisplayEvent::Locked => {
                self.locked = true;
                eprintln!("caelum-lock: locked");
                if let Some(g) = self.grace.start(boot_time()) {
                    eprintln!("caelum-lock: input within {g:?} unlocks without a password");
                }
                if let Some(mut f) = self.s.ready.take() {
                    let _ = f.write_all(b"LOCKED\n");
                }
            }
            DisplayEvent::LockFinished => {
                // Before `locked`, the compositor refused (another locker
                // holds the session); after it, the compositor ended the lock
                // itself. Either way no lock is ours to keep.
                if self.locked {
                    eprintln!("caelum-lock: the compositor ended the lock");
                    self.finish(EXIT_UNLOCKED, cx);
                } else {
                    eprintln!("caelum-lock: the compositor refused the lock");
                    self.finish(EXIT_REFUSED, cx);
                }
            }
            DisplayEvent::Closed(_) => {}
        }
    }

    fn theme(&self) -> Theme {
        self.s.theme.clone()
    }

    fn view(&self, window: WindowId) -> Element<Msg> {
        let Some(s) = self.surfaces.iter().find(|s| s.window == window) else {
            return boxed().into();
        };
        let now = Instant::now();
        let look = &self.s.look;
        let c = look.colors;
        let launch = s.launch.value(now);
        let backdrop = s.backdrop(s.factor.value(now), launch * s.picture.value(now));
        let fill = if s.plain {
            Color::BLACK.lerp(c.background, launch)
        } else {
            Color::BLACK
        };
        let mut screen =
            Screen::new(backdrop, fill).on_pointer(move |k, _| Msg::Pointer(window, k));

        // The clock: always (Plasma's default), with its shadow while the
        // prompt is hidden.
        let ui = s.ui.value(now) * launch;
        let lock = &look.lock;
        // `alwaysShowClock && !hideClockWhenIdle` keeps it while the prompt
        // is hidden; otherwise it comes and goes with the prompt.
        let keep = idle_clock(lock);
        let clock_a = launch * if keep { 1.0 } else { s.ui.value(now) };
        if clock_a > 0.0 {
            let shadow = s.shadow.value(now) * launch;
            let clock = column(vec![
                Element::new(
                    Label::new(self.time.clone(), pt(72.0), c.text.with_alpha(clock_a))
                        .weight(Weight::SemiBold)
                        .spacing(-3.0)
                        .shadow(shadow),
                ),
                Element::new(
                    Label::new(self.date.clone(), pt(24.0), c.text.with_alpha(clock_a))
                        .shadow(shadow),
                ),
            ])
            .gap(LAYOUT_SPACING)
            .align(Align::Center);
            screen = screen.child(Slot::Clock, clock);
        }

        if ui > 0.0 {
            let shake = self.shake.map_or(0.0, |t| {
                shake_offset(now.saturating_duration_since(t).as_secs_f32() / SHAKE.as_secs_f32())
            });
            screen = screen.shake(shake);
            let icons = &s.icons;
            screen = screen
                .child(
                    Slot::Avatar,
                    Element::new(Avatar {
                        icon: icons.user.clone(),
                        size: 7.0 * GRID,
                        colors: c,
                        alpha: ui,
                    }),
                )
                .child(
                    Slot::Name,
                    Element::new(Label::new(
                        self.s.display_name.clone(),
                        pt(16.0),
                        c.text.with_alpha(ui),
                    )),
                );
            let mut parts: Vec<&str> = Vec::new();
            if self.caps {
                parts.push("Caps Lock is on");
            }
            if !self.note.is_empty() {
                parts.push(&self.note);
            }
            let note = Label::new(parts.join(" • "), pt(12.0), c.text.with_alpha(ui))
                .italic()
                .max_width(16.0 * GRID);
            screen = screen.child(Slot::Note, Element::new(note));
            let chars = self.checking.unwrap_or(self.password.chars());
            let field = Field::new(
                chars,
                "Password",
                Size::new(16.0 * GRID - LAYOUT_SPACING - FIELD_H, FIELD_H),
                pt(11.0),
                c,
                ui,
            )
            .caret(self.visible && self.caret && self.checking.is_none());
            screen = screen.child(Slot::Field, Element::new(field)).child(
                Slot::Unlock,
                Element::new(Press::square(
                    icons.next.clone(),
                    FIELD_H,
                    c,
                    ui,
                    Msg::Submit,
                )),
            );
            if let Some(p) = &self.player {
                screen = screen.child(
                    Slot::Media,
                    media_row(p, self.art.as_ref().and_then(|a| a.1.clone()), icons, c, ui),
                );
            }
            let a = self.actions;
            let mut buttons: Vec<Element<Msg>> = Vec::new();
            for (on, icon, label, act) in [
                (a.suspend, &icons.suspend, "Slee&p", Action::Suspend),
                (
                    a.hibernate,
                    &icons.hibernate,
                    "&Hibernate",
                    Action::Hibernate,
                ),
                (
                    a.switch_user,
                    &icons.switch_user,
                    "Switch &User",
                    Action::SwitchUser,
                ),
            ] {
                if on {
                    buttons.push(Element::new(Press::action(
                        icon.clone(),
                        label.replace('&', ""),
                        c,
                        ui,
                        Msg::Action(act),
                    )));
                }
            }
            if !buttons.is_empty() {
                screen = screen.child(Slot::Actions, row(buttons).gap(crate::greeter::LARGE));
            }
        }
        Element::new(screen)
    }
}

/// `MediaControls.qml`: art, title and artist, then the three buttons.
fn media_row(p: &Player, art: Option<Image>, icons: &Icons, c: Colors, a: f32) -> Element<Msg> {
    let title = if p.title.is_empty() {
        "No title"
    } else {
        &p.title
    };
    let artist = if p.artist.is_empty() {
        &p.identity
    } else {
        &p.artist
    };
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if let Some(img) = art {
        parts.push(Element::new(crate::greeter::Picture {
            image: img,
            size: MEDIA_H,
            alpha: a,
        }));
    }
    let w = 16.0 * GRID - MEDIA_H - 3.0 * 30.0;
    parts.push(
        column(vec![
            Element::new(
                Label::new(title, pt(11.0), c.text.with_alpha(a))
                    .left()
                    .max_width(w),
            ),
            Element::new(
                Label::new(artist.as_str(), pt(10.0), c.inactive.with_alpha(a))
                    .left()
                    .max_width(w),
            ),
        ])
        .gap(2.0)
        .el(),
    );
    parts.push(spacer());
    let on = p.can_control;
    if p.can_prev {
        parts.push(Element::new(Press::tool(
            icons.previous.clone(),
            "Previous track",
            30.0,
            c,
            a,
            on,
            Msg::MediaCommand("Previous"),
        )));
    }
    let play = if p.playing() {
        (&icons.pause, "Pause")
    } else {
        (&icons.play, "Play")
    };
    parts.push(Element::new(Press::tool(
        play.0.clone(),
        play.1,
        30.0,
        c,
        a,
        on,
        Msg::MediaCommand("PlayPause"),
    )));
    if p.can_next {
        parts.push(Element::new(Press::tool(
            icons.skip.clone(),
            "Next track",
            30.0,
            c,
            a,
            on,
            Msg::MediaCommand("Next"),
        )));
    }
    row(parts)
        .gap(crate::greeter::SMALL)
        .align(Align::Center)
        .size_px(16.0 * GRID, MEDIA_H)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The session can end the grace before the lock holds (logind's Lock
    /// or sleep right after an idle lock); it must not start afterwards.
    #[test]
    fn grace_ends_whenever_the_session_says() {
        let s = Duration::from_secs;
        let mut g = Grace::new(Some(s(5)));
        assert!(!g.free(s(0)), "not before the lock holds");
        assert_eq!(g.start(s(100)), Some(s(5)));
        assert!(g.free(s(104)) && !g.free(s(105)));
        assert_eq!(g.start(s(200)), None, "it starts once");
        assert!(!g.free(s(201)));

        let mut g = Grace::new(Some(s(5)));
        assert!(g.end(), "ended before the lock holds");
        assert_eq!(g.start(s(100)), None);
        assert!(!g.free(s(101)));

        let mut g = Grace::new(Some(s(5)));
        g.start(s(100));
        assert!(g.end() && !g.free(s(101)) && !g.end());

        assert_eq!(Grace::new(Some(Duration::ZERO)), Grace::Off);
        assert!(!Grace::new(None).end());
    }

    #[test]
    fn shake_swings_and_settles() {
        assert_eq!(shake_offset(0.0), 0.0);
        assert_eq!(shake_offset(1.0), 0.0);
        let peak = (0..=600)
            .map(|i| shake_offset(i as f32 / 600.0).abs())
            .fold(0.0, f32::max);
        assert!((peak - 15.0).abs() < 0.01, "{peak}");
        assert!(shake_offset(0.02) < 0.0, "moves left first");
    }

    #[test]
    fn anim_eases_from_where_it_is() {
        let t0 = Instant::now();
        let mut a = Anim {
            from: 0.0,
            to: 0.0,
            start: t0,
            dur: Duration::from_millis(800),
            quad: true,
        };
        a.go(1.0, t0);
        assert_eq!(a.value(t0), 0.0);
        assert_eq!(a.value(t0 + Duration::from_millis(400)), 0.5);
        assert_eq!(a.value(t0 + Duration::from_millis(800)), 1.0);
        assert!(
            a.running(t0 + Duration::from_millis(799))
                && !a.running(t0 + Duration::from_millis(800))
        );
        // Reversed half-way: starts from 0.5, not from 1.
        a.go(0.0, t0 + Duration::from_millis(400));
        assert_eq!(a.value(t0 + Duration::from_millis(400)), 0.5);
    }
}
