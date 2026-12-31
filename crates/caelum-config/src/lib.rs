//! Caelum's configuration.
//!
//! One TOML file, `~/.config/caelum/caelum.toml`, configures every Caelum
//! component. The compositor, the shell, the locker and the session manager
//! each read the parts they need. On first start the file is written by
//! [`plasma::import`] from an existing KDE Plasma setup, so the desktop comes
//! up arranged the way Plasma was; without Plasma the defaults are used.
//!
//! Every struct takes `#[serde(default)]`, so a file only needs the keys it
//! changes and an older file keeps loading after new keys are added.

pub mod color;
pub mod cvt;
pub mod decoration_palette;
pub mod desktop_entry;
pub mod kconfig;
pub mod keys;
pub mod kwinrules;
pub mod notifications;
pub mod paths;
pub mod plasma;
pub mod tiles;

pub use color::Color;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Tells NVIDIA's driver (620.85) not to time what it gives the GPU. It notes
/// the start and end of every submission in a list it never empties, 16 bytes
/// a frame at least: 115 MB a day in the compositor, whose memory is never
/// swapped. The name is the driver's own for the setting, on by default; no
/// document describes it, and a driver without it ignores the variable. The
/// compositor and Xwayland get it, and with the compositor's environment what
/// a shortcut starts; the rest of the session does not.
pub const NVIDIA_NO_TIMES: (&str, &str) = ("__GL_4718a5", "0");

/// The whole configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub session: Session,
    pub theme: Theme,
    pub input: Input,
    pub windows: Windows,
    pub idle: Idle,
    pub launcher: Launcher,
    pub desktop: Desktop,
    #[serde(rename = "output")]
    pub outputs: Vec<OutputConfig>,
    #[serde(rename = "panel")]
    pub panels: Vec<Panel>,
    #[serde(rename = "shortcut")]
    pub shortcuts: Vec<Shortcut>,
    // Added for hot corners.
    pub screen_edges: ScreenEdges,
    pub lock: Lock,
    // Added for application progress and notification settings.
    pub notifications: notifications::Notifications,
    // Added for System Settings.
    pub night_light: NightLight,
    // Added for KWin's effect settings.
    pub effects: Effects,
}

/// KWin's effects as Plasma's settings turn them on or off and set them up
/// (`kwinrc` `[Plugins] <id>Enabled` and `[Effect-<id>]`; klaunchrc for
/// `startupfeedback`). Fields are named after KWin's plugin ids; the
/// defaults are KWin 6.8.4's. The screen edge glow (`screenedge`) is
/// `screen_edges.glow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    /// A look change shows the old frames fading into the new ones.
    pub blendchanges: bool,
    pub blur: BlurEffect,
    /// `org.kde.kwin.ColorPicker` answers.
    pub colorpicker: bool,
    /// A modal dialog dims its parent.
    pub dialogparent: bool,
    /// An authentication prompt dims every other window.
    pub dimscreen: bool,
    /// Menus and tooltips fade in and out.
    pub fadingpopups: bool,
    /// A window that stops answering turns grey.
    pub frozenapp: bool,
    /// Going fullscreen and back morphs the window.
    pub fullscreen: bool,
    /// The switcher shows the selected window and fades the others.
    pub highlightwindow: bool,
    pub kscreen: KscreenEffect,
    pub login: LoginEffect,
    /// The logout screen fades in and out.
    pub logout: bool,
    /// Maximizing and restoring morphs the window.
    pub maximize: bool,
    /// `org.kde.KWin.Effect.OutputLocator1` shows the screens' labels.
    pub outputlocator: bool,
    pub overview: OverviewEffect,
    pub scale: ScaleEffect,
    /// KWin's `ScreenShot2` D-Bus interface answers (a plugin, read at
    /// start by KWin; here whenever it changes).
    pub screenshot: bool,
    /// A screen's rotation turns the picture into place.
    pub screentransform: bool,
    /// The desktop stays while the session quits.
    pub sessionquit: bool,
    pub shakecursor: ShakeCursorEffect,
    pub slide: SlideEffect,
    /// Notifications slide in from the edge beside them.
    pub slidingnotifications: bool,
    pub slidingpopups: SlidingPopupsEffect,
    /// Minimizing and restoring squash the window.
    pub squash: bool,
    pub startupfeedback: StartupFeedbackEffect,
    pub systembell: SystemBellEffect,
    /// The tile editor (Meta+T).
    pub tileseditor: bool,
    /// "Show desktop" moves the windows out of the way.
    pub windowaperture: bool,
    pub windowview: WindowViewEffect,
    pub zoom: ZoomEffect,
    // Off by default in KWin.
    pub magiclamp: MagicLampEffect,
}

impl Default for Effects {
    fn default() -> Self {
        Effects {
            blendchanges: true,
            blur: BlurEffect::default(),
            colorpicker: true,
            dialogparent: true,
            dimscreen: true,
            fadingpopups: true,
            frozenapp: true,
            fullscreen: true,
            highlightwindow: true,
            kscreen: KscreenEffect::default(),
            login: LoginEffect::default(),
            logout: true,
            maximize: true,
            outputlocator: true,
            overview: OverviewEffect::default(),
            scale: ScaleEffect::default(),
            screenshot: true,
            screentransform: true,
            sessionquit: true,
            shakecursor: ShakeCursorEffect::default(),
            slide: SlideEffect::default(),
            slidingnotifications: true,
            slidingpopups: SlidingPopupsEffect::default(),
            squash: true,
            startupfeedback: StartupFeedbackEffect::default(),
            systembell: SystemBellEffect::default(),
            tileseditor: true,
            windowaperture: true,
            windowview: WindowViewEffect::default(),
            zoom: ZoomEffect::default(),
            magiclamp: MagicLampEffect::default(),
        }
    }
}

impl Effects {
    /// Each effect's KWin id with its `[Plugins] <id>Enabled` flag, in
    /// id order (the screen edge glow, `screenedge`, is `screen_edges.glow`).
    pub fn flags_mut(&mut self) -> Vec<(&'static str, &mut bool)> {
        vec![
            ("blendchanges", &mut self.blendchanges),
            ("blur", &mut self.blur.enabled),
            ("colorpicker", &mut self.colorpicker),
            ("dialogparent", &mut self.dialogparent),
            ("dimscreen", &mut self.dimscreen),
            ("fadingpopups", &mut self.fadingpopups),
            ("frozenapp", &mut self.frozenapp),
            ("fullscreen", &mut self.fullscreen),
            ("highlightwindow", &mut self.highlightwindow),
            ("kscreen", &mut self.kscreen.enabled),
            ("login", &mut self.login.enabled),
            ("logout", &mut self.logout),
            ("maximize", &mut self.maximize),
            ("outputlocator", &mut self.outputlocator),
            ("overview", &mut self.overview.enabled),
            ("scale", &mut self.scale.enabled),
            ("screenshot", &mut self.screenshot),
            ("screentransform", &mut self.screentransform),
            ("sessionquit", &mut self.sessionquit),
            ("shakecursor", &mut self.shakecursor.enabled),
            ("slide", &mut self.slide.enabled),
            ("slidingnotifications", &mut self.slidingnotifications),
            ("slidingpopups", &mut self.slidingpopups.enabled),
            ("squash", &mut self.squash),
            ("startupfeedback", &mut self.startupfeedback.enabled),
            ("systembell", &mut self.systembell.enabled),
            ("tileseditor", &mut self.tileseditor),
            ("windowaperture", &mut self.windowaperture),
            ("windowview", &mut self.windowview.enabled),
            ("zoom", &mut self.zoom.enabled),
            ("magiclamp", &mut self.magiclamp.enabled),
        ]
    }
}

/// `blur` (`[Effect-blur]`): what is behind a surface that asks for it
/// shows blurred.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlurEffect {
    pub enabled: bool,
    /// `BlurStrength`, 1 to 15.
    pub strength: u32,
    /// `NoiseStrength`, 0 (none) to 14.
    pub noise: u32,
    /// `Saturation`, in percent.
    pub saturation: u32,
}

impl Default for BlurEffect {
    fn default() -> Self {
        BlurEffect { enabled: true, strength: 15, noise: 5, saturation: 150 }
    }
}

/// `kscreen`: the screens fade to black before they turn off, and back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KscreenEffect {
    pub enabled: bool,
    /// `[Effect-Kscreen] Duration` (KWin reads that group, capital K, at
    /// each change; the animation speed does not apply).
    pub duration_ms: u32,
}

impl Default for KscreenEffect {
    fn default() -> Self {
        KscreenEffect { enabled: true, duration_ms: 250 }
    }
}

/// `login`: the splash fades out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoginEffect {
    pub enabled: bool,
    /// `FadeToBlack`: it darkens to black first.
    pub fade_to_black: bool,
}

impl Default for LoginEffect {
    fn default() -> Self {
        LoginEffect { enabled: true, fade_to_black: false }
    }
}

/// `overview` (`[Effect-overview]`; its screen edge is
/// `screen_edges.overview`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverviewEffect {
    pub enabled: bool,
    /// `IgnoreMinimized`: minimized windows are left out.
    pub ignore_minimized: bool,
    /// `FilterWindows`: typing filters the windows.
    pub filter_windows: bool,
}

impl Default for OverviewEffect {
    fn default() -> Self {
        OverviewEffect { enabled: true, ignore_minimized: false, filter_windows: true }
    }
}

/// `scale` (`[Effect-scale]`): windows scale and fade as they open and
/// close.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScaleEffect {
    pub enabled: bool,
    /// `Duration`; 0 is the default, 200 ms. Either is multiplied by the
    /// animation speed, as KWin does.
    pub duration_ms: u32,
    /// `InScale`: the size an opening window starts at.
    pub in_scale: f64,
    /// `OutScale`: the size a closing window ends at.
    pub out_scale: f64,
}

impl Default for ScaleEffect {
    fn default() -> Self {
        ScaleEffect { enabled: true, duration_ms: 0, in_scale: 0.8, out_scale: 0.8 }
    }
}

/// `shakecursor` (`[Effect-shakecursor]`): shaking the pointer magnifies
/// the cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShakeCursorEffect {
    pub enabled: bool,
    /// `TimeInterval`: how far back the shake detector looks.
    pub interval_ms: u32,
    /// `Sensitivity`: how much shaking it takes.
    pub sensitivity: f64,
    /// `Magnification`: the cursor's size at the first shake.
    pub magnification: f64,
    /// `OverMagnification`: added at each shake after that.
    pub over_magnification: f64,
}

impl Default for ShakeCursorEffect {
    fn default() -> Self {
        ShakeCursorEffect {
            enabled: true,
            interval_ms: 1000,
            sensitivity: 4.0,
            magnification: 3.0,
            over_magnification: 1.0,
        }
    }
}

/// `slide` (`[Effect-slide]`): switching desktops slides the view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlideEffect {
    pub enabled: bool,
    /// `HorizontalGap`, `VerticalGap`: pixels between desktops.
    pub horizontal_gap: u32,
    pub vertical_gap: u32,
    /// `SlideBackground`: the desktop background slides with the windows.
    pub slide_background: bool,
}

impl Default for SlideEffect {
    fn default() -> Self {
        SlideEffect { enabled: true, horizontal_gap: 45, vertical_gap: 20, slide_background: true }
    }
}

/// `slidingpopups` (`[Effect-slidingpopups]`): surfaces that ask for it
/// slide in from an edge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlidingPopupsEffect {
    pub enabled: bool,
    /// `SlideInTime`, `SlideOutTime`; 0 is the default, 200 ms. Either is
    /// multiplied by the animation speed, as KWin does.
    pub in_ms: u32,
    pub out_ms: u32,
}

impl Default for SlidingPopupsEffect {
    fn default() -> Self {
        SlidingPopupsEffect { enabled: true, in_ms: 0, out_ms: 0 }
    }
}

/// `startupfeedback` (klaunchrc `[FeedbackStyle]`, `[BusyCursorSettings]`):
/// a starting application's icon beside the cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupFeedbackEffect {
    pub enabled: bool,
    pub style: StartupFeedbackStyle,
    /// `Timeout`: how long a start shows at most.
    pub timeout_s: u32,
}

impl Default for StartupFeedbackEffect {
    fn default() -> Self {
        StartupFeedbackEffect { enabled: true, style: StartupFeedbackStyle::Bouncing, timeout_s: 5 }
    }
}

/// KWin's feedback types, from klaunchrc's `BusyCursor`, `Bouncing` and
/// `Blinking`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupFeedbackStyle {
    /// `BusyCursor=false`.
    None,
    #[default]
    Bouncing,
    Blinking,
    /// Neither bouncing nor blinking: the icon stands still.
    Passive,
}

/// `systembell`: a ring from xdg-system-bell sounds (the shell plays it,
/// as kaccessrc `[Bell]` says) and, with the visible bell, flashes the
/// window (kaccessrc `[Bell]`, which KWin's effect reads).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemBellEffect {
    pub enabled: bool,
    /// `VisibleBell`.
    pub visible: bool,
    /// `VisibleBellInvert`: the window's colours turn over, else it is
    /// filled with `color`.
    pub invert: bool,
    /// `VisibleBellColor`.
    pub color: Color,
    /// `VisibleBellPause`: how long a flash lasts.
    pub pause_ms: u32,
}

impl Default for SystemBellEffect {
    fn default() -> Self {
        SystemBellEffect { enabled: true, visible: false, invert: false, color: Color::rgb(255, 0, 0), pause_ms: 500 }
    }
}

/// `magiclamp` (`[Effect-magiclamp]`, off by default): minimizing pours
/// the window into the point it goes to, as a genie into its lamp.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MagicLampEffect {
    pub enabled: bool,
    /// `AnimationDuration`; 0 means 250.
    pub duration_ms: u32,
}

/// `windowview` (`[Effect-windowview]`): Present Windows
/// (`Action::PresentWindows`; its screen edges are in `screen_edges`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowViewEffect {
    pub enabled: bool,
    /// `IgnoreMinimized`: minimized windows are left out.
    pub ignore_minimized: bool,
}

impl Default for WindowViewEffect {
    fn default() -> Self {
        WindowViewEffect { enabled: true, ignore_minimized: false }
    }
}

/// `zoom` (`[Effect-zoom]`): the screen magnifier.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ZoomEffect {
    pub enabled: bool,
    /// `ZoomFactor`: each step in multiplies the magnification by this
    /// (KWin's floor is 0.1).
    pub factor: f64,
}

impl Default for ZoomEffect {
    fn default() -> Self {
        ZoomEffect { enabled: true, factor: 1.2 }
    }
}

/// Night Light (KWin's kwinrc `[NightColor]`): the screens' colour
/// temperature drops at night. The times of day come from knighttime
/// (`org.kde.NightTime`), as KWin's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NightLight {
    pub active: bool,
    pub mode: NightLightMode,
    /// Kelvin, 1000 to 6500.
    pub day_temperature: u32,
    pub night_temperature: u32,
}

impl Default for NightLight {
    fn default() -> Self {
        NightLight { active: false, mode: NightLightMode::DarkLight, day_temperature: 6500, night_temperature: 4500 }
    }
}

/// KWin's `NightLightMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NightLightMode {
    /// The night temperature all day.
    Constant,
    /// Day and night by the time of day.
    #[default]
    DarkLight,
}

/// Screen edges and hot corners, as KWin's (`screenedge.cpp`): pushing the
/// pointer into a reserved edge or corner acts after a delay; the pointer
/// is pushed back meanwhile and a glow grows as it approaches. Imported from
/// kwinrc `[Windows] ElectricBorder*`, `[ScreenEdges]`, `[ElectricBorders]`,
/// `[Effect-overview]` and `[Plugins]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenEdges {
    /// `ElectricBorderDelay`: how long the pointer must push before the
    /// edge acts, in ms.
    pub delay_ms: u32,
    /// `ElectricBorderCooldown`: how long before the edge can act again, in
    /// ms (at least the delay plus 50).
    pub cooldown_ms: u32,
    /// `ElectricBorderPushbackPixels`: how far the pointer is pushed back
    /// while it waits; 0 acts at once.
    pub pushback: u32,
    /// `ElectricBorderAllScreenCorner`: corners on every output, not only
    /// the layout's outer ones.
    pub all_screen_corners: bool,
    /// `[ScreenEdges] RemainActiveOnFullscreen`: edges also over an active
    /// fullscreen window.
    pub remain_active_on_fullscreen: bool,
    /// `[Effect-overview] BorderActivate`: the edges that open or close the
    /// overview (idle while `effects.overview` is off).
    pub overview: Vec<ScreenEdge>,
    /// `[ElectricBorders]`: the edges with an action of their own; and the
    /// window view's (`[Effect-windowview] BorderActivate*`, idle while
    /// `effects.windowview` is off).
    pub actions: Vec<EdgeAction>,
    /// `[Plugins] screenedgeEnabled`: the glow while the pointer approaches.
    pub glow: bool,
}

impl Default for ScreenEdges {
    fn default() -> Self {
        ScreenEdges {
            delay_ms: 75,
            cooldown_ms: 350,
            pushback: 1,
            all_screen_corners: true,
            remain_active_on_fullscreen: false,
            overview: vec![ScreenEdge::TopLeft],
            actions: Vec::new(),
            glow: true,
        }
    }
}

/// An edge or corner of an output (KWin's `ElectricBorder`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenEdge {
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    TopLeft,
}

impl ScreenEdge {
    /// KWin's `ElectricBorder` number (as kwinrc lists store it).
    pub fn from_kwin(n: i32) -> Option<ScreenEdge> {
        use ScreenEdge::*;
        [Top, TopRight, Right, BottomRight, Bottom, BottomLeft, Left, TopLeft]
            .get(usize::try_from(n).ok()?)
            .copied()
    }

    /// KWin's `ElectricBorders` group key.
    pub fn kwin_key(self) -> &'static str {
        match self {
            ScreenEdge::Top => "Top",
            ScreenEdge::TopRight => "TopRight",
            ScreenEdge::Right => "Right",
            ScreenEdge::BottomRight => "BottomRight",
            ScreenEdge::Bottom => "Bottom",
            ScreenEdge::BottomLeft => "BottomLeft",
            ScreenEdge::Left => "Left",
            ScreenEdge::TopLeft => "TopLeft",
        }
    }
}

/// What an edge does (an `[ElectricBorders]` entry).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeAction {
    pub edge: ScreenEdge,
    pub action: Action,
}

/// How the session starts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    /// `XDG_CURRENT_DESKTOP`, most specific first. Keeping `KDE` in the list
    /// lets Qt and KDE applications keep their Plasma look and file dialogs.
    pub desktop_names: Vec<String>,
    /// Run the XDG autostart entries (`~/.config/autostart`, `/etc/xdg/autostart`).
    pub autostart: bool,
    /// Autostart entries (desktop file ids, e.g. `org.kde.plasmashell.desktop`)
    /// never run in Caelum, because a Caelum component replaces them or one
    /// of its units runs them when they are needed.
    /// Plasma's session restore is listed only so it never runs twice:
    /// caelum-session starts it last, after the others, whatever this says
    /// (`ksmserverrc [General] loginMode=emptySession` turns it off, as in
    /// Plasma).
    pub autostart_skip: Vec<String>,
    /// How often the file indexer (Baloo) reads the contents of changed
    /// files, in minutes. Names, new and deleted files are always current.
    /// While memory is short the contents wait, for two hours at most.
    /// 0 is Plasma's way: contents too, within a minute of each change,
    /// which on a machine that builds all day rewrites the index all day.
    pub index_contents_minutes: u32,
    /// Extra environment variables for the whole session.
    pub environment: BTreeMap<String, String>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            desktop_names: vec!["Caelum".into(), "KDE".into()],
            autostart: true,
            autostart_skip: [
                "org.kde.plasmashell.desktop",
                "org.kde.plasma-fallback-session-restore.desktop",
                "polkit-kde-authentication-agent-1.desktop",
                "powerdevil.desktop",
                "xfce4-notifyd.desktop",
                "xfce-polkit.desktop",
                "lxqt-policykit-agent.desktop",
                "xfce4-power-manager.desktop",
                "xfce4-screensaver.desktop",
                "xfsettingsd.desktop",
                "xfce4-clipman-plugin-autostart.desktop",
                "nm-applet.desktop",
                "localsearch-3.desktop",
                "spice-vdagent.desktop",
                "gmenudbusmenuproxy.desktop",
                // Mirrors Wayland windows into X11 for X11-only screen
                // sharing; it idles as a black 640x360 window, and Wayland
                // apps share through Caelum's own portal.
                "org.kde.xwaylandvideobridge.desktop",
                // caelum-reminders.service and caelum-blueman.service.
                "org.kde.kalendarac.desktop",
                "blueman.desktop",
            ]
            .map(String::from)
            .to_vec(),
            index_contents_minutes: 30,
            environment: BTreeMap::new(),
        }
    }
}

/// Colours, fonts and icons shared by every component.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    /// Highlights: the focused window's accents, checked items, progress.
    pub accent: Color,
    /// Selected items' background.
    pub selection: Color,
    /// Text on `selection`.
    pub selection_text: Color,
    /// Window and popup background.
    pub window: Color,
    /// Lists, text fields and other content areas.
    pub view: Color,
    /// Buttons' background.
    pub button: Color,
    /// Normal text.
    pub text: Color,
    /// Secondary and disabled text.
    pub text_inactive: Color,
    pub positive: Color,
    pub neutral: Color,
    pub negative: Color,
    /// Server-side title bars (imported as KWin's default decoration
    /// palette reads `kdeglobals`: the Header colour set, else `[WM]`).
    pub titlebar_active: Color,
    pub titlebar_inactive: Color,
    pub titlebar_text_active: Color,
    pub titlebar_text_inactive: Color,
    /// UI font family and size in points.
    pub font: String,
    pub font_size: f32,
    pub monospace_font: String,
    /// Freedesktop icon theme, e.g. `breeze-dark`.
    pub icon_theme: String,
    /// XCursor theme and size.
    pub cursor_theme: String,
    pub cursor_size: u32,
    /// Corner radius for popups and menus, in logical pixels.
    pub corner_radius: f32,
    /// Links and visited links (the Window colour set's; KWin's output
    /// locator colours its badges with them).
    pub link: Color,
    pub visited_link: Color,
}

impl Default for Theme {
    /// Breeze Dark.
    fn default() -> Self {
        Theme {
            accent: Color::rgb(61, 174, 233),
            selection: Color::rgb(61, 174, 233),
            selection_text: Color::rgb(252, 252, 252),
            window: Color::rgb(32, 35, 38),
            view: Color::rgb(20, 22, 24),
            button: Color::rgb(41, 44, 48),
            text: Color::rgb(252, 252, 252),
            text_inactive: Color::rgb(161, 169, 177),
            positive: Color::rgb(39, 174, 96),
            neutral: Color::rgb(246, 116, 0),
            negative: Color::rgb(218, 68, 83),
            titlebar_active: Color::rgb(41, 44, 48),
            titlebar_inactive: Color::rgb(32, 35, 38),
            titlebar_text_active: Color::rgb(252, 252, 252),
            titlebar_text_inactive: Color::rgb(252, 252, 252),
            font: "Noto Sans".into(),
            font_size: 10.0,
            monospace_font: "Hack".into(),
            icon_theme: "breeze-dark".into(),
            cursor_theme: "breeze_cursors".into(),
            cursor_size: 24,
            corner_radius: 8.0,
            link: Color::rgb(29, 153, 243),
            visited_link: Color::rgb(155, 89, 182),
        }
    }
}

/// Keyboard and pointer settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Input {
    pub keyboard: Keyboard,
    pub pointer: Pointer,
    pub touchpad: Touchpad,
    /// Input from outside the hardware (remote control, X11 automation).
    pub remote: RemoteControl,
    /// What X11 clients see of the input other windows get.
    pub xwayland: XwaylandInput,
}

/// Which keys X11 clients see while another window has the keyboard
/// (KWin's `[Xwayland] XwaylandEavesdrops`): the global hotkeys of X11
/// programs (push-to-talk, Wine's `RegisterHotKey`, automation tools)
/// listen for them with X grabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eavesdrops {
    None,
    /// Keys that type no character: modifiers, function, navigation and
    /// media keys (KWin's `Modifiers`).
    NonCharacterKeys,
    /// Those, and any key pressed with Ctrl, Alt or Meta (KWin's
    /// `Combinations`, its default).
    #[default]
    Combinations,
    /// Every key.
    All,
}

/// KWin's `[Xwayland]` eavesdropping settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct XwaylandInput {
    pub eavesdrops: Eavesdrops,
    /// Mouse buttons other than left, right and middle too (KWin's
    /// `XwaylandEavesdropsMouse`), with any eavesdropping but none.
    pub eavesdrops_mouse: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyboard {
    /// XKB rules, as in `xkb_rule_names`. Empty strings mean the XKB default.
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: String,
    pub repeat_delay_ms: u32,
    pub repeat_rate_hz: u32,
    pub numlock_on_start: bool,
}

impl Default for Keyboard {
    fn default() -> Self {
        Keyboard {
            model: String::new(),
            layout: "us".into(),
            variant: String::new(),
            options: String::new(),
            repeat_delay_ms: 600,
            repeat_rate_hz: 25,
            numlock_on_start: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccelProfile {
    #[default]
    Adaptive,
    Flat,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pointer {
    /// libinput acceleration speed, -1.0 to 1.0.
    pub accel_speed: f64,
    pub accel_profile: AccelProfile,
    pub natural_scroll: bool,
    pub left_handed: bool,
    pub middle_button_emulation: bool,
    // Added for System Settings (the Mouse page through caelum-kwin). Unset:
    // libinput's default for the device (KWin's scroll factor: 1).
    /// Wheel scroll distance multiplier (KWin's `scrollFactor`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_factor: Option<f64>,
    /// Scroll by moving the mouse with a button held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_on_button_down: Option<bool>,
    /// The scroll button toggles scrolling instead of being held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_button_lock: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Touchpad {
    pub tap_to_click: bool,
    pub natural_scroll: bool,
    pub disable_while_typing: bool,
    pub accel_speed: f64,
    // Added for System Settings (the Touchpad page through caelum-kwin).
    // Unset: libinput's default for the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accel_profile: Option<AccelProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_handed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub middle_button_emulation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap_and_drag: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap_drag_lock: Option<bool>,
    /// Two-finger tap is the middle button, three-finger the right one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lmr_tap_button_map: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_method: Option<ScrollMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub click_method: Option<ClickMethod>,
    /// Off while an external mouse is plugged in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_on_external_mouse: Option<bool>,
    /// Finger scroll distance multiplier (KWin's `scrollFactor`; 1 unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_factor: Option<f64>,
}

impl Default for Touchpad {
    fn default() -> Self {
        Touchpad {
            tap_to_click: true,
            natural_scroll: true,
            disable_while_typing: true,
            accel_speed: 0.0,
            accel_profile: None,
            left_handed: None,
            middle_button_emulation: None,
            tap_and_drag: None,
            tap_drag_lock: None,
            lmr_tap_button_map: None,
            scroll_method: None,
            click_method: None,
            disable_on_external_mouse: None,
            scroll_factor: None,
        }
    }
}

/// libinput's scroll methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollMethod {
    NoScroll,
    TwoFinger,
    Edge,
    OnButtonDown,
}

/// libinput's click methods for clickpads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickMethod {
    ButtonAreas,
    Clickfinger,
}

/// Which programs may emulate input without asking: KWin's
/// `[Xwayland] XwaylandEisNoPrompt` and `XwaylandEisNoPromptApps` in kwinrc.
/// Others get a prompt whose "always allow" adds them to the list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteControl {
    /// Every X11 client may emulate input (XTEST) without a prompt.
    pub xwayland_no_prompt: bool,
    /// X11 clients, by command name (`xdotool`, `python3`), that may
    /// emulate input without a prompt.
    pub xwayland_no_prompt_apps: Vec<String>,
}

/// Window management.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Windows {
    /// Focus follows the pointer instead of clicks.
    pub focus_follows_mouse: bool,
    /// Virtual desktop names; the count is the number of desktops.
    pub desktops: Vec<String>,
    pub desktop_rows: u32,
    /// Dragging a window to a screen edge tiles it (halves and quarters).
    pub quick_tile: bool,
    /// Distance in logical pixels at which a moved window snaps to edges.
    pub snap_distance: u32,
    /// The custom tile layout: column widths as fractions of the work area,
    /// summing to 1. Hold Shift while dragging a window to drop it into a tile.
    pub tile_layout: Vec<f64>,
    /// Gap around tiles, in logical pixels.
    pub tile_padding: u32,
    pub decorations: Decorations,
    #[serde(rename = "rule")]
    pub rules: Vec<WindowRule>,
    /// A fullscreen window that asks for it (tearing-control, or an X11
    /// game presenting async) may tear: frames flip at once instead of
    /// waiting for vblank. KWin's "Allow tearing in fullscreen".
    pub allow_tearing: bool,
    /// The custom tile layout as a tree (KWin's tile editor: columns split
    /// into rows and so on). When set it replaces `tile_layout`; the tile
    /// editor (Meta+T) writes it, and writes a plain column layout back as
    /// `tile_layout` instead.
    pub tiles: Option<TileNode>,
    /// The activities, in order (Plasma's activities: each window belongs
    /// to some of them and shows only while one of those is current). An
    /// empty list means one activity, "Default".
    #[serde(rename = "activity")]
    pub activities: Vec<ActivityConfig>,
    /// The Alt+Tab switcher (Plasma's `kwinrc` `[TabBox]`).
    pub switcher: Switcher,
    /// Every window animation's duration is multiplied by this (Plasma's
    /// `[KDE] AnimationDurationFactor`, the "Animation speed" slider); 0
    /// turns animations off.
    pub animation_factor: f64,
    // Added for tile layouts per desktop and output.
    /// Tile layouts of one virtual desktop on one output
    /// (`[[windows.tile_set]]`), as KWin keeps one per pair (`kwinrc`
    /// `[Tiling][<desktop>][<output>]`). A pair without one uses `tiles`,
    /// else `tile_layout`. The tile editor (Meta+T) writes the pair it
    /// edits here.
    #[serde(rename = "tile_set")]
    pub tile_sets: Vec<TileSet>,
}

impl Default for Windows {
    fn default() -> Self {
        Windows {
            focus_follows_mouse: false,
            desktops: vec!["Desktop 1".into()],
            desktop_rows: 1,
            quick_tile: true,
            snap_distance: 10,
            tile_layout: vec![0.25, 0.5, 0.25],
            tile_padding: 4,
            decorations: Decorations::default(),
            rules: Vec::new(),
            allow_tearing: true,
            tiles: None,
            activities: Vec::new(),
            switcher: Switcher::default(),
            animation_factor: 1.0,
            tile_sets: Vec::new(),
        }
    }
}

/// The Alt+Tab switcher, after KWin's TabBox (`kwinrc` `[TabBox]`; the
/// defaults are KWin 6.8's, from `kwin.kcfg` and `tabboxconfig.h`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Switcher {
    /// `LayoutName`. Caelum draws `thumbnail_grid`; for any other name it
    /// falls back to it, as KWin does for a layout it cannot load.
    pub layout: String,
    /// `DelayTime`: milliseconds before the switcher appears (0: at once).
    pub delay_ms: u32,
    /// `ShowTabBox`: draw the switcher (the selection still moves and,
    /// with `highlight_windows`, still shows).
    pub show: bool,
    /// `HighlightWindows`: while it is shown, the selected window is shown
    /// in place and the other windows fade out.
    pub highlight_windows: bool,
    /// `ShowOutline`. KWin 6.8 reads nothing from it; kept so the setting
    /// survives an import.
    pub show_outline: bool,
    /// `DesktopMode`.
    pub desktops: SwitcherFilter,
    /// `MultiScreenMode`.
    pub screens: SwitcherFilter,
    /// `MinimizedMode`.
    pub minimized: SwitcherMinimized,
    /// `ApplicationsMode`.
    pub applications: SwitcherApplications,
    /// `OrderMinimizedMode`: minimized windows after the others.
    pub minimized_last: bool,
    /// `SwitchingMode`: stacking order instead of the focus chain.
    pub stacking_order: bool,
    /// `ShowDesktopMode`: a "desktop" entry at the end (not drawn by
    /// Caelum yet; kept so the setting survives an import).
    pub show_desktop: bool,
}

impl Default for Switcher {
    fn default() -> Self {
        Switcher {
            layout: "thumbnail_grid".into(),
            delay_ms: 90,
            show: true,
            highlight_windows: true,
            show_outline: true,
            desktops: SwitcherFilter::Current,
            screens: SwitcherFilter::All,
            minimized: SwitcherMinimized::Include,
            applications: SwitcherApplications::All,
            minimized_last: false,
            stacking_order: false,
            show_desktop: false,
        }
    }
}

impl Windows {
    /// The custom tile layout in effect: `tiles`, else `tile_layout` as columns.
    pub fn tile_tree(&self) -> TileNode {
        self.tiles.clone().unwrap_or_else(|| TileNode::columns(&self.tile_layout))
    }

    /// The custom tile layout and padding of virtual desktop `desktop` on
    /// the output named `output`: its own (`tile_sets`), else
    /// [`Windows::tile_tree`] and `tile_padding`.
    pub fn tile_set_on(&self, desktop: u32, output: &str) -> (TileNode, u32) {
        match self.tile_sets.iter().find(|s| s.desktop == desktop && s.output == output) {
            Some(s) => (s.tiles.clone(), s.padding.unwrap_or(self.tile_padding)),
            None => (self.tile_tree(), self.tile_padding),
        }
    }

    /// The activities in effect: the configured ones, or the one "Default".
    pub fn activity_list(&self) -> Vec<ActivityConfig> {
        if self.activities.is_empty() {
            vec![ActivityConfig::default()]
        } else {
            self.activities.clone()
        }
    }
}

/// Which windows of the desktops or screens the switcher lists, by where
/// they are relative to the current one (KWin: 0 all, 1 only current,
/// 2 exclude current; `MultiScreenMode` numbers them 0, 1, 2 the same way).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitcherFilter {
    #[default]
    All,
    Current,
    Others,
}

/// `MinimizedMode`: 0 include, 1 exclude, 2 only minimized windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitcherMinimized {
    #[default]
    Include,
    Exclude,
    Only,
}

/// `ApplicationsMode`: 0 every window, 1 one window per application,
/// 2 the active application's windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitcherApplications {
    #[default]
    All,
    OnePerApplication,
    CurrentApplication,
}

/// How a tile's children are laid out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileDirection {
    /// Side by side: columns.
    #[default]
    Horizontal,
    /// Stacked: rows.
    Vertical,
    /// Free rectangles that may overlap (KWin's floating tiles).
    Floating,
}

/// A tile of the custom layout. A tile without children is one a window
/// can be dropped into (Shift+drag); one with children is split.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TileNode {
    /// Its share of the parent along the parent's direction (a column's
    /// width, a row's height). Shares are normalized, so they need not sum
    /// to 1; the last child always reaches the parent's far edge.
    pub size: f64,
    /// For a child of a floating layout: x, y, width and height as
    /// fractions of the parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rect: Option<[f64; 4]>,
    pub direction: TileDirection,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<TileNode>,
}

impl Default for TileNode {
    fn default() -> Self {
        TileNode { size: 1.0, rect: None, direction: TileDirection::Horizontal, children: Vec::new() }
    }
}

impl TileNode {
    /// A leaf with this share of its parent.
    pub fn leaf(size: f64) -> TileNode {
        TileNode { size, ..TileNode::default() }
    }

    /// Side-by-side columns with these widths (`tile_layout`).
    pub fn columns(widths: &[f64]) -> TileNode {
        TileNode { children: widths.iter().map(|&w| TileNode::leaf(w)).collect(), ..TileNode::default() }
    }

    /// The column widths, if this is a plain row of columns (what
    /// `tile_layout` can hold).
    pub fn as_columns(&self) -> Option<Vec<f64>> {
        let plain = self.direction == TileDirection::Horizontal && self.children.iter().all(|c| c.children.is_empty() && c.rect.is_none());
        plain.then(|| self.children.iter().map(|c| c.size).collect())
    }

    /// The leaves (tiles a window can be in), depth first.
    pub fn leaf_count(&self) -> usize {
        if self.children.is_empty() { 1 } else { self.children.iter().map(TileNode::leaf_count).sum() }
    }
}

/// The tile layout of one virtual desktop on one output (`[[windows.tile_set]]`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TileSet {
    /// The virtual desktop, counted from 0.
    pub desktop: u32,
    /// The output's connector name (`DP-3`).
    pub output: String,
    pub tiles: TileNode,
    /// The gap around tiles; `tile_padding` when unset.
    pub padding: Option<u32>,
}

/// One activity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityConfig {
    /// Stable id (Plasma uses a UUID).
    pub id: String,
    pub name: String,
    /// Freedesktop icon name.
    pub icon: String,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        ActivityConfig { id: "default".into(), name: "Default".into(), icon: "activities".into() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleButton {
    /// The window menu, shown as the application's icon.
    Menu,
    OnAllDesktops,
    KeepAbove,
    Minimize,
    Maximize,
    Close,
    /// Keep below others (KWin's `B`).
    KeepBelow,
    /// Hide from screenshots and screen recordings (KWin's `E`): shown on a
    /// window hidden from them, or on every window with
    /// `always_show_exclude_from_capture`.
    ExcludeFromCapture,
}

/// Server-side window decorations, drawn by the compositor in the Breeze style.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Decorations {
    pub buttons_left: Vec<TitleButton>,
    pub buttons_right: Vec<TitleButton>,
    /// Title bar height in logical pixels. Unset: Breeze's for the theme
    /// font, as KWin draws it (28 for Noto Sans 10; the compositor works it
    /// out from the font, `breeze_metrics` in caelum-comp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titlebar_height: Option<u32>,
    /// Invisible area outside the frame that still resizes the window.
    /// Unset: Breeze's for the theme font (its `largeSpacing`: 10 for Noto
    /// Sans 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_border: Option<u32>,
    /// Prefer server-side decorations when a client offers both.
    pub prefer_server_side: bool,
    /// Show the `exclude_from_capture` button on every window, not only on
    /// those hidden from screenshots (KWin's `AlwaysShowExcludeFromCapture`).
    pub always_show_exclude_from_capture: bool,
}

impl Default for Decorations {
    fn default() -> Self {
        Decorations {
            buttons_left: vec![TitleButton::Menu],
            buttons_right: vec![TitleButton::Minimize, TitleButton::Maximize, TitleButton::Close],
            titlebar_height: None,
            resize_border: None,
            prefer_server_side: true,
            always_show_exclude_from_capture: false,
        }
    }
}

/// Window rules: the companion dock, and KWin's per-window rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowRule {
    /// While the `host` window is fullscreen and its title matches
    /// `host_title_suffix_regex`, the `guest` window is placed in the right-hand
    /// `reserved_width` pixels of the host's output, and returned to where it
    /// was when that ends (unless the user moved it meanwhile). Minimized,
    /// maximized or fullscreen guests are left alone; the host is never moved.
    CompanionDock {
        host_app_id: String,
        host_title_regex: String,
        guest_app_id: String,
        reserved_width: u32,
        min_output_width: u32,
        min_width: u32,
    },
    /// A KWin window rule (imported from `kwinrulesrc`): windows whose class,
    /// and title when given, match get the properties set here. For each
    /// property the first matching rule in the list that sets it decides, as
    /// in KWin, even when its mode does not apply at that moment (`dont_affect`,
    /// or `apply` after the window was mapped).
    Match {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        /// Matched against the app id (Wayland) or the `WM_CLASS` class (X11).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<TextMatch>,
        /// Match `class` against "instance class" (X11) or "executable app-id"
        /// (Wayland) instead: KWin's "match whole window class".
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        whole_class: bool,
        /// Matched against the title, whitespace collapsed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<TextMatch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_above: Option<RuleValue<bool>>,
        /// Client-area size `[width, height]`; only `force` and `dont_affect` act.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_size: Option<RuleValue<[u32; 2]>>,
        /// Client-area size `[width, height]`; only `force` and `dont_affect` act.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_size: Option<RuleValue<[u32; 2]>>,
        /// The stacking layer; only `force` and `dont_affect` act.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<RuleValue<StackLayer>>,
        /// Keep below others (KWin's `below`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_below: Option<RuleValue<bool>>,
        /// Who draws the title bar and frame (KWin's `decorationpolicy`, and
        /// its older `noborder`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decoration: Option<RuleValue<DecorationPolicy>>,
        /// Hidden from screenshots and screen recordings (KWin's
        /// `excludefromcapture`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exclude_from_capture: Option<RuleValue<bool>>,
        /// The window's own shortcut, which activates it (KWin's `shortcut`):
        /// keys in Caelum's syntax. A window keeps the one it has if listed,
        /// else takes the first that is free.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shortcut: Option<RuleValue<Vec<String>>>,
        /// Variable refresh while the window is active, in place of "while
        /// it is fullscreen" (KWin's `adaptivesync`); only `force` and
        /// `dont_affect` act.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adaptive_sync: Option<RuleValue<bool>>,
    },
}

/// A string a window rule matches against.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMatch {
    pub value: String,
    /// How `value` is compared. Exact and substring are case-sensitive; a
    /// regex matches anywhere unless anchored.
    #[serde(rename = "match", default)]
    pub kind: MatchKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    #[default]
    Exact,
    Substring,
    Regex,
}

/// A window rule's value for one property, and when it applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleValue<T> {
    pub mode: RuleMode,
    #[serde(default)]
    pub value: T,
}

/// When a window rule's value applies (KWin's rule types).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleMode {
    /// The window keeps its own value, and later rules are not consulted.
    DontAffect,
    /// Always this value; the user cannot change it.
    Force,
    /// This value when the window appears; the user may change it later.
    Apply,
}

/// Who draws a window's title bar and frame (KWin's `DecorationPolicy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecorationPolicy {
    /// Nobody: the client is told the compositor decorates it, and nothing
    /// is drawn (the window menu's "No Titlebar and Frame").
    None,
    /// The client chooses.
    #[default]
    ClientPreference,
    /// Always the compositor.
    Server,
    /// Only a shadow from the compositor (KWin's "Only shadow": Breeze's
    /// shadow and outline, all four corners rounded, no title bar; an X11
    /// window that wants decorations keeps its title bar).
    Shadow,
}

/// Stacking layers, bottom first (KWin's layers). A window is in `normal`,
/// `above` when kept above, or `fullscreen` while it is fullscreen and
/// active; panels are in `above`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackLayer {
    Desktop,
    Below,
    #[default]
    Normal,
    Above,
    Notification,
    /// The layer of the active fullscreen window.
    Fullscreen,
    Popup,
    CriticalNotification,
    Osd,
    Overlay,
}

/// What happens when the user is away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Idle {
    /// Lock the screen after this many idle minutes (`None`: never).
    pub lock_after_minutes: Option<u32>,
    /// Turn the screens off after this many idle minutes.
    pub screen_off_after_minutes: Option<u32>,
    /// Suspend after this many idle minutes.
    pub suspend_after_minutes: Option<u32>,
    /// Lock before the machine sleeps.
    pub lock_before_sleep: bool,
    /// For this many seconds after an idle lock, any input unlocks without
    /// the password (Plasma's `LockGrace`). Locks on request and before
    /// sleep get none.
    pub lock_grace_seconds: u32,
}

impl Default for Idle {
    fn default() -> Self {
        Idle { lock_after_minutes: None, screen_off_after_minutes: None, suspend_after_minutes: None, lock_before_sleep: true, lock_grace_seconds: 5 }
    }
}

/// The lock screen (Plasma's greeter: `kscreenlockerrc [Greeter]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lock {
    /// The picture behind the lock screen: an image file or a wallpaper
    /// package directory. `None` is Plasma's default, the look-and-feel
    /// package's wallpaper.
    pub wallpaper: Option<PathBuf>,
    pub fill: Fill,
    /// Keep the clock on screen while the password prompt is hidden.
    pub always_show_clock: bool,
    /// Hide that clock anyway (Plasma's "hide clock when idle").
    pub hide_clock_when_idle: bool,
    /// Media player controls under the password field.
    pub show_media_controls: bool,
    /// The Switch User button (Plasma's `start_new_session` action
    /// restriction in kdeglobals).
    pub allow_switch_user: bool,
}

impl Default for Lock {
    fn default() -> Self {
        Lock { wallpaper: None, fill: Fill::Cover, always_show_clock: true, hide_clock_when_idle: false, show_media_controls: true, allow_switch_user: true }
    }
}

/// The application launcher.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Launcher {
    /// Favourite applications, as desktop file ids.
    pub favorites: Vec<String>,
    /// Popup size in logical pixels.
    pub width: u32,
    pub height: u32,
}

impl Default for Launcher {
    fn default() -> Self {
        Launcher { favorites: Vec::new(), width: 647, height: 509 }
    }
}

/// The desktop behind the windows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Desktop {
    pub wallpaper: Wallpaper,
    pub icons: DesktopIcons,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fill {
    /// Scale to cover the output, cropping the overflow.
    #[default]
    Cover,
    /// Scale to fit inside the output, leaving bars.
    Contain,
    /// Stretch to the output's size.
    Stretch,
    /// Draw at the image's size, centred.
    Center,
    Tile,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Wallpaper {
    Color { color: Color },
    Image { path: PathBuf, fill: Fill },
    /// Frames from the Deskloop wallpaper service; `fallback` is shown until
    /// the first frame arrives and whenever Deskloop is not running.
    Deskloop { fallback: Option<PathBuf>, fill: Fill },
    /// A shader wallpaper drawn by `caelum-wallpaper` (its `AUTHORING.md`):
    /// `package` is a directory with a `wallpaper.toml` or the name of one
    /// installed under `~/.local/share/caelum/wallpapers/`. `fallback` (an
    /// image, else `color`) shows under it, until its first frame and
    /// whenever the engine is not running. `fps` and `scale` override the
    /// package's; `params` set its parameters.
    Shader {
        package: String,
        #[serde(default)]
        fallback: Option<PathBuf>,
        #[serde(default)]
        fill: Fill,
        #[serde(default = "shader_fallback_color")]
        color: Color,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fps: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<f64>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        params: BTreeMap<String, toml::Value>,
    },
}

fn shader_fallback_color() -> Color {
    Color::BLACK
}

impl Default for Wallpaper {
    fn default() -> Self {
        Wallpaper::Color { color: Color::BLACK }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopIcons {
    pub enabled: bool,
    /// The folder shown on the desktop (`~` is expanded).
    pub directory: PathBuf,
    /// Icon size in logical pixels.
    pub icon_size: u32,
    /// Saved grid cells, by file name: `[column, row]`.
    pub positions: BTreeMap<String, [u32; 2]>,
}

impl Default for DesktopIcons {
    fn default() -> Self {
        DesktopIcons { enabled: true, directory: PathBuf::from("~/Desktop"), icon_size: 48, positions: BTreeMap::new() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vrr {
    /// Variable refresh while the active window is fullscreen on the
    /// output, Wayland or X11, unless an `adaptive_sync` window rule says
    /// otherwise (KWin's "automatic").
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

/// A monitor, matched by connector name (`DP-3`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub name: String,
    pub enabled: bool,
    /// `WIDTHxHEIGHT@HZ`, e.g. `1920x1080@239.76`; `None` picks the preferred mode.
    pub mode: Option<String>,
    pub scale: f64,
    /// Top-left corner in the global layout, in logical pixels.
    pub position: Option<[i32; 2]>,
    pub transform: Transform,
    pub vrr: Vrr,
    /// Which colours the monitor is assumed to show (KWin's colour profile).
    pub color_profile: ColorProfile,
    /// Whether the shell may talk DDC/CI to the monitor (brightness keys);
    /// KWin's per-output `allowDdcCi`, on unless turned off.
    pub allow_ddc_ci: bool,
    // Added for System Settings.
    /// The output's place in the screen order (KWin's priority; 1 is the
    /// primary screen). Unset: after those that have one, in the order
    /// the outputs came.
    pub priority: Option<u32>,
    /// Brightness from 0 (dimmest, not dark) to 1, as the Display page
    /// sets it (KWin's `brightness`): through the monitor's own control
    /// when a brightness device has the output (the shell's DDC/CI),
    /// else by dimming in the colour pipeline.
    pub brightness: f64,
    /// Modes added to those the monitor offers, as X modelines (`cvt`'s
    /// output; see [`cvt`]). KWin's `customModes`.
    pub custom_modes: Vec<String>,
    /// The output this one mirrors (connector name): it leaves the layout
    /// and shows that one's picture, scaled to fit. KWin's
    /// `replicationSource`.
    pub mirror: Option<String>,
    /// How much of the picture the monitor (a TV) cuts off, in percent:
    /// the picture is drawn that much smaller, centred, black around it.
    /// KWin's `overscan`.
    pub overscan: u32,
    /// The RGB range sent: limited (16 to 235) for TVs that expect it.
    /// KWin's `rgbRange`.
    pub rgb_range: RgbRange,
    /// The ICC profile used when `color_profile` is `icc` (KWin's
    /// `iccProfilePath`).
    pub icc_profile: Option<String>,
}

/// An output's RGB range (KWin's `RgbRange`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RgbRange {
    /// The display's own choice; Caelum sends full range.
    #[default]
    Automatic,
    Full,
    /// Code values 16 to 235 (of 255).
    Limited,
}

impl Default for OutputConfig {
    fn default() -> Self {
        OutputConfig { name: String::new(), enabled: true, mode: None, scale: 1.0, position: None, transform: Transform::Normal, vrr: Vrr::Auto, color_profile: ColorProfile::Srgb, allow_ddc_ci: true, priority: None, brightness: 1.0, custom_modes: Vec::new(), mirror: None, overscan: 0, rgb_range: RgbRange::Automatic, icc_profile: None }
    }
}

/// An output's colour profile (KWin's `colorProfileSource`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorProfile {
    /// The monitor shows sRGB: colours are sent as they are.
    #[default]
    Srgb,
    /// The primaries in the monitor's EDID: sRGB content is converted to them.
    Edid,
    /// A matrix-shaper ICC profile (`icc_profile`): its primaries and tone
    /// curves.
    Icc,
}

impl OutputConfig {
    /// The mode as `(width, height, refresh in millihertz)`; refresh is
    /// `None` when the mode string gives no rate.
    pub fn parsed_mode(&self) -> Option<(u32, u32, Option<u32>)> {
        let m = self.mode.as_deref()?;
        let (size, hz) = match m.split_once('@') {
            Some((s, hz)) => (s, Some(hz)),
            None => (m, None),
        };
        let (w, h) = size.split_once('x')?;
        let mhz = match hz {
            Some(hz) => Some((hz.trim().parse::<f64>().ok()? * 1000.0).round() as u32),
            None => None,
        };
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?, mhz))
    }

    /// The custom modes that read as modelines.
    pub fn custom_timings(&self) -> Vec<cvt::Timings> {
        self.custom_modes.iter().filter_map(|m| cvt::Timings::parse(m)).collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    Top,
    #[default]
    Bottom,
    Left,
    Right,
}

/// A panel along one screen edge, holding widgets in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Panel {
    /// Connector name; `None` means the first output.
    pub output: Option<String>,
    pub edge: Edge,
    /// Height (or width, for side panels) in logical pixels.
    pub thickness: u32,
    pub floating: bool,
    pub background: Color,
    #[serde(rename = "widget")]
    pub widgets: Vec<WidgetConfig>,
}

impl Default for Panel {
    fn default() -> Self {
        Panel { output: None, edge: Edge::Bottom, thickness: 44, floating: false, background: Color::rgb(32, 35, 38), widgets: Vec::new() }
    }
}

/// One widget: its `kind` and its own options, which the widget parses.
///
/// Kinds: `launcher`, `window_list`, `system_monitor`, `spacer`, `pager`,
/// `separator`, `activity_pager`, `thermal_monitor`, `catwalk`,
/// `system_tray`, `clock`, `show_desktop`, `weather`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetConfig {
    pub kind: String,
    #[serde(flatten)]
    pub options: toml::Table,
}

impl WidgetConfig {
    pub fn new(kind: &str) -> WidgetConfig {
        WidgetConfig { kind: kind.to_owned(), options: toml::Table::new() }
    }

    /// Sets an option; values that do not convert to TOML are skipped.
    pub fn with(mut self, key: &str, value: impl Serialize) -> WidgetConfig {
        if let Ok(v) = toml::Value::try_from(value) {
            self.options.insert(key.to_owned(), v);
        }
        self
    }

    /// The options as the widget's own config type, with that type's defaults
    /// for anything missing.
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Result<T, toml::de::Error> {
        toml::Value::Table(self.options.clone()).try_into()
    }
}

/// A global key binding. `keys` are alternatives; each is modifiers joined by
/// `+` (`Super`, `Ctrl`, `Alt`, `Shift`) and an XKB keysym name, e.g.
/// `Super+Alt+t`, `XF86AudioRaiseVolume`. A lone `Super` fires when the key
/// is tapped and released without another key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "ShortcutEntry")]
pub struct Shortcut {
    pub keys: Vec<String>,
    #[serde(flatten)]
    pub action: Action,
    /// The Plasma shortcut it was imported from, `component/action`
    /// (`kwin/Window Close`): System Settings shows and edits the entry as
    /// that shortcut while its action is still the one imported. For a
    /// desktop file's shortcut (`org.kde.konsole.desktop/_launch`), the
    /// entry overrides the file: `keys = []` turns it off, while removing
    /// the entry gives it back its Plasma keys (kglobalacceld's defaults).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kde: Option<String>,
}

/// A `[[shortcut]]` entry as written.
#[derive(Deserialize)]
struct ShortcutEntry {
    keys: Vec<String>,
    #[serde(flatten)]
    action: Action,
    #[serde(default)]
    kde: Option<String>,
}

impl From<ShortcutEntry> for Shortcut {
    fn from(e: ShortcutEntry) -> Shortcut {
        // Imports before Caelum had the desktop grid gave KWin's "Grid
        // View" the overview; the entry still names where it came from.
        let action = match (&e.action, e.kde.as_deref()) {
            (Action::Overview, Some("kwin/Grid View")) => Action::Grid,
            _ => e.action,
        };
        Shortcut {
            keys: e.keys,
            action,
            kde: e.kde,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoomStep {
    In,
    Out,
    Reset,
}

/// What a shortcut does. The compositor runs window and session actions
/// itself and forwards the rest (launcher, media, volume) to the shell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    // Windows.
    CloseWindow,
    KillWindow,
    ToggleMaximize,
    Minimize,
    Restore,
    ToggleFullscreen,
    WindowMenu,
    QuickTile { edge: Direction },
    FocusDirection { direction: Direction },
    WalkWindows { reverse: bool, same_app: bool },
    ActivateUrgent,
    /// Focus (and unminimize) the first window whose app id matches.
    ActivateApp { app_id: String },
    WindowToOutput { next: bool },
    ShowDesktop,
    Overview,
    /// KWin's desktop grid (the overview's grid mode, "Grid View").
    Grid,
    // Virtual desktops.
    SwitchDesktop { index: u32 },
    SwitchDesktopRelative { direction: Direction },
    WindowToDesktopRelative { direction: Direction },
    // Pointer and zoom.
    MoveMouseToCenter,
    MoveMouseToFocus,
    Zoom { step: ZoomStep },
    // Keyboard layouts.
    KeyboardLayoutNext,
    KeyboardLayoutLast,
    // Shell.
    ToggleLauncher,
    ClipboardMenu,
    Screenshot { region: ScreenshotRegion },
    // Audio and media (handled by the shell, which shows the OSD).
    VolumeUp { step: u32 },
    VolumeDown { step: u32 },
    MuteToggle,
    MicVolumeUp,
    MicVolumeDown,
    MicMuteToggle,
    MediaPlayPause,
    MediaPause,
    MediaStop,
    MediaNext,
    MediaPrevious,
    MediaSeek { seconds: i32 },
    BrightnessUp { step: u32 },
    BrightnessDown { step: u32 },
    // Session.
    Lock,
    LogoutPrompt,
    Suspend,
    Hibernate,
    PowerOff,
    ReloadConfig,
    // Programs.
    /// Launch a desktop file by id, e.g. `org.kde.dolphin.desktop`.
    Launch { desktop_id: String },
    /// Run a command directly (argv, no shell).
    Spawn { command: Vec<String> },
    // Added for window management (window menu, logout prompt).
    /// Keep the active window above others (toggle).
    ToggleKeepAbove,
    /// Show the active window on all desktops (toggle).
    ToggleOnAllDesktops,
    /// Move the active window to desktop `index` (the view stays).
    WindowToDesktop {
        #[serde(default)]
        index: u32,
    },
    /// Move the active window with the pointer, without a held button
    /// (the window menu's "Move"): a click ends it.
    InteractiveMove,
    /// Resize the active window with the pointer (the window menu's "Resize").
    InteractiveResize,
    Reboot,
    // Added for the unmapped Plasma shortcuts.
    /// Open or close the tile editor (KWin's Meta+T).
    EditTiles,
    /// End whatever captures input: the focused surface's shortcut
    /// inhibitor and pointer lock (KWin's "Disable Active Input Capture").
    /// Runs even while shortcuts are inhibited.
    ReleaseInputCapture,
    KeyboardBrightnessUp,
    KeyboardBrightnessDown,
    KeyboardBacklightToggle,
    /// Next power profile (power-profiles-daemon), with an OSD.
    CyclePowerProfile,
    /// Activate entry `index` (from 0) of the panel's window list or task
    /// manager (Plasma's Meta+1…9).
    ActivateTaskEntry {
        #[serde(default)]
        index: u32,
    },
    /// Give the panel keyboard focus, or take it back (Meta+Alt+P).
    CyclePanelFocus,
    /// Show or hide the activities side panel (Meta+Q).
    ToggleActivityManager,
    /// Switch to the next (or previous) activity in last-used order; the
    /// side panel shows while the shortcut's modifier is held (Meta+A).
    WalkActivities {
        #[serde(default)]
        reverse: bool,
    },
    // Added for the logout countdown: Plasma's single-choice leave prompts.
    /// Ask to log out: a prompt with only "Log Out Now" and Cancel that
    /// logs out after 30 seconds (Plasma's "LogOut").
    LogoutConfirm,
    /// Ask to restart the same way (Plasma's "Reboot").
    RebootConfirm,
    /// Ask to shut down the same way (Plasma's "Shut Down").
    PowerOffConfirm,
    /// End the session at once (Plasma's "Log Out Without Confirmation").
    Logout,
    // Added for partial maximize.
    /// Maximize the active window vertically only, or undo it (KWin's
    /// "Window Maximize Vertical").
    MaximizeVertical,
    /// Maximize the active window horizontally only, or undo it (KWin's
    /// "Window Maximize Horizontal").
    MaximizeHorizontal,
    // Added for desktop files' global shortcuts.
    /// Open the launcher searching the clipboard's text (KRunner's "Run
    /// command on clipboard contents", Alt+Shift+F2).
    SearchClipboard,
    // Added for System Settings.
    /// Suspend or resume Night Light (KWin's "Toggle Night Color").
    ToggleNightLight,
    // Added for keep below.
    /// Keep the active window below others (toggle; KWin's "Window Below
    /// Other Windows").
    ToggleKeepBelow,
    /// Move the active window to output `index` of KWin's output order,
    /// from 0 (KWin's "Window to Screen N"; the window menu's "Move to
    /// Screen").
    WindowToScreen {
        #[serde(default)]
        index: u32,
    },
    /// Open the window-rules settings for the active window (the window
    /// menu's "Configure Special Window Settings…"; `whole_app`: "…
    /// Application Settings…").
    WindowRules {
        #[serde(default)]
        whole_app: bool,
    },
    // Added for KWin's window view.
    /// Present windows as the overview does, of `scope` (KWin's "Toggle
    /// Present Windows"): the same scope again closes it, another one
    /// switches to it.
    PresentWindows {
        #[serde(default)]
        scope: PresentScope,
    },
    // Added for the window menu's More Actions.
    /// Take away or give back the active window's title bar and frame
    /// (toggle; KWin's "Window No Border", the window menu's "No Titlebar
    /// and Frame").
    ToggleNoBorder,
    /// Hide the active window from screenshots and screen recordings, or
    /// show it in them again (toggle; KWin's "Window Exclude From
    /// Screenshots and Screen Recordings").
    ToggleExcludeFromCapture,
    /// Ask for the active window's own shortcut, which activates it
    /// (KWin's "Setup Window Shortcut", the window menu's "Set Window
    /// Shortcut…").
    SetupWindowShortcut,
}

/// The windows `Action::PresentWindows` lays out (KWin's window view
/// modes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentScope {
    /// The current desktop's: the overview ("Expose").
    #[default]
    Desktop,
    /// Every desktop's ("ExposeAll").
    AllDesktops,
    /// The active window's application's, on every desktop ("ExposeClass").
    App,
    /// The active window's application's on the current desktop
    /// ("ExposeClassCurrentDesktop").
    AppOnDesktop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotRegion {
    #[default]
    Screen,
    Window,
    Select,
}

/// Errors from loading or saving the config.
#[derive(Debug)]
pub enum Error {
    Io(PathBuf, io::Error),
    Parse(PathBuf, toml::de::Error),
    Serialize(toml::ser::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Parse(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Serialize(e) => write!(f, "serializing config: {e}"),
        }
    }
}

impl std::error::Error for Error {}

fn write_atomic(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.to_owned(), e))?;
    }
    // Several programs and threads save to it: each write has its own
    // temporary file.
    static WRITES: AtomicU32 = AtomicU32::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("toml.{}-{n}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| Error::Io(tmp.clone(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| Error::Io(path.to_owned(), e))
}

impl Config {
    /// Parses a config file's text.
    pub fn from_toml(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    /// The config as TOML text.
    pub fn to_toml(&self) -> Result<String, Error> {
        toml::to_string_pretty(self).map_err(Error::Serialize)
    }

    /// Reads `path`.
    pub fn load_from(path: &Path) -> Result<Config, Error> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::Io(path.to_owned(), e))?;
        Config::from_toml(&text).map_err(|e| Error::Parse(path.to_owned(), e))
    }

    /// Reads `~/.config/caelum/caelum.toml`. When it does not exist yet, it is
    /// created: imported from KDE Plasma's files if there are any, otherwise
    /// from `starter.toml`. A file that does not parse is left as it is, and
    /// the import stands in for it: a slip in it must not cost the login its
    /// desktop. Returns the config and any notes from the import.
    pub fn load_or_import() -> Result<(Config, Vec<String>), Error> {
        Config::load_or_import_from(&paths::config_file(), &plasma::Sources::from_env())
    }

    fn load_or_import_from(
        path: &Path,
        plasma: &plasma::Sources,
    ) -> Result<(Config, Vec<String>), Error> {
        let broken = if path.exists() {
            match Config::load_from(path) {
                Ok(c) => return Ok((c, Vec::new())),
                Err(e @ Error::Parse(..)) => Some(e),
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let plasma::Imported { config, mut notes } = plasma::import_or_starter(plasma);
        match broken {
            Some(e) => notes.push(format!("not used until it is mended: {e}")),
            None => config.save_to(path)?,
        }
        Ok((config, notes))
    }

    /// Writes `text`, an edited config file, to `path` atomically (a
    /// temporary file renamed over it). It must load as a config, or
    /// nothing is written: while the file has a mistake in it, the programs
    /// run on the import (`load_or_import`), and what they would save is
    /// made from that, not from the user's settings.
    pub fn write_text(path: &Path, text: &str) -> Result<(), Error> {
        Config::from_toml(text).map_err(|e| Error::Parse(path.to_owned(), e))?;
        write_atomic(path, text)
    }

    /// Writes the config to `path` atomically.
    pub fn save_to(&self, path: &Path) -> Result<(), Error> {
        write_atomic(path, &self.to_toml()?)
    }

    /// Settings for output `name`, if the config has any.
    pub fn output(&self, name: &str) -> Option<&OutputConfig> {
        self.outputs.iter().find(|o| o.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_grid_view_shortcut_runs_the_grid() {
        let text = "[[shortcut]]\nkeys = [\"Super+g\"]\naction = \"overview\"\nkde = \"kwin/Grid View\"\n\n\
                    [[shortcut]]\nkeys = [\"Super+w\"]\naction = \"overview\"\nkde = \"kwin/Overview\"\n";
        let c = Config::from_toml(text).unwrap();
        let actions: Vec<&Action> = c.shortcuts.iter().map(|s| &s.action).collect();
        assert_eq!(actions, [&Action::Grid, &Action::Overview]);
    }

    /// A login on a machine that never had Plasma.
    #[test]
    fn a_first_login_without_plasma_has_a_panel_and_keys() {
        let d = std::env::temp_dir().join(format!("caelum-first-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let none = plasma::Sources { home: d.clone(), config_home: d.clone(), data_home: d.clone() };
        let c = plasma::import_or_starter(&none).config;
        assert_eq!(c.panels.len(), 1);
        assert!(matches!(c.desktop.wallpaper, Wallpaper::Shader { .. }));
        let key = |k: &str| c.shortcuts.iter().find(|s| s.keys.iter().any(|x| x == k)).map(|s| &s.action);
        assert_eq!(key("Alt+F4"), Some(&Action::CloseWindow));
        assert!(matches!(key("Super"), Some(Action::ToggleLauncher)));
        assert_eq!(Config::from_toml(&c.to_toml().unwrap()).unwrap(), c);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn empty_file_is_default() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
    }

    /// The compositor and the shell ended on such a file: the next login
    /// had no desktop.
    #[test]
    fn a_file_that_does_not_parse_gives_the_import_and_stays_as_it_is() {
        let d = std::env::temp_dir().join(format!("caelum-broken-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("kwinrc"), "[Desktops]\nNumber=3\n").unwrap();
        let plasma = plasma::Sources {
            home: d.clone(),
            config_home: d.clone(),
            data_home: d.clone(),
        };
        let file = d.join("caelum.toml");
        for text in ["this is = = broken\n", "[input]\nkeyboard = 5\n"] {
            std::fs::write(&file, text).unwrap();
            let (config, notes) = Config::load_or_import_from(&file, &plasma).unwrap();
            assert_eq!(config, plasma::import_or_starter(&plasma).config);
            assert!(notes.iter().any(|n| n.contains("caelum.toml")), "{notes:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// While the import stands in for a file with a mistake in it, a
    /// changed setting must not be saved over the user's own.
    #[test]
    fn nothing_is_saved_into_a_file_that_does_not_load() {
        let d = std::env::temp_dir().join(format!("caelum-refuse-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let file = d.join("caelum.toml");
        // Valid TOML, wrong type: an edit elsewhere in it parses.
        let mine = "[input]\nkeyboard = 5\n\n[launcher]\nfavorites = [\"mine\"]\n";
        std::fs::write(&file, mine).unwrap();
        let edited = mine.replace("mine", "imported");
        let e = Config::write_text(&file, &edited).unwrap_err().to_string();
        assert!(e.contains("caelum.toml") && e.contains("keyboard"), "{e}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), mine);
        let good = edited.replace("keyboard = 5", "");
        Config::write_text(&file, &good).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), good);
        assert_eq!(
            std::fs::read_dir(&d).unwrap().count(),
            1,
            "temporary files left"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn shader_wallpaper() {
        let c = Config::from_toml(
            "[desktop.wallpaper]\nkind = \"shader\"\npackage = \"aurora\"\nfallback = \"~/sky.jpg\"\nfps = 24\n[desktop.wallpaper.params]\nspeed = 0.5\n",
        )
        .unwrap();
        let Wallpaper::Shader { package, fallback, fill, color, fps, scale, params } = &c.desktop.wallpaper else {
            panic!("{:?}", c.desktop.wallpaper)
        };
        assert_eq!(package, "aurora");
        assert_eq!(fallback.as_deref(), Some(Path::new("~/sky.jpg")));
        assert_eq!((*fill, *color, *fps, *scale), (Fill::Cover, Color::BLACK, Some(24.0), None));
        assert_eq!(params.get("speed"), Some(&toml::Value::Float(0.5)));
        assert_eq!(Config::from_toml(&c.to_toml().unwrap()).unwrap(), c);
        // The other kinds still read as before.
        let c = Config::from_toml("[desktop.wallpaper]\nkind = \"deskloop\"\nfill = \"cover\"\n").unwrap();
        assert_eq!(c.desktop.wallpaper, Wallpaper::Deskloop { fallback: None, fill: Fill::Cover });
    }

    #[test]
    fn round_trip() {
        let mut c = Config::default();
        c.outputs.push(OutputConfig { name: "DP-3".into(), mode: Some("1920x1080@239.76".into()), ..Default::default() });
        c.panels.push(Panel {
            widgets: vec![WidgetConfig::new("clock").with("show_seconds", false), WidgetConfig::new("spacer")],
            ..Default::default()
        });
        c.shortcuts.push(Shortcut { keys: vec!["Super+Alt+t".into()], action: Action::ActivateApp { app_id: "market-trading".into() }, kde: None });
        c.shortcuts.push(Shortcut { keys: vec!["Alt+F4".into()], action: Action::CloseWindow, kde: Some("kwin/Window Close".into()) });
        c.windows.rules.push(WindowRule::CompanionDock {
            host_app_id: "a".into(),
            host_title_regex: "x$".into(),
            guest_app_id: "b".into(),
            reserved_width: 440,
            min_output_width: 1440,
            min_width: 320,
        });
        c.windows.rules.push(WindowRule::Match {
            description: "companion".into(),
            class: Some(TextMatch { value: "market-trading".into(), kind: MatchKind::Exact }),
            whole_class: false,
            title: None,
            keep_above: Some(RuleValue { mode: RuleMode::Apply, value: true }),
            min_size: Some(RuleValue { mode: RuleMode::Force, value: [240, 300] }),
            max_size: None,
            layer: Some(RuleValue { mode: RuleMode::DontAffect, value: StackLayer::CriticalNotification }),
            keep_below: Some(RuleValue { mode: RuleMode::Force, value: false }),
            decoration: Some(RuleValue { mode: RuleMode::Force, value: DecorationPolicy::None }),
            exclude_from_capture: Some(RuleValue { mode: RuleMode::Apply, value: true }),
            shortcut: Some(RuleValue { mode: RuleMode::Force, value: vec!["Super+Ctrl+a".into(), "Super+Ctrl+b".into()] }),
            adaptive_sync: Some(RuleValue { mode: RuleMode::Force, value: false }),
        });
        c.windows.switcher.desktops = SwitcherFilter::All;
        c.windows.switcher.minimized = SwitcherMinimized::Only;
        let text = c.to_toml().unwrap();
        assert_eq!(Config::from_toml(&text).unwrap(), c, "{text}");
    }

    #[test]
    fn modes() {
        let o = |m: &str| OutputConfig { mode: Some(m.into()), ..Default::default() }.parsed_mode();
        assert_eq!(o("1920x1080@239.76"), Some((1920, 1080, Some(239_760))));
        assert_eq!(o("2560x1440"), Some((2560, 1440, None)));
        assert_eq!(o("garbage"), None);
    }

    #[test]
    fn widget_options_parse() {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Clock {
            show_seconds: bool,
            format: String,
        }
        let w = WidgetConfig::new("clock").with("show_seconds", true);
        let c: Clock = w.parse().unwrap();
        assert!(c.show_seconds);
        assert_eq!(c.format, "");
    }
}
