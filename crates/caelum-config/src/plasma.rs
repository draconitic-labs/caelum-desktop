//! Imports an existing KDE Plasma setup into a Caelum [`Config`], so Caelum
//! starts with the same panel, widgets, colours, shortcuts, monitors and
//! desktop as Plasma.
//!
//! Read: `kdeglobals`, `kcminputrc`, `kxkbrc`, `kwinrc`, `kwinrulesrc` (in
//! [`crate::kwinrules`]), `kglobalshortcutsrc`, `kscreenlockerrc`,
//! `powerdevilrc`, `plasmashellrc`,
//! `plasma-org.kde.plasma.desktop-appletsrc`, `kactivitymanagerd-statsrc`,
//! `kactivitymanagerdrc` (each over its `kdedefaults` copy) and `kwinoutputconfig.json`. Nothing
//! is written to Plasma's files.
//!
//! Widget options written here are the contract with the shell's widgets:
//!
//! | kind | options |
//! |---|---|
//! | `launcher` | `icon` |
//! | `system_monitor` | `face` (`bar`, `pie`, `line`), `title`, `sensors`, `total_sensors`, `low_priority_sensors`, `colors` (sensor id → colour) |
//! | `spacer` | `expand` |
//! | `thermal_monitor` | `sensors`: list of `{ name, sensor }` |
//! | `system_tray` | `items` (kinds), `hidden`, `shown` (kinds or StatusNotifierItem ids), `volume` `{ step, raise_maximum, audio_feedback }` (from `plasmaparc`), `devices` `{ popup_on_new_device }` |
//! | `weather` | `location` `{ name, latitude, longitude, altitude, timezone, country }` |
//!
//! Every widget also gets `plasma_plugin` and, when Plasma stored any,
//! `plasma_config`: the applet's own `[Configuration]` keys, flattened to
//! `"Group/key" = "value"`, for options not mapped above.

use crate::kconfig::{Cascade, KConfig};
use crate::{
    ActivityConfig, Action, Color, ColorProfile, Config, Direction, Edge, Fill, OutputConfig, Panel, PresentScope, RgbRange, Shortcut,
    Switcher, SwitcherApplications, SwitcherFilter, SwitcherMinimized, TileDirection, TileNode, TileSet, TitleButton, Transform, Vrr, Wallpaper,
    WidgetConfig, WindowRule, ZoomStep,
};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the Plasma files are read from.
#[derive(Clone, Debug)]
pub struct Sources {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
}

impl Sources {
    pub fn from_env() -> Sources {
        Sources {
            home: std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default(),
            config_home: crate::paths::config_home(),
            data_home: crate::paths::data_home(),
        }
    }

    fn rc(&self, name: &str) -> Cascade {
        Cascade(vec![KConfig::open(&self.config_home.join(name)), KConfig::open(&self.config_home.join("kdedefaults").join(name))])
    }

    /// `data_home`, then `$XDG_DATA_DIRS` when `data_home` is the user's
    /// own (a test's tree stays closed).
    pub fn data_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![self.data_home.clone()];
        if self.data_home == crate::paths::data_home() {
            let sys = std::env::var("XDG_DATA_DIRS").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
            dirs.extend(sys.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
        }
        dirs
    }
}

/// A desktop file that declares global shortcuts (`X-KDE-Shortcuts`), as
/// kglobalacceld finds them: in `kglobalaccel/` under the data directories
/// (unless `NoDisplay`), then among the applications.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceShortcuts {
    /// kglobalacceld's component name: the file name.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// Default keys of `_launch` in KDE's notation; `None` when the file is
    /// not launched by a shortcut (`X-KDE-GlobalShortcutType=Service`).
    pub launch: Option<Vec<String>>,
    /// Its desktop actions: name, friendly name, default keys.
    pub actions: Vec<(String, String, Vec<String>)>,
}

/// Reads one desktop file's shortcuts, asked for by name; `None` if it is
/// `Hidden` (deleted). `NoDisplay` only keeps it out of [`kde_services`],
/// as in kglobalacceld: the commands System Settings makes shortcuts for
/// (`net.local.*.desktop`) have it.
pub fn service_shortcuts(path: &Path) -> Option<ServiceShortcuts> {
    read_service(path, &["Hidden"])
}

/// [`service_shortcuts`], `None` too if one of the keys `not` is true.
fn read_service(path: &Path, not: &[&str]) -> Option<ServiceShortcuts> {
    let kc = KConfig::open(path);
    let entry = ["Desktop Entry"];
    if kc.group(&entry).is_none() || not.iter().any(|k| kc.get(&entry, k) == Some("true")) {
        return None;
    }
    // KService reads the value as one string and splits it at commas.
    let keys = |g: &[&str]| -> Vec<String> {
        kc.get(g, "X-KDE-Shortcuts").map(|v| v.replace(',', "\t").split('\t').map(str::trim).filter(|k| !k.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
    };
    let kind = kc.get(&entry, "X-KDE-GlobalShortcutType").unwrap_or("");
    let actions = kc
        .get(&entry, "Actions")
        .unwrap_or("")
        .split(';')
        .filter(|a| !a.is_empty())
        .filter_map(|a| {
            let group = format!("Desktop Action {a}");
            let g = [group.as_str()];
            kc.group(&g)?;
            Some((a.to_owned(), kc.get(&g, "Name").unwrap_or(a).to_owned(), keys(&g)))
        })
        .collect();
    Some(ServiceShortcuts {
        id: path.file_name()?.to_string_lossy().into_owned(),
        name: kc.get(&entry, "Name").unwrap_or("").to_owned(),
        path: path.to_owned(),
        launch: (kind.is_empty() || kind == "Application").then(|| keys(&entry)),
        actions,
    })
}

/// Every desktop file with global shortcuts (kglobalacceld's `loadSettings`
/// and `detectAppsWithShortcuts`), the first of each name winning.
pub fn kde_services(src: &Sources) -> Vec<ServiceShortcuts> {
    let mut out: Vec<ServiceShortcuts> = Vec::new();
    let listed = |dir: PathBuf| -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "desktop")).collect();
        files.sort();
        files
    };
    let dirs = src.data_dirs();
    for path in dirs.iter().flat_map(|d| listed(d.join("kglobalaccel"))) {
        let Some(s) = read_service(&path, &["NoDisplay", "Hidden"]) else {
            continue;
        };
        if !out.iter().any(|o| o.id == s.id) {
            out.push(s);
        }
    }
    for path in dirs.iter().flat_map(|d| listed(d.join("applications"))) {
        let Some(s) = read_service(&path, &["NoDisplay", "Hidden"]) else {
            continue;
        };
        let has_keys = s.launch.as_ref().is_some_and(|k| !k.is_empty())
            || s.actions.iter().any(|a| !a.2.is_empty());
        if has_keys && !out.iter().any(|o| o.id == s.id) {
            out.push(s);
        }
    }
    out
}

/// The imported config, and notes on what could not be carried over.
#[derive(Clone, Debug, Default)]
pub struct Imported {
    pub config: Config,
    pub notes: Vec<String>,
}

/// The import for a user without a `caelum.toml`. Where there is no Plasma
/// to read, `starter.toml` gives the panel, the shortcuts and the wallpaper:
/// without it the login shows an empty screen that answers to no key.
pub fn import_or_starter(src: &Sources) -> Imported {
    let mut i = import(src);
    let starter = Config::from_toml(include_str!("starter.toml")).expect("starter.toml is checked by a test");
    let c = &mut i.config;
    if c.panels.is_empty() {
        c.panels = starter.panels;
        if c.desktop.wallpaper == Default::default() {
            c.desktop.wallpaper = starter.desktop.wallpaper;
        }
    }
    if !c.shortcuts.iter().any(|s| s.kde.as_deref().is_some_and(|k| k.starts_with("kwin/"))) {
        c.shortcuts.extend(starter.shortcuts);
    }
    i
}

/// Reads Plasma's files from `src`. Missing files leave Caelum's defaults.
pub fn import(src: &Sources) -> Imported {
    let mut cfg = Config::default();
    let mut notes = Vec::new();
    let globals = src.rc("kdeglobals");
    theme(&globals, &src.rc("kcminputrc"), &mut cfg);
    input(&src.rc("kxkbrc"), &src.rc("kcminputrc"), &mut cfg);
    windows(src, &src.rc("kwinrc"), &mut cfg);
    activities(&src.rc("kactivitymanagerdrc"), &mut cfg);
    crate::kwinrules::import(&src.config_home, &mut cfg, &mut notes);
    animation_factor(&src.rc("kwinrc"), &globals, &mut cfg);
    effects(&src.rc("kwinrc"), &src.rc("klaunchrc"), &src.rc("kaccessrc"), &mut cfg.effects);
    outputs(&src.config_home.join("kwinoutputconfig.json"), &mut cfg);
    idle(&src.rc("kscreenlockerrc"), &src.rc("powerdevilrc"), &mut cfg);
    lock(&src.rc("kscreenlockerrc"), &mut cfg, &mut notes);
    cfg.lock.allow_switch_user = authorized(&globals, "start_new_session");
    shortcuts(&KConfig::open(&src.config_home.join("kglobalshortcutsrc")), src, &mut cfg, &mut notes);
    let applets = KConfig::open(&src.config_home.join("plasma-org.kde.plasma.desktop-appletsrc"));
    let shellrc = KConfig::open(&src.config_home.join("plasmashellrc"));
    let stats = KConfig::open(&src.config_home.join("kactivitymanagerd-statsrc"));
    containments(&applets, &shellrc, &stats, &globals, &mut cfg, &mut notes);
    volume(&src.rc("plasmaparc"), &mut cfg);
    cfg.notifications = crate::notifications::read(&crate::notifications::cascade(&src.config_home, &crate::notifications::config_dirs()));
    Imported { config: cfg, notes }
}

/// kwinrc `[NightColor]` (KWin's `nightlightsettings.kcfg`); KWin clamps
/// the temperatures to 1000–6500 K when it reads them.
fn night_light(kwin: &Cascade, cfg: &mut Config) {
    let n = &mut cfg.night_light;
    let get = |key| kwin.get(&["NightColor"], key);
    n.active = get("Active") == Some("true");
    n.mode = match get("Mode") {
        Some("Constant") => crate::NightLightMode::Constant,
        _ => crate::NightLightMode::DarkLight,
    };
    let kelvin = |key, default: u32| get(key).and_then(|v| v.trim().parse::<i64>().ok()).map_or(default, |t| t.clamp(1000, 6500) as u32);
    n.day_temperature = kelvin("DayTemperature", 6500);
    n.night_temperature = kelvin("NightTemperature", 4500);
}

fn color(c: &Cascade, group: &str, key: &str) -> Option<Color> {
    c.get(&[group], key).and_then(Color::from_kde)
}

/// `Noto Sans,10,-1,5,400,...` → family and point size.
fn font(spec: &str) -> Option<(String, f32)> {
    let mut parts = spec.split(',');
    let family = parts.next()?.trim().to_owned();
    let size = parts.next()?.trim().parse::<f32>().ok().filter(|s| *s > 0.0)?;
    (!family.is_empty()).then_some((family, size))
}

fn theme(g: &Cascade, input: &Cascade, cfg: &mut Config) {
    let t = &mut cfg.theme;
    let set = |slot: &mut Color, v: Option<Color>| {
        if let Some(v) = v {
            *slot = v;
        }
    };
    set(&mut t.selection, color(g, "Colors:Selection", "BackgroundNormal"));
    set(&mut t.selection_text, color(g, "Colors:Selection", "ForegroundNormal"));
    set(&mut t.accent, color(g, "General", "AccentColor").or_else(|| color(g, "Colors:View", "DecorationFocus")).or(Some(t.selection)));
    set(&mut t.window, color(g, "Colors:Window", "BackgroundNormal"));
    set(&mut t.view, color(g, "Colors:View", "BackgroundNormal"));
    set(&mut t.button, color(g, "Colors:Button", "BackgroundNormal"));
    set(&mut t.text, color(g, "Colors:Window", "ForegroundNormal"));
    set(&mut t.text_inactive, color(g, "Colors:Window", "ForegroundInactive"));
    set(&mut t.positive, color(g, "Colors:View", "ForegroundPositive"));
    set(&mut t.neutral, color(g, "Colors:View", "ForegroundNeutral"));
    set(&mut t.negative, color(g, "Colors:View", "ForegroundNegative"));
    set(&mut t.link, color(g, "Colors:Window", "ForegroundLink"));
    set(&mut t.visited_link, color(g, "Colors:Window", "ForegroundVisited"));
    // The title bar as KWin's default decoration palette has it: the
    // Header set, else [WM], else the Window set (`decoration_palette`).
    if crate::decoration_palette::Palette::in_cascade(g) {
        let p = crate::decoration_palette::Palette::from_cascade(g);
        t.titlebar_active = p.active.bar;
        t.titlebar_inactive = p.inactive.bar;
        t.titlebar_text_active = p.active.font;
        t.titlebar_text_inactive = p.inactive.font;
    }
    if let Some((family, size)) = g.get(&["General"], "font").and_then(font) {
        t.font = family;
        t.font_size = size;
    }
    if let Some((family, _)) = g.get(&["General"], "fixed").and_then(font) {
        t.monospace_font = family;
    }
    if let Some(icons) = g.get(&["Icons"], "Theme") {
        t.icon_theme = icons.to_owned();
    }
    if let Some(cursor) = input.get(&["Mouse"], "cursorTheme") {
        t.cursor_theme = cursor.to_owned();
    }
    if let Some(size) = input.get(&["Mouse"], "cursorSize").and_then(|s| s.parse().ok()) {
        t.cursor_size = size;
    }
}

fn input(xkb: &Cascade, inp: &Cascade, cfg: &mut Config) {
    let k = &mut cfg.input.keyboard;
    let first = |s: &str| s.split(',').next().unwrap_or("").trim().to_owned();
    if xkb.get(&["Layout"], "Use") != Some("false") {
        if let Some(l) = xkb.get(&["Layout"], "LayoutList").filter(|l| !l.is_empty()) {
            k.layout = l.to_owned();
            k.variant = xkb.get(&["Layout"], "VariantList").unwrap_or("").to_owned();
        }
        if let Some(m) = xkb.get(&["Layout"], "Model") {
            k.model = first(m);
        }
    }
    if xkb.get(&["Layout"], "ResetOldOptions") == Some("true") {
        k.options = xkb.get(&["Layout"], "Options").unwrap_or("").to_owned();
    }
    if let Some(d) = inp.get(&["Keyboard"], "RepeatDelay").and_then(|v| v.parse().ok()) {
        k.repeat_delay_ms = d;
    }
    if let Some(r) = inp.get(&["Keyboard"], "RepeatRate").and_then(|v| v.parse::<f64>().ok()) {
        k.repeat_rate_hz = r.round() as u32;
    }
    // 0 turns Num Lock on at login, 1 off, 2 leaves it.
    k.numlock_on_start = inp.get(&["Keyboard"], "NumLock") == Some("0");
    // Pointer settings live in per-device groups; the first mouse found wins.
    let p = &mut cfg.input.pointer;
    for c in &inp.0 {
        for path in c.groups() {
            if path.first().map(String::as_str) != Some("Libinput") {
                continue;
            }
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            if let Some(a) = c.get(&path, "PointerAcceleration").and_then(|v| v.parse().ok()) {
                p.accel_speed = a;
            }
            if let Some(prof) = c.get(&path, "PointerAccelerationProfile") {
                p.accel_profile = if prof == "1" { crate::AccelProfile::Flat } else { crate::AccelProfile::Adaptive };
            }
            if let Some(n) = c.get(&path, "NaturalScroll") {
                p.natural_scroll = n == "true";
            }
            if let Some(l) = c.get(&path, "LeftHanded") {
                p.left_handed = l == "true";
            }
            return;
        }
    }
}

fn buttons(spec: &str) -> Vec<TitleButton> {
    spec.chars()
        .filter_map(|c| match c {
            'M' => Some(TitleButton::Menu),
            'S' => Some(TitleButton::OnAllDesktops),
            'F' => Some(TitleButton::KeepAbove),
            'B' => Some(TitleButton::KeepBelow),
            'E' => Some(TitleButton::ExcludeFromCapture),
            'I' => Some(TitleButton::Minimize),
            'A' => Some(TitleButton::Maximize),
            'X' => Some(TitleButton::Close),
            _ => None,
        })
        .collect()
}

/// The KWin script that docks the Market Trading window beside the
/// fullscreen Market Signal Desk; Caelum has it built in as a window rule.
const MARKET_DOCK_SCRIPT: &str = "market-trading-dock";

/// `[TabBox]`: every key KWin 6.8's `TabBox::loadConfig` reads, plus
/// `DelayTime` and `ShowOutline`. Keys left out keep KWin's defaults.
fn switcher(kwin: &Cascade, s: &mut Switcher) {
    let get = |key: &str| kwin.get(&["TabBox"], key);
    let num = |key: &str| get(key).and_then(|v| v.trim().parse::<u32>().ok());
    let flag = |key: &str| get(key).map(|v| v.trim() == "true");
    let filter = |n| match n {
        0 => SwitcherFilter::All,
        2 => SwitcherFilter::Others,
        _ => SwitcherFilter::Current,
    };
    if let Some(l) = get("LayoutName").filter(|l| !l.is_empty()) {
        s.layout = l.to_owned();
    }
    if let Some(d) = num("DelayTime") {
        s.delay_ms = d;
    }
    if let Some(v) = flag("ShowTabBox") {
        s.show = v;
    }
    if let Some(v) = flag("HighlightWindows") {
        s.highlight_windows = v;
    }
    if let Some(v) = flag("ShowOutline") {
        s.show_outline = v;
    }
    if let Some(n) = num("DesktopMode") {
        s.desktops = filter(n);
    }
    if let Some(n) = num("MultiScreenMode") {
        s.screens = filter(n);
    }
    if let Some(n) = num("MinimizedMode") {
        s.minimized = match n {
            1 => SwitcherMinimized::Exclude,
            2 => SwitcherMinimized::Only,
            _ => SwitcherMinimized::Include,
        };
    }
    if let Some(n) = num("ApplicationsMode") {
        s.applications = match n {
            1 => SwitcherApplications::OnePerApplication,
            2 => SwitcherApplications::CurrentApplication,
            _ => SwitcherApplications::All,
        };
    }
    if let Some(n) = num("OrderMinimizedMode") {
        s.minimized_last = n == 1;
    }
    if let Some(n) = num("SwitchingMode") {
        s.stacking_order = n == 1;
    }
    if let Some(n) = num("ShowDesktopMode") {
        s.show_desktop = n == 1;
    }
}

/// KWin reads `[KDE] AnimationDurationFactor` from `kwinrc` cascaded over
/// `kdeglobals`, where the Animations KCM writes it (kwin.kcfg default 1).
fn animation_factor(kwin: &Cascade, globals: &Cascade, cfg: &mut Config) {
    let f = kwin.get(&["KDE"], "AnimationDurationFactor").or_else(|| globals.get(&["KDE"], "AnimationDurationFactor"));
    if let Some(f) = f.and_then(|v| v.parse::<f64>().ok()).filter(|f| f.is_finite() && *f >= 0.0) {
        cfg.windows.animation_factor = f;
    }
}

/// KWin's effects: `[Plugins]
/// <id>Enabled` as KWin's `AbstractEffectLoader::readConfig` reads it (a
/// key that is there decides; without one, the effect's EnabledByDefault,
/// which is the field's default), and the settings each effect reads in
/// its `reconfigure`, with the .kcfg defaults. A value that does not parse
/// keeps the default, as KConfig does.
fn effects(kwin: &Cascade, klaunch: &Cascade, kaccess: &Cascade, fx: &mut crate::Effects) {
    use crate::notifications::kde_bool;
    let on = |id: &str, field: &mut bool| {
        if let Some(v) = kwin.get(&["Plugins"], &format!("{id}Enabled")).and_then(kde_bool) {
            *field = v;
        }
    };
    for (id, field) in fx.flags_mut() {
        on(id, field);
    }

    let get = |group: &str, key: &str| kwin.get(&[group], key).map(str::trim);
    let flag = |group: &str, key: &str| get(group, key).and_then(kde_bool);
    let uint = |group: &str, key: &str| get(group, key).and_then(|v| v.parse::<u32>().ok());
    let real = |group: &str, key: &str| get(group, key).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());

    // blur.kcfg; BlurStrength indexes a table of 15.
    if let Some(v) = uint("Effect-blur", "BlurStrength") {
        fx.blur.strength = v.clamp(1, 15);
    }
    if let Some(v) = uint("Effect-blur", "NoiseStrength") {
        fx.blur.noise = v;
    }
    if let Some(v) = uint("Effect-blur", "Saturation") {
        fx.blur.saturation = v;
    }
    // workspace.cpp reads `[Effect-Kscreen]`, not the kcfg's group.
    if let Some(v) = uint("Effect-Kscreen", "Duration") {
        fx.kscreen.duration_ms = v;
    }
    if let Some(v) = flag("Effect-login", "FadeToBlack") {
        fx.login.fade_to_black = v;
    }
    if let Some(v) = flag("Effect-overview", "IgnoreMinimized") {
        fx.overview.ignore_minimized = v;
    }
    if let Some(v) = flag("Effect-overview", "FilterWindows") {
        fx.overview.filter_windows = v;
    }
    if let Some(v) = uint("Effect-magiclamp", "AnimationDuration") {
        fx.magiclamp.duration_ms = v;
    }
    // systembell.cpp reads kaccessrc `[Bell]`.
    let bell = |key: &str| kaccess.get(&["Bell"], key).map(str::trim);
    if let Some(v) = bell("VisibleBell").and_then(kde_bool) {
        fx.systembell.visible = v;
    }
    if let Some(v) = bell("VisibleBellInvert").and_then(kde_bool) {
        fx.systembell.invert = v;
    }
    if let Some(v) = bell("VisibleBellColor").and_then(|v| crate::Color::from_kde(v).or_else(|| v.parse().ok())) {
        fx.systembell.color = v;
    }
    if let Some(v) = bell("VisibleBellPause").and_then(|v| v.parse::<u32>().ok()) {
        fx.systembell.pause_ms = v;
    }
    if let Some(v) = uint("Effect-scale", "Duration") {
        fx.scale.duration_ms = v;
    }
    if let Some(v) = real("Effect-scale", "InScale").filter(|v| *v >= 0.0) {
        fx.scale.in_scale = v;
    }
    if let Some(v) = real("Effect-scale", "OutScale").filter(|v| *v >= 0.0) {
        fx.scale.out_scale = v;
    }
    if let Some(v) = uint("Effect-shakecursor", "TimeInterval") {
        fx.shakecursor.interval_ms = v;
    }
    if let Some(v) = real("Effect-shakecursor", "Sensitivity").filter(|v| *v > 0.0) {
        fx.shakecursor.sensitivity = v;
    }
    if let Some(v) = real("Effect-shakecursor", "Magnification").filter(|v| *v > 0.0) {
        fx.shakecursor.magnification = v;
    }
    if let Some(v) = real("Effect-shakecursor", "OverMagnification").filter(|v| *v >= 0.0) {
        fx.shakecursor.over_magnification = v;
    }
    if let Some(v) = uint("Effect-slide", "HorizontalGap") {
        fx.slide.horizontal_gap = v;
    }
    if let Some(v) = uint("Effect-slide", "VerticalGap") {
        fx.slide.vertical_gap = v;
    }
    if let Some(v) = flag("Effect-slide", "SlideBackground") {
        fx.slide.slide_background = v;
    }
    // slidingpopups.kcfg's Int: a negative time is the default too.
    let time = |key: &str| get("Effect-slidingpopups", key).and_then(|v| v.parse::<i64>().ok()).map(|v| v.clamp(0, u32::MAX as i64) as u32);
    if let Some(v) = time("SlideInTime") {
        fx.slidingpopups.in_ms = v;
    }
    if let Some(v) = time("SlideOutTime") {
        fx.slidingpopups.out_ms = v;
    }
    if let Some(v) = flag("Effect-windowview", "IgnoreMinimized") {
        fx.windowview.ignore_minimized = v;
    }
    // zoom.cpp: `std::max(0.1, ZoomFactor)`.
    if let Some(v) = real("Effect-zoom", "ZoomFactor") {
        fx.zoom.factor = v.max(0.1);
    }

    // startupfeedback.cpp `reconfigure`.
    let busy = klaunch.get(&["FeedbackStyle"], "BusyCursor").and_then(kde_bool).unwrap_or(true);
    let setting = |key: &str| klaunch.get(&["BusyCursorSettings"], key).map(str::trim);
    if let Some(t) = setting("Timeout").and_then(|v| v.parse::<u32>().ok()) {
        fx.startupfeedback.timeout_s = t;
    }
    use crate::StartupFeedbackStyle as S;
    fx.startupfeedback.style = if !busy {
        S::None
    } else if setting("Bouncing").and_then(kde_bool).unwrap_or(true) {
        S::Bouncing
    } else if setting("Blinking").and_then(kde_bool).unwrap_or(false) {
        S::Blinking
    } else {
        S::Passive
    };
}

fn windows(src: &Sources, kwin: &Cascade, cfg: &mut Config) {
    night_light(kwin, cfg);
    // X11 clients allowed to emulate input without KWin's prompt.
    let r = &mut cfg.input.remote;
    r.xwayland_no_prompt = kwin.get(&["Xwayland"], "XwaylandEisNoPrompt") == Some("true");
    if let Some(apps) = kwin.get(&["Xwayland"], "XwaylandEisNoPromptApps") {
        r.xwayland_no_prompt_apps = apps.split(',').map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned).collect();
    }
    // The keys X11 clients see while another window has the keyboard
    // (KConfig writes an enum's name, or its index).
    let x = &mut cfg.input.xwayland;
    if let Some(m) = kwin.get(&["Xwayland"], "XwaylandEavesdrops") {
        use crate::Eavesdrops as E;
        x.eavesdrops = match m {
            "None" | "0" => E::None,
            "Modifiers" | "1" => E::NonCharacterKeys,
            "Combinations" | "2" => E::Combinations,
            "All" | "3" => E::All,
            _ => x.eavesdrops,
        };
    }
    x.eavesdrops_mouse = kwin.get(&["Xwayland"], "XwaylandEavesdropsMouse") == Some("true");
    let w = &mut cfg.windows;
    if let Some(n) = kwin.get(&["Desktops"], "Number").and_then(|v| v.parse::<u32>().ok()).filter(|n| *n > 0) {
        w.desktops = (1..=n).map(|i| kwin.get(&["Desktops"], &format!("Name_{i}")).map(str::to_owned).unwrap_or_else(|| format!("Desktop {i}"))).collect();
    }
    if let Some(r) = kwin.get(&["Desktops"], "Rows").and_then(|v| v.parse().ok()) {
        w.desktop_rows = r;
    }
    if let Some(f) = kwin.get(&["Windows"], "FocusPolicy") {
        w.focus_follows_mouse = f != "ClickToFocus";
    }
    if let Some(z) = kwin.get(&["Windows"], "BorderSnapZone").and_then(|v| v.parse().ok()) {
        w.snap_distance = z;
    }
    if kwin.get(&["Windows"], "ElectricBorderTiling") == Some("false") {
        w.quick_tile = false;
    }
    if kwin.get(&["Compositing"], "AllowTearing") == Some("false") {
        w.allow_tearing = false;
    }
    screen_edges(kwin, &mut cfg.screen_edges);
    // The custom tile layout: KWin keeps one per desktop and output; they
    // are usually all the same, so the first one is used.
    'tiles: for c in &kwin.0 {
        for path in c.groups() {
            if path.first().map(String::as_str) != Some("Tiling") {
                continue;
            }
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            let Some(tiles) = c.get(&path, "tiles").and_then(|t| serde_json::from_str::<Json>(t).ok()) else { continue };
            let tree = kwin_tiles(&tiles, [0.0, 0.0, 1.0, 1.0]);
            if tree.children.is_empty() {
                continue;
            }
            // A plain row of columns stays in `tile_layout`; anything else
            // (rows, nesting, floating tiles) is the tree.
            match tree.as_columns() {
                Some(widths) => w.tile_layout = widths,
                None => w.tiles = Some(tree),
            }
            if let Some(p) = c.get(&path, "padding").and_then(|v| v.parse().ok()) {
                w.tile_padding = p;
            }
            break 'tiles;
        }
    }
    switcher(kwin, &mut w.switcher);
    tile_sets(src, kwin, w);
    // Unset, KWin's buttons are menu, on all desktops and hide from
    // screenshots, then help, minimize, maximize and close
    // (`decorations/settings.cpp`); the decoration hides the second and
    // third while they do not apply.
    let deco = |key: &str| kwin.get(&["org.kde.kdecoration2"], key);
    w.decorations.buttons_left = buttons(deco("ButtonsOnLeft").unwrap_or("MSE"));
    w.decorations.buttons_right = buttons(deco("ButtonsOnRight").unwrap_or("HIAX"));
    w.decorations.always_show_exclude_from_capture = deco("AlwaysShowExcludeFromCapture") == Some("true");

    let script = src.data_home.join("kwin/scripts").join(MARKET_DOCK_SCRIPT);
    if kwin.get(&["Plugins"], &format!("{MARKET_DOCK_SCRIPT}Enabled")) == Some("true") && script.exists() {
        let group = format!("Script-{MARKET_DOCK_SCRIPT}");
        let num = |key: &str, default: u32| kwin.get(&[&group], key).and_then(|v| v.parse().ok()).unwrap_or(default);
        w.rules.push(WindowRule::CompanionDock {
            host_app_id: "market-signal-desk".into(),
            host_title_regex: r"companion space(\s*<\d+>)?$".into(),
            guest_app_id: "market-trading".into(),
            reserved_width: num("ReservedWidth", 440),
            min_output_width: num("MinimumOutputWidth", 1440),
            min_width: num("MinimumWidth", 320),
        });
    }
}

/// KWin's screen edges (`screenedge.cpp` `reconfigure`, the overview's
/// `BorderActivate`, the screen edge effect).
fn screen_edges(kwin: &Cascade, e: &mut crate::ScreenEdges) {
    let num = |key: &str| kwin.get(&["Windows"], key).and_then(|v| v.trim().parse::<u32>().ok());
    if let Some(v) = num("ElectricBorderDelay") {
        e.delay_ms = v;
    }
    if let Some(v) = num("ElectricBorderCooldown") {
        e.cooldown_ms = v;
    }
    if let Some(v) = num("ElectricBorderPushbackPixels") {
        e.pushback = v;
    }
    if let Some(v) = kwin.get(&["Windows"], "ElectricBorderAllScreenCorner") {
        e.all_screen_corners = v != "false";
    }
    if let Some(v) = kwin.get(&["ScreenEdges"], "RemainActiveOnFullscreen") {
        e.remain_active_on_fullscreen = v == "true";
    }
    // An IntList of `ElectricBorder` numbers; the KCM writes 9 (none) when
    // nothing is assigned; absent means the default (top left).
    if let Some(v) = kwin.get(&["Effect-overview"], "BorderActivate") {
        e.overview = v.split(',').filter_map(|n| crate::ScreenEdge::from_kwin(n.trim().parse().ok()?)).collect();
    }
    if kwin.get(&["Plugins"], "screenedgeEnabled") == Some("false") {
        e.glow = false;
    }
    use crate::ScreenEdge as S;
    for edge in [S::Top, S::TopRight, S::Right, S::BottomRight, S::Bottom, S::BottomLeft, S::Left, S::TopLeft] {
        let Some(name) = kwin.get(&["ElectricBorders"], edge.kwin_key()) else { continue };
        // KWin's `electricBorderAction` (case-insensitive; unknown is none).
        let action = match name.to_lowercase().as_str() {
            "showdesktop" => Action::ShowDesktop,
            "lockscreen" => Action::Lock,
            "krunner" | "applicationlauncher" => Action::ToggleLauncher,
            "activitymanager" => Action::ToggleActivityManager,
            _ => continue,
        };
        e.actions.push(crate::EdgeAction { edge, action });
    }
    // The window view's edges (`[Effect-windowview] BorderActivate*`):
    // each opens its mode, while the window view is on. They follow
    // `[ElectricBorders]`, as KWin's effect callbacks follow its actions.
    for (key, scope) in [
        ("BorderActivate", PresentScope::Desktop),
        ("BorderActivateAll", PresentScope::AllDesktops),
        ("BorderActivateClass", PresentScope::App),
        ("BorderActivateClassCurrentDesktop", PresentScope::AppOnDesktop),
    ] {
        let Some(v) = kwin.get(&["Effect-windowview"], key) else { continue };
        for edge in v.split(',').filter_map(|n| crate::ScreenEdge::from_kwin(n.trim().parse().ok()?)) {
            e.actions.push(crate::EdgeAction { edge, action: Action::PresentWindows { scope } });
        }
    }
}

/// KWin keeps a tile layout per desktop and output (`[Tiling][<desktop
/// id>][<output uuid>]`, `TileManager::readSettings`). A pair whose layout
/// or padding differs from the one imported above gets its own set; the
/// desktop is found in `[Desktops] Id_<n>`, the output in
/// `kwinoutputconfig.json`. Pairs of removed desktops or unknown outputs
/// are left out.
fn tile_sets(src: &Sources, kwin: &Cascade, w: &mut crate::Windows) {
    let count: u32 = kwin.get(&["Desktops"], "Number").and_then(|n| n.parse().ok()).unwrap_or(1);
    let desktops: Vec<(&str, u32)> = (0..count).filter_map(|i| Some((kwin.get(&["Desktops"], &format!("Id_{}", i + 1))?, i))).collect();
    let outputs = output_uuids(&src.config_home.join("kwinoutputconfig.json"));
    let global = (w.tile_tree(), w.tile_padding);
    let mut seen: Vec<&[String]> = Vec::new();
    for path in kwin.0.iter().flat_map(KConfig::groups) {
        let [tiling, desk, out] = path else { continue };
        if tiling != "Tiling" || seen.contains(&path) {
            continue;
        }
        seen.push(path);
        let (Some(&(_, desktop)), Some((_, output))) = (desktops.iter().find(|d| d.0 == desk), outputs.iter().find(|o| &o.0 == out)) else { continue };
        let path = [tiling.as_str(), desk.as_str(), out.as_str()];
        let Some(json) = kwin.get(&path, "tiles").and_then(|t| serde_json::from_str::<Json>(t).ok()) else { continue };
        let tiles = kwin_tiles(&json, [0.0, 0.0, 1.0, 1.0]);
        let padding = kwin.get(&path, "padding").and_then(|v| v.parse().ok()).unwrap_or(global.1);
        if tiles.children.is_empty() || (&tiles, padding) == (&global.0, global.1) {
            continue;
        }
        w.tile_sets.push(TileSet { desktop, output: output.clone(), tiles, padding: Some(padding) });
    }
}

/// `kwinoutputconfig.json`'s outputs: (uuid, connector name).
fn output_uuids(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let Ok(Json::Array(sections)) = serde_json::from_str::<Json>(&text) else { return Vec::new() };
    let outs = sections.iter().find(|s| s["name"] == "outputs").and_then(|s| s["data"].as_array()).cloned().unwrap_or_default();
    outs.iter().filter_map(|o| Some((o["uuid"].as_str()?.to_owned(), o["connectorName"].as_str()?.to_owned()))).collect()
}

fn outputs(path: &Path, cfg: &mut Config) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let Ok(Json::Array(sections)) = serde_json::from_str::<Json>(&text) else { return };
    let section = |name: &str| sections.iter().find(|s| s["name"] == name).and_then(|s| s["data"].as_array()).cloned().unwrap_or_default();
    let outs = section("outputs");
    let setup = section("setups").into_iter().find(|s| s["lidClosed"] != true);
    let placed: Vec<Json> = setup.as_ref().and_then(|s| s["outputs"].as_array().cloned()).unwrap_or_default();
    for (index, o) in outs.iter().enumerate() {
        let Some(name) = o["connectorName"].as_str() else { continue };
        if name.starts_with("Virtual") {
            continue;
        }
        let place = placed.iter().find(|p| p["outputIndex"].as_u64() == Some(index as u64));
        let mode = &o["mode"];
        let mode = if let Some(cvt) = mode.get("cvt") {
            let (clock, ht, vt) = (cvt["clock"].as_f64(), cvt["htotal"].as_f64(), cvt["vtotal"].as_f64());
            match (clock, ht, vt, cvt["hdisplay"].as_u64(), cvt["vdisplay"].as_u64()) {
                (Some(c), Some(h), Some(v), Some(w), Some(hh)) if h > 0.0 && v > 0.0 => Some(format!("{w}x{hh}@{:.2}", c * 1000.0 / (h * v))),
                _ => None,
            }
        } else if let Some(b) = mode.get("basic") {
            match (b["width"].as_u64(), b["height"].as_u64(), b["refreshRate"].as_f64()) {
                (Some(w), Some(h), Some(r)) => Some(format!("{w}x{h}@{:.2}", r / 1000.0)),
                _ => None,
            }
        } else {
            None
        };
        cfg.outputs.push(OutputConfig {
            name: name.to_owned(),
            enabled: place.is_none_or(|p| p["enabled"] != false),
            mode,
            scale: o["scale"].as_f64().unwrap_or(1.0),
            position: place.and_then(|p| Some([p["position"]["x"].as_i64()? as i32, p["position"]["y"].as_i64()? as i32])),
            transform: match o["transform"].as_str() {
                Some("Rotated90") => Transform::Rotate90,
                Some("Rotated180") => Transform::Rotate180,
                Some("Rotated270") => Transform::Rotate270,
                Some("Flipped") => Transform::Flipped,
                Some("Flipped90") => Transform::Flipped90,
                Some("Flipped180") => Transform::Flipped180,
                Some("Flipped270") => Transform::Flipped270,
                _ => Transform::Normal,
            },
            vrr: match o["vrrPolicy"].as_str() {
                Some("Never") => Vrr::Off,
                Some("Always") => Vrr::On,
                _ => Vrr::Auto,
            },
            color_profile: match o["colorProfileSource"].as_str() {
                Some("EDID") => ColorProfile::Edid,
                Some("ICC") => ColorProfile::Icc,
                _ => ColorProfile::Srgb,
            },
            // KWin writes the key only once set; unset means allowed
            // unless the monitor is on its broken list, which the shell
            // checks itself (`shortcuts/brightness/ddc.rs`).
            allow_ddc_ci: o["allowDdcCi"].as_bool().unwrap_or(true),
            priority: place.and_then(|p| p["priority"].as_u64()).and_then(|p| u32::try_from(p).ok()),
            brightness: o["brightness"].as_f64().map_or(1.0, |b| b.clamp(0.0, 1.0)),
            custom_modes: o["customModes"].as_array().map_or_else(Vec::new, |modes| {
                modes.iter().filter_map(custom_mode).map(|t| t.modeline()).collect()
            }),
            // The setup names the source by its uuid.
            mirror: place
                .and_then(|p| p["replicationSource"].as_str())
                .filter(|u| !u.is_empty())
                .and_then(|u| outs.iter().find(|x| x["uuid"].as_str() == Some(u)))
                .and_then(|x| x["connectorName"].as_str())
                .filter(|n| *n != name)
                .map(str::to_owned),
            overscan: o["overscan"].as_u64().map_or(0, |v| v.min(100) as u32),
            rgb_range: match o["rgbRange"].as_str() {
                Some("Full") => RgbRange::Full,
                Some("Limited") => RgbRange::Limited,
                _ => RgbRange::Automatic,
            },
            icc_profile: o["iccProfilePath"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
        });
    }
}

/// One of KWin's `customModes` (`readMode`, `readLegacyCustomMode`): CVT
/// timings, or a size and rate (`basic`, or the older bare form) that
/// KWin turns into CVT timings, reduced blanking if flag 2 says so.
fn custom_mode(m: &Json) -> Option<crate::cvt::Timings> {
    let n = |v: &Json, k: &str| v[k].as_u64().and_then(|x| u32::try_from(x).ok());
    let h = |v: &Json, k: &str| n(v, k).and_then(|x| u16::try_from(x).ok());
    let reduced = n(m, "flags").unwrap_or(0) & 2 != 0;
    if let Some(c) = m.get("cvt") {
        let t = crate::cvt::Timings {
            clock: n(c, "clock")?,
            hdisplay: h(c, "hdisplay")?,
            hsync_start: h(c, "hsyncStart")?,
            hsync_end: h(c, "hsyncEnd")?,
            htotal: h(c, "htotal")?,
            vdisplay: h(c, "vdisplay")?,
            vsync_start: h(c, "vsyncStart")?,
            vsync_end: h(c, "vsyncEnd")?,
            vtotal: h(c, "vtotal")?,
            flags: n(c, "flags").unwrap_or(0) & 0xf,
        };
        return t.valid().then_some(t);
    }
    let b = m.get("basic").unwrap_or(m);
    let rate = n(b, "refreshRate")?;
    crate::cvt::timings(n(b, "width")?, n(b, "height")?, rate as f32 / 1000.0, reduced)
}

/// KWin's tile JSON (`TileManager::parseTilingJSon`) as a Caelum tile
/// tree. KWin's widths, heights and floating rectangles are fractions of
/// the whole output; Caelum's are fractions of the parent, so each is
/// divided by the parent's extent `area` (`[x, y, w, h]` of the output).
fn kwin_tiles(json: &Json, area: [f64; 4]) -> TileNode {
    let direction = match json["layoutDirection"].as_str() {
        Some("vertical") => TileDirection::Vertical,
        Some("floating") => TileDirection::Floating,
        _ => TileDirection::Horizontal,
    };
    let [ax, ay, aw, ah] = area;
    let mut node = TileNode { direction, ..TileNode::default() };
    let (mut x, mut y) = (ax, ay);
    for t in json["tiles"].as_array().into_iter().flatten() {
        let (child_area, size, rect) = match direction {
            TileDirection::Horizontal => {
                let width = t["width"].as_f64().unwrap_or(aw).clamp(0.0, ax + aw - x);
                ([x, ay, width, ah], width / aw.max(f64::EPSILON), None)
            }
            TileDirection::Vertical => {
                let height = t["height"].as_f64().unwrap_or(ah).clamp(0.0, ay + ah - y);
                ([ax, y, aw, height], height / ah.max(f64::EPSILON), None)
            }
            TileDirection::Floating => {
                let r = ["x", "y", "width", "height"].map(|k| t[k].as_f64().unwrap_or(0.0));
                let rel = [(r[0] - ax) / aw.max(f64::EPSILON), (r[1] - ay) / ah.max(f64::EPSILON), r[2] / aw.max(f64::EPSILON), r[3] / ah.max(f64::EPSILON)];
                (r, 1.0, Some(rel))
            }
        };
        if child_area[2] <= 0.0 || child_area[3] <= 0.0 {
            continue;
        }
        match direction {
            TileDirection::Horizontal => x += child_area[2],
            TileDirection::Vertical => y += child_area[3],
            TileDirection::Floating => {}
        }
        let mut child = if t["tiles"].as_array().is_some_and(|a| !a.is_empty()) { kwin_tiles(t, child_area) } else { TileNode::default() };
        child.size = size;
        child.rect = rect;
        node.children.push(child);
    }
    node
}

/// Activities from `kactivitymanagerdrc`: `[activities]` id = name, and
/// `[activities-icons]` id = icon. One activity is Caelum's default, so
/// only its name is kept then.
fn activities(rc: &Cascade, cfg: &mut Config) {
    let Some(group) = rc.0.iter().find_map(|c| c.group(&["activities"])) else { return };
    let mut list: Vec<ActivityConfig> = group
        .iter()
        .map(|(id, name)| ActivityConfig {
            id: id.clone(),
            name: name.clone(),
            icon: rc.get(&["activities-icons"], id).filter(|i| !i.is_empty()).unwrap_or("activities").to_owned(),
        })
        .collect();
    list.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    cfg.windows.activities = list;
}

fn idle(locker: &Cascade, power: &Cascade, cfg: &mut Config) {
    let i = &mut cfg.idle;
    let autolock = locker.get(&["Daemon"], "Autolock") != Some("false");
    // A Double in minutes (`kscreenlockersettings.kcfg`); the idle policy counts whole minutes.
    let minutes = locker.get(&["Daemon"], "Timeout").and_then(|v| v.parse::<f64>().ok()).filter(|m| m.is_finite()).unwrap_or(5.0);
    i.lock_after_minutes = (autolock && minutes > 0.0).then(|| minutes.ceil().min(u32::MAX as f64) as u32);
    i.lock_before_sleep = locker.get(&["Daemon"], "LockOnResume") != Some("false");
    // Seconds; kscreenlocker treats anything below 1 as none.
    i.lock_grace_seconds = locker.get(&["Daemon"], "LockGrace").and_then(|v| v.parse::<i64>().ok()).map_or(5, |s| s.clamp(0, u32::MAX as i64) as u32);
    let secs_to_min = |s: Option<&str>| s.and_then(|v| v.parse::<i64>().ok()).filter(|s| *s > 0).map(|s| (s as u32).div_ceil(60));
    if power.get(&["AC", "Display"], "TurnOffDisplayWhenIdle") != Some("false") {
        i.screen_off_after_minutes = secs_to_min(power.get(&["AC", "Display"], "TurnOffDisplayIdleTimeoutSec")).or(Some(10));
    }
    // AutoSuspendAction: 0 nothing, otherwise sleep.
    if power.get(&["AC", "SuspendAndShutdown"], "AutoSuspendAction").is_some_and(|a| a != "0") {
        i.suspend_after_minutes = secs_to_min(power.get(&["AC", "SuspendAndShutdown"], "AutoSuspendIdleTimeoutSec"));
    }
}

/// `KAuthorized::authorizeAction`: allowed unless kdeglobals'
/// `[KDE Action Restrictions]` says `action/<name>=false`.
fn authorized(globals: &Cascade, action: &str) -> bool {
    globals.get(&["KDE Action Restrictions"], &format!("action/{action}")) != Some("false")
}

/// The greeter: its wallpaper (`[Greeter][Wallpaper][<plugin>][General]`)
/// and the shell's options (`[Greeter][LnF][General]`, defaults from the
/// lock screen's `config.xml`).
fn lock(locker: &Cascade, cfg: &mut Config, notes: &mut Vec<String>) {
    let l = &mut cfg.lock;
    let plugin = locker.get(&["Greeter"], "WallpaperPlugin").unwrap_or("org.kde.image");
    let wkey = |key: &str| locker.get(&["Greeter", "Wallpaper", plugin, "General"], key);
    match plugin {
        "org.kde.image" | "org.kde.slideshow" => {
            l.wallpaper = wkey("Image").filter(|s| !s.is_empty()).map(|s| PathBuf::from(s.strip_prefix("file://").unwrap_or(s)));
            l.fill = match wkey("FillMode") {
                Some("0") => Fill::Stretch,
                Some("1") => Fill::Contain,
                Some("3") => Fill::Tile,
                Some("6") => Fill::Center,
                _ => Fill::Cover,
            };
        }
        other => notes.push(format!("lock screen wallpaper plugin {other} has no Caelum equivalent; using the default wallpaper")),
    }
    let flag = |key: &str, default: bool| locker.get(&["Greeter", "LnF", "General"], key).map_or(default, |v| v == "true");
    l.always_show_clock = flag("alwaysShowClock", true);
    l.hide_clock_when_idle = flag("hideClockWhenIdle", false);
    l.show_media_controls = flag("showMediaControls", true);
}

/// The action for a global shortcut entry `(component, name)`.
fn shortcut_action(component: &str, name: &str) -> Option<Action> {
    use Action::*;
    use Direction::*;
    let dir = |s: &str| match s {
        "Left" | "to the Left" => Some(Left),
        "Right" | "to the Right" => Some(Right),
        "Up" | "Top" => Some(Up),
        "Down" | "Bottom" => Some(Down),
        _ => None,
    };
    Some(match (component, name) {
        ("kwin", "Walk Through Windows") => WalkWindows { reverse: false, same_app: false },
        ("kwin", "Walk Through Windows (Reverse)") => WalkWindows { reverse: true, same_app: false },
        ("kwin", "Walk Through Windows of Current Application") => WalkWindows { reverse: false, same_app: true },
        ("kwin", "Walk Through Windows of Current Application (Reverse)") => WalkWindows { reverse: true, same_app: true },
        ("kwin", "Window Close") => CloseWindow,
        ("kwin", "Kill Window") => KillWindow,
        ("kwin", "Window Maximize") => ToggleMaximize,
        ("kwin", "Window Maximize Vertical") => MaximizeVertical,
        ("kwin", "Window Maximize Horizontal") => MaximizeHorizontal,
        ("kwin", "Window Minimize") => Minimize,
        ("kwin", "Window Restore") => Restore,
        ("kwin", "Window Fullscreen") => ToggleFullscreen,
        ("kwin", "Window Above Other Windows") => ToggleKeepAbove,
        ("kwin", "Window Below Other Windows") => ToggleKeepBelow,
        ("kwin", "Window On All Desktops") => ToggleOnAllDesktops,
        ("kwin", "Window No Border") => ToggleNoBorder,
        ("kwin", "Window Exclude From Screenshots and Screen Recordings") => ToggleExcludeFromCapture,
        ("kwin", "Setup Window Shortcut") => SetupWindowShortcut,
        ("kwin", "Window Operations Menu") => WindowMenu,
        ("kwin", "Show Desktop") => ShowDesktop,
        ("kwin", "Overview") => Overview,
        ("kwin", "Grid View") => Grid,
        // The window view's "Present Windows - Current Desktop" (its own
        // effect, `windowviewEnabled`; Meta+W is the overview's).
        ("kwin", "Expose") => PresentWindows { scope: PresentScope::Desktop },
        ("kwin", "ExposeAll") => PresentWindows {
            scope: PresentScope::AllDesktops,
        },
        ("kwin", "ExposeClass") => PresentWindows {
            scope: PresentScope::App,
        },
        ("kwin", "ExposeClassCurrentDesktop") => PresentWindows {
            scope: PresentScope::AppOnDesktop,
        },
        ("kwin", "Activate Window Demanding Attention") => ActivateUrgent,
        ("kwin", "Toggle Night Color") => ToggleNightLight,
        ("kwin", "Window to Next Screen") => WindowToOutput { next: true },
        ("kwin", "Window to Previous Screen") => WindowToOutput { next: false },
        ("kwin", "MoveMouseToCenter") => MoveMouseToCenter,
        ("kwin", "MoveMouseToFocus") => MoveMouseToFocus,
        ("kwin", "view_zoom_in") => Zoom { step: ZoomStep::In },
        ("kwin", "view_zoom_out") => Zoom { step: ZoomStep::Out },
        ("kwin", "view_actual_size") => Zoom { step: ZoomStep::Reset },
        ("kwin", "Market Trading: activate window") => ActivateApp { app_id: "market-trading".into() },
        ("kwin", "Market Signal Desk: activate window") => ActivateApp { app_id: "market-signal-desk".into() },
        ("kwin", n) if n.starts_with("Window Quick Tile ") => QuickTile { edge: dir(&n["Window Quick Tile ".len()..])? },
        ("kwin", n) if n.starts_with("Switch Window ") => FocusDirection { direction: dir(&n["Switch Window ".len()..])? },
        ("kwin", n) if n.starts_with("Window to Screen ") => WindowToScreen { index: n["Window to Screen ".len()..].parse().ok()? },
        ("kwin", n) if n.starts_with("Switch to Desktop ") => SwitchDesktop { index: n["Switch to Desktop ".len()..].parse::<u32>().ok()?.checked_sub(1)? },
        ("kwin", n) if n.starts_with("Switch One Desktop ") => SwitchDesktopRelative { direction: dir(&n["Switch One Desktop ".len()..])? },
        ("kwin", n) if n.starts_with("Window One Desktop ") => WindowToDesktopRelative { direction: dir(&n["Window One Desktop ".len()..])? },
        ("ksmserver", "Lock Session") => Lock,
        ("ksmserver", "Log Out") => LogoutPrompt,
        ("ksmserver", "LogOut") => LogoutConfirm,
        ("ksmserver", "Reboot") => RebootConfirm,
        ("ksmserver", "Shut Down") => PowerOffConfirm,
        ("ksmserver", "Log Out Without Confirmation") => Logout,
        ("ksmserver", "Reboot Without Confirmation") => Reboot,
        ("ksmserver", "Halt Without Confirmation") => PowerOff,
        ("kmix", "increase_volume") => VolumeUp { step: 5 },
        ("kmix", "decrease_volume") => VolumeDown { step: 5 },
        ("kmix", "increase_volume_small") => VolumeUp { step: 1 },
        ("kmix", "decrease_volume_small") => VolumeDown { step: 1 },
        ("kmix", "mute") => MuteToggle,
        ("kmix", "increase_microphone_volume") => MicVolumeUp,
        ("kmix", "decrease_microphone_volume") => MicVolumeDown,
        ("kmix", "mic_mute") => MicMuteToggle,
        ("mediacontrol", "playpausemedia") => MediaPlayPause,
        ("mediacontrol", "pausemedia") => MediaPause,
        ("mediacontrol", "stopmedia") => MediaStop,
        ("mediacontrol", "nextmedia") => MediaNext,
        ("mediacontrol", "previousmedia") => MediaPrevious,
        ("mediacontrol", "seekforwardmedia") => MediaSeek { seconds: 5 },
        ("mediacontrol", "seekbackwardmedia") => MediaSeek { seconds: -5 },
        ("org_kde_powerdevil", "Increase Screen Brightness") => BrightnessUp { step: 5 },
        ("org_kde_powerdevil", "Decrease Screen Brightness") => BrightnessDown { step: 5 },
        ("org_kde_powerdevil", "Increase Screen Brightness Small") => BrightnessUp { step: 1 },
        ("org_kde_powerdevil", "Decrease Screen Brightness Small") => BrightnessDown { step: 1 },
        ("org_kde_powerdevil", "Sleep" | "Suspend") => Suspend,
        ("org_kde_powerdevil", "Hibernate") => Hibernate,
        ("plasmashell", "activate application launcher") => ToggleLauncher,
        ("plasmashell", "show-on-mouse-pos") => ClipboardMenu,
        ("plasmashell", "show dashboard") => ShowDesktop,
        ("KDE Keyboard Layout Switcher", "Switch to Next Keyboard Layout") => KeyboardLayoutNext,
        ("KDE Keyboard Layout Switcher", "Switch to Last-Used Keyboard Layout") => KeyboardLayoutLast,
        ("kwin", "Edit Tiles") => EditTiles,
        ("kwin", "disableInputCapture") => ReleaseInputCapture,
        ("org_kde_powerdevil", "Increase Keyboard Brightness") => KeyboardBrightnessUp,
        ("org_kde_powerdevil", "Decrease Keyboard Brightness") => KeyboardBrightnessDown,
        ("org_kde_powerdevil", "Toggle Keyboard Backlight") => KeyboardBacklightToggle,
        ("org_kde_powerdevil", "powerProfile") => CyclePowerProfile,
        ("plasmashell", "cycle-panels") => CyclePanelFocus,
        ("plasmashell", "manage activities") => ToggleActivityManager,
        ("plasmashell", "next activity" | "switch to next activity") => WalkActivities { reverse: false },
        ("plasmashell", "previous activity" | "switch to previous activity") => WalkActivities { reverse: true },
        ("plasmashell", n) if n.starts_with("activate task manager entry ") => {
            ActivateTaskEntry { index: n["activate task manager entry ".len()..].parse::<u32>().ok()?.checked_sub(1)? }
        }
        _ => return None,
    })
}

/// What powerdevil does with the power button.
#[derive(Debug, PartialEq)]
enum PowerButton {
    /// `NoAction`: powerdevil takes the key and does nothing with it.
    Nothing,
    Do(Action),
    /// Turning the screens off or toggling them: no Caelum action yet.
    Unsupported,
}

/// The power button (`PowerOff`) and its long press (`PowerDown`) run
/// `powerdevilrc [AC][SuspendAndShutdown] PowerButtonAction` and
/// `PowerDownAction`, as powerdevil 6.8's `HandleButtonEvents` does. On a
/// desktop both default to 16, `PromptLogoutDialog`: the prompt with every
/// choice (`SessionManagement::requestLogoutPrompt`). The codes are
/// `PowerDevil::PowerButtonAction`; 8 (`Shutdown`) is a shutdown without a
/// prompt. The Sleep and Hibernate keys are fixed in powerdevil (suspend,
/// hibernate) and map in [`shortcut_action`].
fn power_button(power: &Cascade, name: &str) -> PowerButton {
    let key = if name == "PowerDown" { "PowerDownAction" } else { "PowerButtonAction" };
    let code = power.get(&["AC", "SuspendAndShutdown"], key).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(16);
    match code {
        0 => PowerButton::Nothing,
        1 => PowerButton::Do(Action::Suspend),
        2 => PowerButton::Do(Action::Hibernate),
        8 => PowerButton::Do(Action::PowerOff),
        16 => PowerButton::Do(Action::LogoutPrompt),
        32 => PowerButton::Do(Action::Lock),
        _ => PowerButton::Unsupported,
    }
}

/// powerdevil's shortcuts for the power button (`PowerOff`) and for
/// holding it (`PowerDown`), which do what powerdevilrc says.
fn is_power_button(name: &str) -> bool {
    name == "PowerOff" || name == "PowerDown"
}

fn shortcuts(rc: &KConfig, src: &Sources, cfg: &mut Config, notes: &mut Vec<String>) {
    let power = src.rc("powerdevilrc");
    let mut skipped: Vec<String> = Vec::new();
    for path in rc.groups() {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let Some(group) = rc.group(&path) else { continue };
        let mut entries: Vec<(&String, &String)> = group.iter().collect();
        entries.sort();
        for (name, value) in entries {
            if name == "_k_friendly_name" {
                continue;
            }
            // `current,default,description`; [services] entries hold only keys.
            let current = if path.first() == Some(&"services") { value.as_str() } else { value.split(',').next().unwrap_or("") };
            let keys: Vec<String> = current.split('\t').filter_map(crate::keys::from_kde).collect();
            if keys.is_empty() {
                continue;
            }
            let component = match path.as_slice() {
                ["services", desktop_id] => Some(*desktop_id),
                [component] => Some(*component),
                _ => None,
            };
            // A power button set to do nothing in powerdevilrc is no shortcut.
            if path.as_slice() == ["org_kde_powerdevil"] && is_power_button(name) && matches!(power_button(&power, name), PowerButton::Nothing) {
                continue;
            }
            match component.and_then(|c| Some((c, caelum_action(src, c, name)?))) {
                Some((c, action)) => cfg.shortcuts.push(Shortcut { keys, action, kde: Some(format!("{c}/{name}")) }),
                // A desktop file's other actions run through caelum-kglobalaccel.
                None if path.first() == Some(&"services") => {}
                None => skipped.push(format!("{} {name}", path.join("/"))),
            }
        }
    }
    // Desktop files' shortcuts that `[services]` does not change keep the
    // files' keys, kglobalacceld's defaults (Ctrl+Alt+T for Konsole, Print
    // for Spectacle, Alt+Space for the launcher). Those Caelum runs itself
    // become entries; caelum-kglobalaccel runs the others' commands.
    for s in kde_services(src) {
        let launch = s.launch.as_ref().map(|d| ("_launch", d));
        for (name, defaults) in launch.into_iter().chain(s.actions.iter().map(|(n, _, d)| (n.as_str(), d))) {
            if rc.get(&["services", &s.id], name).is_some() {
                continue;
            }
            let Some(action) = caelum_action(src, &s.id, name) else { continue };
            let keys: Vec<String> = defaults.iter().filter_map(|k| crate::keys::from_kde(k)).collect();
            if !keys.is_empty() {
                cfg.shortcuts.push(Shortcut { keys, action, kde: Some(format!("{}/{name}", s.id)) });
            }
        }
    }
    if !skipped.is_empty() {
        notes.push(format!("{} Plasma shortcuts have no Caelum equivalent and were left out: {}", skipped.len(), skipped.join(", ")));
    }
}

/// The Caelum action that does what Plasma's global shortcut `name` of
/// `component` does (kglobalacceld's component name: `kwin`,
/// `org.kde.dolphin.desktop` for a `[services]` launcher), if Caelum does
/// it itself.
pub fn caelum_action(src: &Sources, component: &str, name: &str) -> Option<Action> {
    if component.ends_with(".desktop") {
        return service_action(component, name);
    }
    if component == "org_kde_powerdevil" && is_power_button(name) {
        return match power_button(&src.rc("powerdevilrc"), name) {
            PowerButton::Do(action) => Some(action),
            PowerButton::Nothing | PowerButton::Unsupported => None,
        };
    }
    shortcut_action(component, name).or_else(|| app_launch(src, component, name))
}

/// What a desktop file's global shortcut (`/usr/share/kglobalaccel`,
/// `X-KDE-Shortcuts`) does when Caelum runs it itself. KRunner's keys open
/// Caelum's launcher, whose search runs KRunner's sources in Kickoff's
/// order (Plasma's KRunner window is not used); every other `_launch`
/// starts its application. The files' other actions (Spectacle's capture
/// modes, kscreen's display switch) run their own commands, as
/// kglobalacceld does, through `caelum-kglobalaccel`.
fn service_action(component: &str, name: &str) -> Option<Action> {
    match (component, name) {
        ("org.kde.krunner.desktop", "_launch") => Some(Action::ToggleLauncher),
        ("org.kde.krunner.desktop", "RunClipboard") => Some(Action::SearchClipboard),
        (_, "_launch") => Some(Action::Launch { desktop_id: component.to_owned() }),
        _ => None,
    }
}

/// An application's own `_launch`-style global shortcut (`[krusader]
/// bring_main_window_to_top`): bound to activating that application.
fn app_launch(src: &Sources, component: &str, name: &str) -> Option<Action> {
    if name != "bring_main_window_to_top" && name != "_launch" {
        return None;
    }
    let app_id = format!("org.kde.{component}");
    let known = ["/usr/share/applications", &src.data_home.join("applications").to_string_lossy()]
        .iter()
        .any(|d| Path::new(d).join(format!("{app_id}.desktop")).exists());
    Some(Action::ActivateApp { app_id: if known { app_id } else { component.to_owned() } })
}

/// Plasma `Location`: 3 top, 4 bottom, 5 left, 6 right.
fn edge(location: Option<&str>) -> Edge {
    match location {
        Some("3") => Edge::Top,
        Some("5") => Edge::Left,
        Some("6") => Edge::Right,
        _ => Edge::Bottom,
    }
}

/// An applet's `[Configuration]` subtree, flattened to `"Group/key"`.
fn applet_config(rc: &KConfig, base: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for path in rc.groups() {
        if path.len() <= base.len() || path[..base.len()].iter().zip(base).any(|(a, b)| a != b) || path[base.len()] != "Configuration" {
            continue;
        }
        let tail = path[base.len() + 1..].join("/");
        if tail == "ConfigDialog" {
            continue;
        }
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        if let Some(group) = rc.group(&path) {
            for (k, v) in group {
                out.insert(if tail.is_empty() { k.clone() } else { format!("{tail}/{k}") }, v.clone());
            }
        }
    }
    out
}

fn json_list(s: Option<&String>) -> Vec<String> {
    s.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok()).unwrap_or_default()
}

fn tray_kind(plugin: &str) -> Option<&'static str> {
    Some(match plugin {
        "org.kde.kdeconnect" => "kdeconnect",
        "org.kde.plasma.vault" => "vault",
        "org.kde.kscreen" => "display",
        "org.kde.plasma.clipboard" => "clipboard",
        "org.kde.plasma.devicenotifier" => "devices",
        "org.kde.plasma.manage-inputmethod" => "input_method",
        "org.kde.plasma.networkmanagement" => "network",
        "org.kde.plasma.notifications" => "notifications",
        "org.kde.plasma.volume" => "volume",
        "org.kde.plasma.weather" => "weather",
        "org.kde.plasma.mediacontroller" => "media",
        "org.kde.plasma.dwellclicker" => "dwell_clicker",
        "org.kde.plasma.battery" => "battery",
        "org.kde.plasma.bluetooth" => "bluetooth",
        "org.kde.plasma.brightness" => "brightness",
        "org.kde.plasma.keyboardlayout" => "keyboard_layout",
        "org.kde.plasma.printmanager" => "printers",
        "com.github.korapp.nordvpn" => "nordvpn",
        "com.github.korapp.cloudflare-warp" => "cloudflare_warp",
        _ => return None,
    })
}

fn tray_list(s: Option<&String>) -> Vec<String> {
    s.map(|s| s.split(',').filter(|i| !i.is_empty()).map(|i| tray_kind(i).map(str::to_owned).unwrap_or_else(|| i.to_owned())).collect())
        .unwrap_or_default()
}

/// The volume tray item's options from `plasmaparc` (`[General]` `VolumeStep`, `RaiseMaximumVolume`,
/// `AudioFeedback`), as the tray's `volume` table; absent keys keep the item's defaults (5 %, 100 %, feedback on).
fn volume(parc: &Cascade, cfg: &mut Config) {
    let mut t = toml::Table::new();
    if let Some(step) = parc.get(&["General"], "VolumeStep").and_then(|s| s.parse::<i64>().ok()) {
        t.insert("step".to_owned(), step.into());
    }
    if let Some(raise) = parc.get(&["General"], "RaiseMaximumVolume") {
        t.insert("raise_maximum".to_owned(), (raise == "true").into());
    }
    if let Some(feedback) = parc.get(&["General"], "AudioFeedback") {
        t.insert("audio_feedback".to_owned(), (feedback != "false").into());
    }
    if t.is_empty() {
        return;
    }
    for w in cfg.panels.iter_mut().flat_map(|p| p.widgets.iter_mut()).filter(|w| w.kind == "system_tray") {
        w.options.insert("volume".to_owned(), t.clone().into());
    }
}

/// The files a panel's widgets are read from.
#[derive(Clone, Copy)]
struct PanelSources<'a> {
    rc: &'a KConfig,
    stats: &'a KConfig,
    globals: &'a Cascade,
}

/// One applet as a widget, or `None` when it only changes the panel itself.
fn widget(src: &PanelSources, cont: &str, id: &str, plugin: &str, panel: &mut Panel, cfg: &mut Config, notes: &mut Vec<String>) -> Option<WidgetConfig> {
    let PanelSources { rc, stats, globals } = *src;
    let base = ["Containments", cont, "Applets", id];
    let conf = applet_config(rc, &base);
    let w = match plugin {
        "org.kde.plasma.kickoff" | "org.kde.plasma.kicker" | "org.kde.plasma.kickerdash" => {
            if let (Some(w), Some(h)) = (conf.get("popupWidth").and_then(|v| v.parse().ok()), conf.get("popupHeight").and_then(|v| v.parse().ok())) {
                cfg.launcher.width = w;
                cfg.launcher.height = h;
            }
            let order = stats.get(&[&format!("Favorites-org.kde.plasma.kickoff.favorites.instance-{id}-global")], "ordering");
            if let Some(order) = order {
                let browser = globals.get(&["General"], "BrowserApplication").map(str::to_owned);
                cfg.launcher.favorites = order
                    .split(',')
                    .filter_map(|f| match f.strip_prefix("applications:").unwrap_or(f) {
                        "preferred://browser" => browser.clone(),
                        other if other.ends_with(".desktop") => Some(other.to_owned()),
                        _ => None,
                    })
                    .collect();
            }
            WidgetConfig::new("launcher").with("icon", conf.get("General/icon").map(String::as_str).unwrap_or("start-here-kde-symbolic"))
        }
        "org.kde.plasma.windowlist" => WidgetConfig::new("window_list"),
        p if p.starts_with("org.kde.plasma.systemmonitor") => {
            let face = match conf.get("Appearance/chartFace").map(String::as_str) {
                Some("org.kde.ksysguard.piechart") => "pie",
                Some("org.kde.ksysguard.linechart") => "line",
                Some("org.kde.ksysguard.barchart") => "bar",
                Some("org.kde.ksysguard.horizontalbars") => "horizontal_bars",
                Some("org.kde.ksysguard.textonly") => "text",
                Some(other) => {
                    notes.push(format!("system monitor face {other} is not drawn by Caelum; showing a line chart"));
                    "line"
                }
                None => "line",
            };
            let colors: BTreeMap<String, String> = conf
                .iter()
                .filter_map(|(k, v)| Some((k.strip_prefix("SensorColors/")?.to_owned(), Color::from_kde(v)?.to_string())))
                .collect();
            WidgetConfig::new("system_monitor")
                .with("face", face)
                .with("title", conf.get("Appearance/title").cloned().unwrap_or_default())
                .with("sensors", json_list(conf.get("Sensors/highPrioritySensorIds")))
                .with("total_sensors", json_list(conf.get("Sensors/totalSensors")))
                .with("low_priority_sensors", json_list(conf.get("Sensors/lowPrioritySensorIds")))
                .with("colors", colors)
        }
        "org.kde.plasma.panelspacer" => WidgetConfig::new("spacer").with("expand", conf.get("General/expanding").is_none_or(|e| e != "false")),
        "org.kde.plasma.pager" => WidgetConfig::new("pager"),
        "org.kde.plasma.activitypager" => WidgetConfig::new("activity_pager"),
        "org.kde.plasma.marginsseparator" | "org.kde.latte.separator" => WidgetConfig::new("separator"),
        "org.kde.olib.thermalmonitor" => {
            let sensors: Vec<Json> = conf.get("General/sensors").and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            let sensors: Vec<BTreeMap<&str, String>> = sensors
                .iter()
                .filter_map(|s| Some(BTreeMap::from([("name", s["name"].as_str()?.to_owned()), ("sensor", s["sensorId"].as_str()?.to_owned())])))
                .collect();
            WidgetConfig::new("thermal_monitor").with("sensors", sensors)
        }
        "org.kde.plasma.catwalk" | "org.kde.plasma.catwalkEnhanced" => WidgetConfig::new("catwalk"),
        "org.kde.plasma.systemtray" => {
            // The tray's items live in their own containment, named by SystrayContainmentId.
            let inner = rc.get(&["Containments", cont, "Applets", id, "General"], "SystrayContainmentId").unwrap_or(id).to_owned();
            let tray_base = ["Containments", cont, "Applets", id];
            let mut items: Vec<String> = Vec::new();
            // Disks & Devices' "Show popup when new device is plugged in" (main.xml `popupOnNewDevice`, default true).
            let mut popup_on_new_device = None;
            for path in rc.groups() {
                let p: Vec<&str> = path.iter().map(String::as_str).collect();
                let in_tray = p.len() == 6 && p[..4] == tray_base && p[4] == "Applets";
                let in_cont = p.len() == 4 && p[..2] == ["Containments", inner.as_str()] && p[2] == "Applets";
                if (in_tray || in_cont)
                    && let Some(plugin) = rc.get(&p, "plugin")
                {
                    match tray_kind(plugin) {
                        Some(kind) => {
                            if kind == "devices"
                                && let Some(v) = applet_config(rc, &p).get("General/popupOnNewDevice")
                            {
                                popup_on_new_device = Some(v == "true");
                            }
                            items.push(kind.to_owned())
                        }
                        None => notes.push(format!("system tray item {plugin} has no Caelum equivalent")),
                    }
                }
            }
            let general = rc.group(&["Containments", cont, "Applets", id, "General"]);
            let get = |k: &str| general.and_then(|g| g.get(k));
            let mut w = WidgetConfig::new("system_tray").with("items", items).with("hidden", tray_list(get("hiddenItems"))).with("shown", tray_list(get("shownItems")));
            if let Some(popup) = popup_on_new_device {
                let mut t = toml::Table::new();
                t.insert("popup_on_new_device".to_owned(), popup.into());
                w.options.insert("devices".to_owned(), t.into());
            }
            w
        }
        "org.kde.plasma.digitalclock" => WidgetConfig::new("clock")
            .with("show_seconds", conf.get("Appearance/showSeconds").is_some_and(|s| s == "2" || s == "true"))
            .with("show_date", conf.get("Appearance/showDate").is_none_or(|s| s != "false")),
        "org.kde.plasma.showdesktop" | "org.kde.plasma.minimizeall" => WidgetConfig::new("show_desktop"),
        "luisbocanegra.panel.colorizer" => {
            colorize(conf.get("General/globalSettings"), panel, &cfg.theme);
            return None;
        }
        "org.kde.plasma.advanced-weather-widget" | "org.kde.plasma.weather" | "com.github.k-donn.plasmoid-wunderground" => {
            let loc: Json = conf.get("General/activeLocation").and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Json::Null);
            let mut w = WidgetConfig::new("weather");
            if let (Some(lat), Some(lon)) = (loc["lat"].as_f64(), loc["lon"].as_f64()) {
                let mut table = toml::Table::new();
                table.insert("name".into(), loc["name"].as_str().unwrap_or("").into());
                table.insert("latitude".into(), lat.into());
                table.insert("longitude".into(), lon.into());
                table.insert("altitude".into(), loc["altitude"].as_f64().unwrap_or(0.0).into());
                table.insert("timezone".into(), loc["timezone"].as_str().unwrap_or("").into());
                table.insert("country".into(), loc["countryCode"].as_str().unwrap_or("").into());
                w.options.insert("location".into(), toml::Value::Table(table));
            }
            w
        }
        other => {
            notes.push(format!("panel widget {other} has no Caelum equivalent and was left out"));
            return None;
        }
    };
    let mut w = w.with("plasma_plugin", plugin);
    let keep: BTreeMap<&String, &String> = conf.iter().filter(|(k, _)| !k.starts_with("popup")).collect();
    if !keep.is_empty() {
        w = w.with("plasma_config", keep);
    }
    Some(w)
}

/// Panel Colorizer's panel background, when it sets one.
fn colorize(settings: Option<&String>, panel: &mut Panel, theme: &crate::Theme) {
    let Some(s) = settings.and_then(|s| serde_json::from_str::<Json>(s).ok()) else { return };
    let bg = &s["panel"]["normal"]["backgroundColor"];
    if s["panel"]["normal"]["enabled"] != true || bg["enabled"] != true {
        return;
    }
    let alpha = (bg["alpha"].as_f64().unwrap_or(1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
    let c = match bg["sourceType"].as_u64() {
        Some(0) => bg["custom"].as_str().and_then(|c| c.parse::<Color>().ok()),
        Some(1) => Some(match bg["systemColorSet"].as_str() {
            Some("View") => theme.view,
            Some("Button") => theme.button,
            Some("Selection") => theme.selection,
            _ => theme.window,
        }),
        _ => None,
    };
    if let Some(c) = c {
        panel.background = c.with_alpha(alpha);
    }
}

fn containments(rc: &KConfig, shellrc: &KConfig, stats: &KConfig, globals: &Cascade, cfg: &mut Config, notes: &mut Vec<String>) {
    let ids: Vec<String> = rc.groups().filter(|p| p.len() == 2 && p[0] == "Containments").map(|p| p[1].clone()).collect();
    for cont in ids {
        let plugin = rc.get(&["Containments", &cont], "plugin").unwrap_or("");
        match plugin {
            "org.kde.panel" => {
                let views = ["PlasmaViews", &format!("Panel {cont}")];
                let thickness = shellrc
                    .get(&[views[0], views[1], "Defaults"], "thickness")
                    .or_else(|| shellrc.groups().filter(|g| g.len() == 3 && g[..2] == [views[0], views[1]]).find_map(|g| {
                        let g: Vec<&str> = g.iter().map(String::as_str).collect();
                        shellrc.get(&g, "thickness")
                    }))
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(44);
                let mut panel = Panel {
                    output: None,
                    edge: edge(rc.get(&["Containments", &cont], "location")),
                    thickness,
                    floating: shellrc.get(&views, "floating") == Some("1"),
                    background: cfg.theme.window,
                    widgets: Vec::new(),
                };
                let mut order: Vec<String> = rc
                    .get(&["Containments", &cont, "General"], "AppletOrder")
                    .map(|o| o.split(';').filter(|s| !s.is_empty()).map(str::to_owned).collect())
                    .unwrap_or_default();
                let mut all: Vec<String> =
                    rc.groups().filter(|p| p.len() == 4 && p[..2] == ["Containments".to_owned(), cont.clone()] && p[2] == "Applets").map(|p| p[3].clone()).collect();
                all.sort_by_key(|a| a.parse::<u64>().unwrap_or(u64::MAX));
                for a in &all {
                    if !order.contains(a) {
                        order.push(a.clone());
                    }
                }
                for id in order {
                    let Some(applet) = rc.get(&["Containments", &cont, "Applets", &id], "plugin") else { continue };
                    if let Some(w) = widget(&PanelSources { rc, stats, globals }, &cont, &id, applet, &mut panel, cfg, notes) {
                        panel.widgets.push(w);
                    }
                }
                cfg.panels.push(panel);
            }
            "org.kde.plasma.folder" | "org.kde.desktopcontainment" | "org.kde.plasma.desktop" => desktop(rc, &cont, plugin, cfg, notes),
            _ => {}
        }
    }
}

/// Plasma 6 folder-view icon size steps (`iconSize` index): smallMedium,
/// medium, large, huge, large×2, enormous, enormous×2 (`FolderTools.js`;
/// `main.xml`: "0 = 22px … 2 = 48px"). Plasma saved the user's desktop
/// grid as 10 rows, which only 48 px gives (`proofs/Desktop.lean`,
/// `icon32_contradicts_saved_rows`).
const ICON_SIZES: [u32; 7] = [22, 32, 48, 64, 96, 128, 256];

fn desktop(rc: &KConfig, cont: &str, plugin: &str, cfg: &mut Config, notes: &mut Vec<String>) {
    // Several desktops exist when activities or screens changed; the one on
    // screen 0 with the most settings wins, and the last one read is kept.
    if rc.get(&["Containments", cont], "lastScreen").is_some_and(|s| s != "0") {
        return;
    }
    let dropped: Vec<&str> = rc
        .groups()
        .filter(|p| p.len() == 4 && p[0] == "Containments" && p[1] == cont && p[2] == "Applets")
        .filter_map(|p| rc.get(&["Containments", cont, "Applets", &p[3]], "plugin"))
        .collect();
    if !dropped.is_empty() {
        notes.push(format!("{} desktop widgets have no Caelum equivalent and were left out: {}", dropped.len(), dropped.join(", ")));
    }
    let wp = rc.get(&["Containments", cont], "wallpaperplugin").unwrap_or("org.kde.image");
    let wkey = |plugin: &str, key: &str| rc.get(&["Containments", cont, "Wallpaper", plugin, "General"], key).map(str::to_owned);
    let file = |s: String| PathBuf::from(s.strip_prefix("file://").unwrap_or(&s));
    let fill = |mode: Option<String>| match mode.as_deref() {
        Some("0") => Fill::Stretch,
        Some("1") => Fill::Contain,
        Some("3") => Fill::Tile,
        Some("6") => Fill::Center,
        _ => Fill::Cover,
    };
    let image = wkey("org.kde.image", "Image").map(file);
    cfg.desktop.wallpaper = match wp {
        "local.deskloop.live" | "local.deskloop" => Wallpaper::Deskloop { fallback: image, fill: fill(wkey(wp, "FillMode")) },
        "org.kde.color" => Wallpaper::Color { color: wkey(wp, "Color").and_then(|c| Color::from_kde(&c)).unwrap_or(Color::BLACK) },
        "org.kde.image" | "org.kde.slideshow" => match image {
            Some(path) => Wallpaper::Image { path, fill: fill(wkey(wp, "FillMode")) },
            None => Wallpaper::Color { color: Color::BLACK },
        },
        other => match wkey(other, "Image").map(file).or(image) {
            Some(path) => {
                notes.push(format!("wallpaper plugin {other} is shown as its still image"));
                Wallpaper::Image { path, fill: Fill::Cover }
            }
            None => {
                notes.push(format!("wallpaper plugin {other} has no Caelum equivalent; using black"));
                Wallpaper::Color { color: Color::BLACK }
            }
        },
    };
    let icons = &mut cfg.desktop.icons;
    icons.enabled = plugin == "org.kde.plasma.folder";
    let general = |k: &str| rc.get(&["Containments", cont, "General"], k);
    if let Some(i) = general("iconSize").and_then(|s| s.parse::<usize>().ok()) {
        icons.icon_size = ICON_SIZES[i.min(ICON_SIZES.len() - 1)];
    }
    if let Some(url) = general("url").and_then(|u| u.strip_prefix("file://")) {
        icons.directory = PathBuf::from(url);
    }
    // positions: {"WxH": [rows, columns, url, row, column, url, row, column, ...]}
    let Some(Json::Object(by_res)) = general("positions").and_then(|p| serde_json::from_str::<Json>(p).ok()) else { return };
    let Some(list) = by_res.values().filter_map(Json::as_array).max_by_key(|l| l.len()) else { return };
    for t in list.get(2..).unwrap_or_default().chunks_exact(3) {
        let (Some(url), Some(row), Some(col)) = (t[0].as_str(), t[1].as_str().and_then(|s| s.parse().ok()), t[2].as_str().and_then(|s| s.parse().ok())) else {
            continue;
        };
        let name = url.strip_prefix("desktop:/").unwrap_or(url);
        icons.positions.insert(name.to_owned(), [col, row]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("caelum-import-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(d.join("config/kdedefaults")).unwrap();
        std::fs::create_dir_all(d.join("data")).unwrap();
        d
    }

    /// Launchers bound by desktop files: their keys unless `[services]`
    /// changed them; a service type and hidden files bind nothing.
    #[test]
    fn imports_desktop_file_launchers() {
        let d = tmp("services");
        let dir = d.join("data/kglobalaccel");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("org.kde.konsole.desktop"),
            "[Desktop Entry]\nName=Konsole\nX-KDE-Shortcuts=Ctrl+Alt+T\nActions=NewWindow;\n[Desktop Action NewWindow]\nName=New Window\nExec=konsole\n",
        )
        .unwrap();
        std::fs::write(dir.join("org.kde.spectacle.desktop"), "[Desktop Entry]\nName=Spectacle\nX-KDE-Shortcuts=Print,Meta+Shift+S\nActions=Region;\n[Desktop Action Region]\nName=Region\nX-KDE-Shortcuts=Meta+Shift+Print\n").unwrap();
        std::fs::write(dir.join("org.kde.kscreen.desktop"), "[Desktop Entry]\nName=KScreen\nX-KDE-GlobalShortcutType=Service\nX-KDE-Shortcuts=Display,Meta+P\n").unwrap();
        std::fs::write(dir.join("hidden.desktop"), "[Desktop Entry]\nName=H\nNoDisplay=true\nX-KDE-Shortcuts=Meta+H\n").unwrap();
        std::fs::write(dir.join("org.kde.krunner.desktop"), "[Desktop Entry]\nName=KRunner\nX-KDE-Shortcuts=Alt+Space,Alt+F2,Search\nActions=RunClipboard\n[Desktop Action RunClipboard]\nName=Run\nExec=krunner -c\nX-KDE-Shortcuts=Alt+Shift+F2\n").unwrap();
        std::fs::write(d.join("config/kglobalshortcutsrc"), "[services][org.kde.spectacle.desktop]\n_launch=Meta+Print\n").unwrap();
        let src = Sources { home: d.clone(), config_home: d.join("config"), data_home: d.join("data") };
        let found = kde_services(&src);
        assert_eq!(found.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["org.kde.konsole.desktop", "org.kde.krunner.desktop", "org.kde.kscreen.desktop", "org.kde.spectacle.desktop"]);
        assert_eq!(found[3].actions, [("Region".to_owned(), "Region".to_owned(), vec!["Meta+Shift+Print".to_owned()])]);
        assert_eq!(found[2].launch, None);
        let config = import(&src).config;
        let launch = |id: &str| config.shortcuts.iter().filter(|s| s.action == Action::Launch { desktop_id: id.into() }).map(|s| (s.keys.clone(), s.kde.clone())).collect::<Vec<_>>();
        assert_eq!(launch("org.kde.konsole.desktop"), [(vec!["Ctrl+Alt+t".to_owned()], Some("org.kde.konsole.desktop/_launch".to_owned()))]);
        assert_eq!(launch("org.kde.spectacle.desktop"), [(vec!["Super+Print".to_owned()], Some("org.kde.spectacle.desktop/_launch".to_owned()))]);
        assert!(launch("org.kde.kscreen.desktop").is_empty());
        assert!(launch("hidden.desktop").is_empty());
        // KRunner's keys open Caelum's launcher; Spectacle's region action
        // stays with caelum-kglobalaccel, which runs its command.
        let bound = |a: Action| config.shortcuts.iter().filter(|s| s.action == a).map(|s| (s.keys.clone(), s.kde.clone().unwrap_or_default())).collect::<Vec<_>>();
        assert_eq!(bound(Action::ToggleLauncher), [(vec!["Alt+space".to_owned(), "Alt+F2".to_owned(), "XF86Search".to_owned()], "org.kde.krunner.desktop/_launch".to_owned())]);
        assert_eq!(bound(Action::SearchClipboard), [(vec!["Alt+Shift+F2".to_owned()], "org.kde.krunner.desktop/RunClipboard".to_owned())]);
        assert!(!config.shortcuts.iter().any(|s| s.kde.as_deref() == Some("org.kde.spectacle.desktop/Region")));
        // `none` in `[services]` takes a default away, as in kglobalacceld.
        std::fs::write(d.join("config/kglobalshortcutsrc"), "[services][org.kde.krunner.desktop]\nRunClipboard=none\n").unwrap();
        let config = import(&src).config;
        assert!(!config.shortcuts.iter().any(|s| s.action == Action::SearchClipboard));
        assert!(config.shortcuts.iter().any(|s| s.action == Action::ToggleLauncher));
    }

    #[test]
    fn imports_the_switcher_settings() {
        let d = tmp("tabbox");
        let c = d.join("config");
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        // No [TabBox] (the user's kwinrc): KWin's defaults.
        assert_eq!(import(&src).config.windows.switcher, Switcher::default());
        std::fs::write(
            c.join("kwinrc"),
            "[TabBox]\nDelayTime=0\nDesktopMode=0\nMinimizedMode=1\nApplicationsMode=1\nMultiScreenMode=1\n\
             SwitchingMode=1\nOrderMinimizedMode=1\nShowTabBox=false\nHighlightWindows=false\nShowOutline=false\n\
             LayoutName=compact\nShowDesktopMode=1\n",
        )
        .unwrap();
        let s = import(&src).config.windows.switcher;
        assert_eq!(
            s,
            Switcher {
                layout: "compact".into(),
                delay_ms: 0,
                show: false,
                highlight_windows: false,
                show_outline: false,
                desktops: SwitcherFilter::All,
                screens: SwitcherFilter::Current,
                minimized: SwitcherMinimized::Exclude,
                applications: SwitcherApplications::OnePerApplication,
                minimized_last: true,
                stacking_order: true,
                show_desktop: true,
            }
        );
    }

    #[test]
    fn imports_the_animation_speed() {
        let d = tmp("animspeed");
        let c = d.join("config");
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        // Unset (the user's files): KWin's default 1.
        assert_eq!(import(&src).config.windows.animation_factor, 1.0);
        std::fs::write(c.join("kdeglobals"), "[KDE]\nAnimationDurationFactor=0.5\n").unwrap();
        assert_eq!(import(&src).config.windows.animation_factor, 0.5);
        // kwinrc is cascaded over kdeglobals.
        std::fs::write(c.join("kwinrc"), "[KDE]\nAnimationDurationFactor=0\n").unwrap();
        assert_eq!(import(&src).config.windows.animation_factor, 0.0);
    }

    #[test]
    fn imports_the_greeter() {
        let mut cfg = Config::default();
        let mut notes = Vec::new();
        lock(&Cascade(vec![KConfig::parse("[Daemon]\nAutolock=false\nTimeout=0\n")]), &mut cfg, &mut notes);
        assert_eq!(cfg.lock, crate::Lock::default(), "an untouched greeter keeps Plasma's defaults");
        let rc = "[Greeter]\nWallpaperPlugin=org.kde.image\n\
                  [Greeter][Wallpaper][org.kde.image][General]\nImage=file:///home/u/Pictures/a b.png\nFillMode=1\n\
                  [Greeter][LnF][General]\nalwaysShowClock=false\nshowMediaControls=false\n";
        lock(&Cascade(vec![KConfig::parse(rc)]), &mut cfg, &mut notes);
        assert_eq!(cfg.lock.wallpaper.as_deref(), Some(Path::new("/home/u/Pictures/a b.png")));
        assert_eq!(cfg.lock.fill, Fill::Contain);
        assert!(!cfg.lock.always_show_clock && !cfg.lock.show_media_controls && !cfg.lock.hide_clock_when_idle);
        assert!(notes.is_empty());
        let old: Config = toml::from_str("[idle]\nlock_before_sleep = true\n").unwrap();
        assert_eq!(old.lock, crate::Lock::default(), "a config written before [lock] existed reads the defaults");
        assert_eq!(old.idle.lock_grace_seconds, 5, "and Plasma's grace");
    }

    /// kscreenlockerrc's `[Daemon]`, as `KSldApp` reads it.
    #[test]
    fn imports_idle_lock() {
        let idle = |rc: &str| {
            let mut cfg = Config::default();
            idle(&Cascade(vec![KConfig::parse(rc)]), &Cascade(Vec::new()), &mut cfg);
            cfg.idle
        };
        // The user's file: no idle lock; Plasma's defaults for the rest.
        let owner = idle("[Daemon]\nAutolock=false\nTimeout=0\n");
        assert_eq!((owner.lock_after_minutes, owner.lock_grace_seconds, owner.lock_before_sleep), (None, 5, true));
        // Nothing set: Autolock after 5 minutes.
        assert_eq!(idle("").lock_after_minutes, Some(5));
        // Timeout is a Double: half a minute still locks, after the first whole minute.
        assert_eq!(idle("[Daemon]\nTimeout=0.5\n").lock_after_minutes, Some(1));
        assert_eq!(idle("[Daemon]\nTimeout=0\n").lock_after_minutes, None);
        let set = idle("[Daemon]\nTimeout=10\nLockGrace=30\nLockOnResume=false\n");
        assert_eq!((set.lock_after_minutes, set.lock_grace_seconds, set.lock_before_sleep), (Some(10), 30, false));
        assert_eq!(idle("[Daemon]\nLockGrace=0\n").lock_grace_seconds, 0);
        assert_eq!(idle("[Daemon]\nLockGrace=-3\n").lock_grace_seconds, 0);
    }

    /// Plasma shows Switch User unless kdeglobals restricts `start_new_session`.
    #[test]
    fn switch_user_follows_the_action_restriction() {
        let allowed = |rc: &str| authorized(&Cascade(vec![KConfig::parse(rc)]), "start_new_session");
        assert!(allowed(""));
        assert!(allowed("[KDE Action Restrictions]\naction/lock_screen=false\n"));
        assert!(!allowed("[KDE Action Restrictions]\naction/start_new_session=false\n"));
    }

    /// The title bar takes the Header set over `[WM]`, as KWin's default
    /// decoration palette does; without either the defaults stay.
    #[test]
    fn imports_title_bar_from_the_header_set() {
        let d = tmp("titlebar");
        let c = d.join("config");
        std::fs::write(
            c.join("kdeglobals"),
            "[Colors:Header]\nBackgroundNormal=41,44,48\nForegroundNormal=252,252,252\n\
             [Colors:Header][Inactive]\nBackgroundNormal=32,35,38\nForegroundNormal=252,252,252\n\
             [WM]\nactiveBackground=39,44,49\ninactiveBackground=32,36,40\ninactiveForeground=161,169,177\n",
        )
        .unwrap();
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        let t = import(&src).config.theme;
        assert_eq!((t.titlebar_active, t.titlebar_inactive), (Color::rgb(41, 44, 48), Color::rgb(32, 35, 38)));
        assert_eq!(t.titlebar_text_inactive, Color::rgb(252, 252, 252));
        std::fs::write(c.join("kdeglobals"), "[General]\nfont=Inter,11\n").unwrap();
        assert_eq!(import(&src).config.theme.titlebar_active, crate::Theme::default().titlebar_active);
    }

    #[test]
    fn imports_a_panel() {
        let d = tmp("panel");
        let c = d.join("config");
        std::fs::write(c.join("kdeglobals"), "[General]\nAccentColor=146,110,228\nfont=Inter,11,-1,5,400,0,0,0,0,0\n[WM]\nactiveBackground=39,44,49\n").unwrap();
        std::fs::write(c.join("kdedefaults/kdeglobals"), "[Icons]\nTheme=breeze-dark\n").unwrap();
        std::fs::write(c.join("plasmashellrc"), "[PlasmaViews][Panel 28][Defaults]\nthickness=46\n").unwrap();
        std::fs::write(c.join("plasmaparc"), "[General]\nRaiseMaximumVolume=true\nAudioFeedback=false\n").unwrap();
        std::fs::write(
            c.join("plasma-org.kde.plasma.desktop-appletsrc"),
            "[Containments][28]\nlocation=4\nplugin=org.kde.panel\n\
             [Containments][28][Applets][29]\nplugin=org.kde.plasma.kickoff\n\
             [Containments][28][Applets][30]\nplugin=org.kde.plasma.digitalclock\n\
             [Containments][28][Applets][31]\nplugin=org.kde.plasma.systemtray\n\
             [Containments][28][Applets][31][Applets][40]\nplugin=org.kde.plasma.volume\n\
             [Containments][28][Applets][31][Applets][41]\nplugin=org.kde.plasma.devicenotifier\n\
             [Containments][28][Applets][31][Applets][41][Configuration][General]\npopupOnNewDevice=false\n\
             [Containments][28][Applets][31][General]\nhiddenItems=org.kde.plasma.volume\nshownItems=Some SNI\n\
             [Containments][28][Applets][32]\nplugin=luisbocanegra.panel.colorizer\n\
             [Containments][28][Applets][32][Configuration][General]\nglobalSettings={\"panel\":{\"normal\":{\"enabled\":true,\"backgroundColor\":{\"enabled\":true,\"alpha\":1,\"sourceType\":0,\"custom\":\"#000000\"}}}}\n\
             [Containments][28][Applets][33]\nplugin=org.example.unknown\n\
             [Containments][28][General]\nAppletOrder=30;29;31;32;33\n\
             [Containments][86]\nlastScreen=0\nplugin=org.kde.plasma.folder\nwallpaperplugin=org.kde.color\n\
             [Containments][86][General]\niconSize=2\npositions={\"1920x1080\":[\"10\",\"20\",\"desktop:/a.desktop\",\"1\",\"6\"]}\n\
             [Containments][86][Wallpaper][org.kde.color][General]\nColor=1,2,3\n",
        )
        .unwrap();
        std::fs::write(
            c.join("kglobalshortcutsrc"),
            "[kwin]\nWindow Close=Alt+F4,Alt+F4,Close Window\nOverview=none,Meta+W,Overview\n[services][org.kde.dolphin.desktop]\n_launch=Meta+E\n",
        )
        .unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let Imported { config, notes } = import(&src);
        assert_eq!(config.theme.accent, Color::rgb(146, 110, 228));
        assert_eq!(config.theme.font, "Inter");
        assert_eq!(config.theme.icon_theme, "breeze-dark");
        let p = &config.panels[0];
        assert_eq!((p.edge, p.thickness, p.background), (Edge::Bottom, 46, Color::BLACK));
        let kinds: Vec<&str> = p.widgets.iter().map(|w| w.kind.as_str()).collect();
        assert_eq!(kinds, ["clock", "launcher", "system_tray"]);
        let tray = &p.widgets[2].options;
        assert_eq!(tray["items"].as_array().unwrap()[0].as_str(), Some("volume"));
        assert_eq!(tray["hidden"].as_array().unwrap()[0].as_str(), Some("volume"));
        assert_eq!(tray["shown"].as_array().unwrap()[0].as_str(), Some("Some SNI"));
        assert_eq!(tray["volume"].as_table().unwrap().get("raise_maximum").and_then(|v| v.as_bool()), Some(true));
        assert!(!tray["volume"].as_table().unwrap().contains_key("step"));
        assert_eq!(tray["volume"].as_table().unwrap().get("audio_feedback").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(tray["items"].as_array().unwrap()[1].as_str(), Some("devices"));
        assert_eq!(tray["devices"].as_table().unwrap().get("popup_on_new_device").and_then(|v| v.as_bool()), Some(false));
        assert!(notes.iter().any(|n| n.contains("org.example.unknown")), "{notes:?}");
        assert_eq!(config.desktop.wallpaper, Wallpaper::Color { color: Color::rgb(1, 2, 3) });
        assert_eq!(config.desktop.icons.icon_size, 48);
        assert_eq!(config.desktop.icons.positions["a.desktop"], [6, 1]);
        assert!(config.shortcuts.contains(&Shortcut { keys: vec!["Alt+F4".into()], action: Action::CloseWindow, kde: Some("kwin/Window Close".into()) }));
        assert!(config.shortcuts.contains(&Shortcut { keys: vec!["Super+e".into()], action: Action::Launch { desktop_id: "org.kde.dolphin.desktop".into() }, kde: Some("org.kde.dolphin.desktop/_launch".into()) }));
        assert!(!config.shortcuts.iter().any(|s| s.action == Action::Overview));
        // The result survives a TOML round trip.
        assert_eq!(Config::from_toml(&config.to_toml().unwrap()).unwrap(), config);
    }

    /// What cannot come across says so: a sensor face Caelum does not
    /// draw, and widgets on the desktop.
    #[test]
    fn notes_unknown_faces_and_desktop_widgets() {
        let d = tmp("faces");
        let c = d.join("config");
        std::fs::write(
            c.join("plasma-org.kde.plasma.desktop-appletsrc"),
            "[Containments][28]\nlocation=4\nplugin=org.kde.panel\n\
             [Containments][28][Applets][29]\nplugin=org.kde.plasma.systemmonitor.cpucore\n\
             [Containments][28][Applets][29][Configuration][Appearance]\nchartFace=org.kde.abyss.gauge\n\
             [Containments][28][Applets][30]\nplugin=org.kde.plasma.systemmonitor.memory\n\
             [Containments][28][Applets][30][Configuration][Appearance]\nchartFace=org.kde.ksysguard.piechart\n\
             [Containments][86]\nlastScreen=0\nplugin=org.kde.plasma.folder\n\
             [Containments][86][Applets][90]\nplugin=org.kde.plasma.systemmonitor\n\
             [Containments][86][Applets][91]\nplugin=org.kde.plasma.notes\n",
        )
        .unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let Imported { config, notes } = import(&src);
        let faces: Vec<&str> = config.panels[0].widgets.iter().filter_map(|w| w.options.get("face")?.as_str()).collect();
        assert_eq!(faces, ["line", "pie"]);
        assert!(notes.iter().any(|n| n.contains("org.kde.abyss.gauge") && n.contains("line chart")), "{notes:?}");
        assert!(!notes.iter().any(|n| n.contains("piechart")), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.starts_with("2 desktop widgets") && n.contains("org.kde.plasma.systemmonitor") && n.contains("org.kde.plasma.notes")),
            "{notes:?}"
        );
    }

    /// The 21 entries the importer used to leave out of the user's
    /// `kglobalshortcutsrc`, now each with an action.
    #[test]
    fn imports_the_former_gaps() {
        let d = tmp("gaps");
        let c = d.join("config");
        std::fs::write(
            c.join("kglobalshortcutsrc"),
            "[kwin]\nEdit Tiles=Meta+T,Meta+T,Toggle Tiles Editor\n\
             Window Quick Tile Bottom=Meta+Down,Meta+Down,Quick Tile Window to the Bottom\n\
             Window Quick Tile Top=Meta+Up,Meta+Up,Quick Tile Window to the Top\n\
             disableInputCapture=Meta+Shift+Esc,Meta+Shift+Esc,Disable Active Input Capture\n\
             [org_kde_powerdevil]\nDecrease Keyboard Brightness=Keyboard Brightness Down,Keyboard Brightness Down,x\n\
             Increase Keyboard Brightness=Keyboard Brightness Up,Keyboard Brightness Up,x\n\
             Toggle Keyboard Backlight=Keyboard Light On/Off,Keyboard Light On/Off,x\n\
             powerProfile=Battery\tMeta+B,Battery\tMeta+B,Switch Power Profile\n\
             [plasmashell]\nactivate task manager entry 1=Meta+1,Meta+1,x\nactivate task manager entry 9=Meta+9,Meta+9,x\n\
             cycle-panels=Meta+Alt+P,Meta+Alt+P,x\nmanage activities=Meta+Q,Meta+Q,x\n\
             next activity=Meta+A,none,Walk through activities\nprevious activity=Meta+Shift+A,none,x\n\
             [ActivityManager]\nswitch-to-activity-3adb=none,none,Switch to activity\n",
        )
        .unwrap();
        std::fs::write(c.join("kactivitymanagerdrc"), "[activities]\n3adb=Default\n77ff=Work\n[activities-icons]\n77ff=folder-work\n").unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let Imported { config, notes } = import(&src);
        let bound = |keys: &[&str], action: Action| {
            assert!(
                config.shortcuts.iter().any(|s| s.keys.iter().eq(keys.iter()) && s.action == action && s.kde.is_some()),
                "{keys:?} {action:?}"
            )
        };
        bound(&["Super+t"], Action::EditTiles);
        bound(&["Super+Down"], Action::QuickTile { edge: Direction::Down });
        bound(&["Super+Up"], Action::QuickTile { edge: Direction::Up });
        bound(&["Super+Shift+Escape"], Action::ReleaseInputCapture);
        bound(&["XF86KbdBrightnessDown"], Action::KeyboardBrightnessDown);
        bound(&["XF86KbdBrightnessUp"], Action::KeyboardBrightnessUp);
        bound(&["XF86KbdLightOnOff"], Action::KeyboardBacklightToggle);
        bound(&["XF86Battery", "Super+b"], Action::CyclePowerProfile);
        bound(&["Super+1"], Action::ActivateTaskEntry { index: 0 });
        bound(&["Super+9"], Action::ActivateTaskEntry { index: 8 });
        bound(&["Super+Alt+p"], Action::CyclePanelFocus);
        bound(&["Super+q"], Action::ToggleActivityManager);
        bound(&["Super+a"], Action::WalkActivities { reverse: false });
        bound(&["Super+Shift+a"], Action::WalkActivities { reverse: true });
        assert!(!notes.iter().any(|n| n.contains("no Caelum equivalent")), "{notes:?}");
        let names: Vec<&str> = config.windows.activities.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Default", "Work"]);
        assert_eq!(config.windows.activities[1].icon, "folder-work");
        assert_eq!(config.windows.activities[0].icon, "activities");
        assert_eq!(Config::from_toml(&config.to_toml().unwrap()).unwrap(), config);
    }

    #[test]
    fn unknown_shortcuts_are_named_in_the_note() {
        let d = tmp("unknown");
        let c = d.join("config");
        std::fs::write(c.join("kglobalshortcutsrc"), "[kwin]\nSomething New=Meta+F12,none,x\n").unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let notes = import(&src).notes;
        assert!(notes.iter().any(|n| n.starts_with("1 Plasma shortcuts") && n.ends_with("kwin Something New")), "{notes:?}");
    }

    #[test]
    fn kwin_tile_trees() {
        let cols: Json = serde_json::from_str(r#"{"layoutDirection":"horizontal","tiles":[{"width":0.25},{"width":0.5},{"width":0.25}]}"#).unwrap();
        let t = kwin_tiles(&cols, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(t.as_columns(), Some(vec![0.25, 0.5, 0.25]));
        // KWin's "2 columns, split" preset: the second column holds two rows;
        // KWin's heights are fractions of the output, Caelum's of the column.
        let nested: Json = serde_json::from_str(
            r#"{"layoutDirection":"horizontal","tiles":[{"width":0.4},{"width":0.6,"layoutDirection":"vertical","tiles":[{"height":0.5},{"height":0.5}]}]}"#,
        )
        .unwrap();
        let t = kwin_tiles(&nested, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(t.as_columns(), None);
        assert_eq!(t.leaf_count(), 3);
        assert_eq!(t.children[1].direction, TileDirection::Vertical);
        assert!((t.children[1].size - 0.6).abs() < 1e-12);
        assert!((t.children[1].children[0].size - 0.5).abs() < 1e-12);
        let floating: Json = serde_json::from_str(
            r#"{"layoutDirection":"floating","tiles":[{"x":0.1,"y":0.2,"width":0.3,"height":0.4}]}"#,
        )
        .unwrap();
        let t = kwin_tiles(&floating, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(t.children[0].rect, Some([0.1, 0.2, 0.3, 0.4]));
    }

    #[test]
    fn tile_layouts_per_desktop_and_output() {
        let d = tmp("tile-sets");
        let c = d.join("config");
        let cols = r#"{"layoutDirection":"horizontal","tiles":[{"width":0.25},{"width":0.5},{"width":0.25}]}"#;
        let two = r#"{"layoutDirection":"horizontal","tiles":[{"width":0.5},{"width":0.5}]}"#;
        std::fs::write(
            c.join("kwinrc"),
            format!(
                "[Desktops]\nId_1=d1\nId_2=d2\nNumber=2\n\n\
                 [Tiling][gone][u1]\npadding=4\ntiles={cols}\n\n\
                 [Tiling][d1][u1]\npadding=4\ntiles={cols}\n\n\
                 [Tiling][d2][u1]\npadding=4\ntiles={two}\n\n\
                 [Tiling][d2][u2]\npadding=8\ntiles={cols}\n\n\
                 [Tiling][d2][u3]\npadding=4\ntiles={two}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            c.join("kwinoutputconfig.json"),
            r#"[{"name":"outputs","data":[{"uuid":"u1","connectorName":"DP-3"},{"uuid":"u2","connectorName":"HDMI-A-1"}]}]"#,
        )
        .unwrap();
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        let w = import(&src).config.windows;
        assert_eq!((w.tile_tree(), w.tile_padding), (TileNode::columns(&[0.25, 0.5, 0.25]), 4));
        // The second desktop differs on both outputs: by layout, by
        // padding. The removed desktop and the unknown output are left out.
        let sets: Vec<_> = w.tile_sets.iter().map(|s| (s.desktop, s.output.as_str(), s.tiles.leaf_count(), s.padding)).collect();
        assert_eq!(sets, [(1, "DP-3", 2, Some(4)), (1, "HDMI-A-1", 3, Some(8))]);
        assert_eq!(w.tile_set_on(1, "DP-3").0, TileNode::columns(&[0.5, 0.5]));
        assert_eq!(w.tile_set_on(1, "HDMI-A-1").1, 8);
        assert_eq!(w.tile_set_on(0, "DP-3"), (w.tile_tree(), 4));
        // Read back from the written file.
        let back = crate::Config::from_toml(&import(&src).config.to_toml().unwrap()).unwrap();
        assert_eq!(back.windows.tile_sets, w.tile_sets);
    }

    #[test]
    fn imports_allow_tearing() {
        let d = tmp("tearing");
        let c = d.join("config");
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        assert!(import(&src).config.windows.allow_tearing);
        std::fs::write(c.join("kwinrc"), "[Compositing]\nAllowTearing=false\n").unwrap();
        assert!(!import(&src).config.windows.allow_tearing);
    }

    #[test]
    fn screen_edges_from_kwinrc() {
        let d = tmp("edges");
        let c = d.join("config");
        std::fs::write(
            c.join("kwinrc"),
            "[Windows]\nElectricBorderDelay=150\nElectricBorderCooldown=500\n\n\
             [ElectricBorders]\nBottomRight=ShowDesktop\nTop=none\n\n\
             [Effect-overview]\nBorderActivate=9\n\n\
             [Effect-windowview]\nBorderActivateAll=2\nBorderActivateClass=9\n",
        )
        .unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let cfg = import(&src).config;
        let e = &cfg.screen_edges;
        assert_eq!((e.delay_ms, e.cooldown_ms, e.pushback), (150, 500, 1));
        assert!(e.overview.is_empty());
        let all = Action::PresentWindows { scope: PresentScope::AllDesktops };
        assert_eq!(
            e.actions,
            vec![
                crate::EdgeAction { edge: crate::ScreenEdge::BottomRight, action: Action::ShowDesktop },
                crate::EdgeAction { edge: crate::ScreenEdge::Right, action: all },
            ]
        );
        // Nothing set: KWin's defaults, the overview on the top-left corner.
        assert_eq!(crate::ScreenEdges::default().overview, vec![crate::ScreenEdge::TopLeft]);
    }

    /// `[Plugins] <id>Enabled` both ways (the Desktop Effects page writes
    /// the key, or removes it to go back to the default), and the
    /// effects' own settings.
    #[test]
    fn effects_follow_plugins_and_their_groups() {
        let d = tmp("effects");
        let c = d.join("config");
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        assert_eq!(import(&src).config.effects, crate::Effects::default());
        std::fs::write(
            c.join("kwinrc"),
            "[Plugins]\nsquashEnabled=false\nscaleEnabled=off\nblurEnabled=true\nslideEnabled=maybe\nwindowviewEnabled=0\n\n\
             [Effect-scale]\nDuration=300\nInScale=0.5\nOutScale=nope\n\n\
             [Effect-slide]\nHorizontalGap=0\nSlideBackground=false\n\n\
             [Effect-slidingpopups]\nSlideInTime=-5\nSlideOutTime=120\n\n\
             [Effect-kscreen]\nDuration=999\n\n[Effect-Kscreen]\nDuration=400\n\n\
             [Effect-blur]\nBlurStrength=40\nNoiseStrength=0\n\n\
             [Effect-zoom]\nZoomFactor=0.01\n\n[Effect-login]\nFadeToBlack=true\n",
        )
        .unwrap();
        let fx = import(&src).config.effects;
        assert!(!fx.squash && !fx.scale.enabled && !fx.windowview.enabled);
        // A value KConfig reads as nothing keeps the default.
        assert!(fx.blur.enabled && fx.slide.enabled);
        assert_eq!((fx.scale.duration_ms, fx.scale.in_scale, fx.scale.out_scale), (300, 0.5, 0.8));
        assert_eq!((fx.slide.horizontal_gap, fx.slide.vertical_gap, fx.slide.slide_background), (0, 20, false));
        assert_eq!((fx.slidingpopups.in_ms, fx.slidingpopups.out_ms), (0, 120));
        assert_eq!(fx.kscreen.duration_ms, 400);
        assert_eq!((fx.blur.strength, fx.blur.noise, fx.blur.saturation), (15, 0, 150));
        assert_eq!(fx.zoom.factor, 0.1);
        assert!(fx.login.fade_to_black);
        // Back to the defaults: the keys removed.
        std::fs::write(c.join("kwinrc"), "[Plugins]\n").unwrap();
        assert_eq!(import(&src).config.effects, crate::Effects::default());
        // klaunchrc picks the startup feedback, in KWin's order.
        use crate::StartupFeedbackStyle as S;
        let style = |text: &str| {
            std::fs::write(c.join("klaunchrc"), text).unwrap();
            let f = import(&src).config.effects.startupfeedback;
            (f.style, f.timeout_s)
        };
        assert_eq!(style("[BusyCursorSettings]\nTimeout=9\n"), (S::Bouncing, 9));
        assert_eq!(style("[BusyCursorSettings]\nBouncing=false\nBlinking=true\n"), (S::Blinking, 5));
        assert_eq!(style("[BusyCursorSettings]\nBouncing=false\n"), (S::Passive, 5));
        assert_eq!(style("[FeedbackStyle]\nBusyCursor=false\n"), (S::None, 5));
        // The magic lamp, off by default, and the visible bell (kaccessrc).
        std::fs::write(c.join("kwinrc"), "[Plugins]\nmagiclampEnabled=true\n\n[Effect-magiclamp]\nAnimationDuration=400\n").unwrap();
        std::fs::write(c.join("kaccessrc"), "[Bell]\nVisibleBell=true\nVisibleBellColor=0,128,255\nVisibleBellPause=300\n").unwrap();
        let fx = import(&src).config.effects;
        assert!(fx.magiclamp.enabled && fx.magiclamp.duration_ms == 400);
        let b = &fx.systembell;
        assert!(b.enabled && b.visible && !b.invert);
        assert_eq!((b.color, b.pause_ms), (crate::Color::rgb(0, 128, 255), 300));
        std::fs::write(c.join("kaccessrc"), "[Bell]\nVisibleBellInvert=true\nVisibleBellColor=#00ff00\n").unwrap();
        let b = import(&src).config.effects.systembell;
        assert!(!b.visible && b.invert && b.color == crate::Color::rgb(0, 255, 0) && b.pause_ms == 500);
    }

    /// KWin's keep and all-desktops toggles, and Breeze's keep-below button.
    #[test]
    fn keep_toggles_and_buttons() {
        let a = |n| shortcut_action("kwin", n);
        assert_eq!(a("Window Above Other Windows"), Some(Action::ToggleKeepAbove));
        assert_eq!(a("Window Below Other Windows"), Some(Action::ToggleKeepBelow));
        assert_eq!(a("Window On All Desktops"), Some(Action::ToggleOnAllDesktops));
        assert_eq!(buttons("MBFL"), [TitleButton::Menu, TitleButton::KeepBelow, TitleButton::KeepAbove]);
        assert_eq!(buttons("MSE"), [TitleButton::Menu, TitleButton::OnAllDesktops, TitleButton::ExcludeFromCapture]);
        assert_eq!(a("Window No Border"), Some(Action::ToggleNoBorder));
        assert_eq!(a("Window Exclude From Screenshots and Screen Recordings"), Some(Action::ToggleExcludeFromCapture));
        assert_eq!(a("Setup Window Shortcut"), Some(Action::SetupWindowShortcut));
        assert_eq!(a("Window to Screen 0"), Some(Action::WindowToScreen { index: 0 }));
        assert_eq!(a("Window to Screen 7"), Some(Action::WindowToScreen { index: 7 }));
        assert_eq!(a("Window to Screen x"), None);
    }

    #[test]
    fn session_shortcuts_prompt_or_act_as_in_plasma() {
        let a = |n| shortcut_action("ksmserver", n);
        assert_eq!(a("Log Out"), Some(Action::LogoutPrompt));
        assert_eq!(a("LogOut"), Some(Action::LogoutConfirm));
        assert_eq!(a("Reboot"), Some(Action::RebootConfirm));
        assert_eq!(a("Shut Down"), Some(Action::PowerOffConfirm));
        assert_eq!(shortcut_action("kwin", "Window Maximize Vertical"), Some(Action::MaximizeVertical));
        assert_eq!(shortcut_action("kwin", "Window Maximize Horizontal"), Some(Action::MaximizeHorizontal));
        assert_eq!(a("Log Out Without Confirmation"), Some(Action::Logout));
        assert_eq!(a("Reboot Without Confirmation"), Some(Action::Reboot));
        assert_eq!(a("Halt Without Confirmation"), Some(Action::PowerOff));
    }

    /// KWin's window view: "Expose" is its current-desktop mode, the other modes keep
    /// their scope.
    #[test]
    fn present_windows_shortcuts_keep_their_scope() {
        let a = |n| shortcut_action("kwin", n);
        let p = |scope| Some(Action::PresentWindows { scope });
        assert_eq!(a("Expose"), p(PresentScope::Desktop));
        assert_eq!(a("Overview"), Some(Action::Overview));
        assert_eq!(a("Grid View"), Some(Action::Grid));
        assert_eq!(a("ExposeAll"), p(PresentScope::AllDesktops));
        assert_eq!(a("ExposeClass"), p(PresentScope::App));
        assert_eq!(a("ExposeClassCurrentDesktop"), p(PresentScope::AppOnDesktop));
        let parsed: Action = serde_json::from_str(r#"{"action":"present_windows"}"#).unwrap();
        assert_eq!(parsed, Action::PresentWindows { scope: PresentScope::Desktop });
    }

    #[test]
    fn the_power_button_does_what_powerdevil_does() {
        let d = tmp("power-button");
        let c = d.join("config");
        let keys = "[org_kde_powerdevil]\nHibernate=Hibernate,Hibernate,Hibernate\nPowerDown=Power Down,Power Down,Power Down\n\
                    PowerOff=Power Off,Power Off,Power Off\nSleep=Sleep,Sleep,Suspend\n";
        std::fs::write(c.join("kglobalshortcutsrc"), keys).unwrap();
        let src = Sources { home: d.clone(), config_home: c.clone(), data_home: d.join("data") };
        let bound = |src: &Sources| -> Vec<(String, Action)> {
            let mut v: Vec<_> = import(src).config.shortcuts.into_iter().map(|s| (s.keys.join(" "), s.action)).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        // The user's powerdevilrc sets neither action: both are the prompt.
        std::fs::write(c.join("powerdevilrc"), "[AC][SuspendAndShutdown]\nAutoSuspendAction=0\n").unwrap();
        assert_eq!(
            bound(&src),
            [
                ("XF86Hibernate".into(), Action::Hibernate),
                ("XF86PowerDown".into(), Action::LogoutPrompt),
                ("XF86PowerOff".into(), Action::LogoutPrompt),
                ("XF86Sleep".into(), Action::Suspend),
            ]
        );
        let set = |button: u32, down: u32| {
            let text = format!("[AC][SuspendAndShutdown]\nPowerButtonAction={button}\nPowerDownAction={down}\n");
            std::fs::write(c.join("powerdevilrc"), text).unwrap();
            let b = bound(&src);
            let get = |k: &str| b.iter().find(|(key, _)| key == k).map(|(_, a)| a.clone());
            (get("XF86PowerOff"), get("XF86PowerDown"))
        };
        assert_eq!(set(8, 1), (Some(Action::PowerOff), Some(Action::Suspend)));
        assert_eq!(set(32, 2), (Some(Action::Lock), Some(Action::Hibernate)));
        // Nothing: the key stays unbound and no note names it.
        assert_eq!(set(0, 16), (None, Some(Action::LogoutPrompt)));
        assert!(import(&src).notes.iter().all(|n| !n.contains("PowerOff")));
        // Screen off has no Caelum action yet: unbound, and named in the note.
        assert_eq!(set(64, 16).0, None);
        assert!(import(&src).notes.iter().any(|n| n.contains("org_kde_powerdevil PowerOff")));
    }

    #[test]
    fn night_color() {
        let d = tmp("night");
        let c = d.join("config");
        std::fs::write(c.join("kwinrc"), "[NightColor]\nActive=true\nMode=Constant\nNightTemperature=900\n").unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let n = import(&src).config.night_light;
        assert_eq!(n, crate::NightLight { active: true, mode: crate::NightLightMode::Constant, day_temperature: 6500, night_temperature: 1000 });
        assert_eq!(Config::from_toml("").unwrap().night_light, crate::NightLight::default());
    }

    #[test]
    fn xwayland_input_without_prompt() {
        let d = tmp("eis");
        let c = d.join("config");
        std::fs::write(c.join("kwinrc"), "[Xwayland]\nXwaylandEisNoPromptApps=python3,xdotool\n").unwrap();
        let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
        let config = import(&src).config;
        assert!(!config.input.remote.xwayland_no_prompt);
        assert_eq!(config.input.remote.xwayland_no_prompt_apps, ["python3", "xdotool"]);
        assert_eq!(Config::from_toml(&config.to_toml().unwrap()).unwrap(), config);
        // Configs written before the field existed still load.
        assert_eq!(Config::from_toml("[input.keyboard]\nlayout = \"us\"\n").unwrap().input.remote, crate::RemoteControl::default());
        // KWin's default eavesdropping without the key.
        assert_eq!(config.input.xwayland, crate::XwaylandInput { eavesdrops: crate::Eavesdrops::Combinations, eavesdrops_mouse: false });
    }

    #[test]
    fn xwayland_eavesdrops() {
        for (value, want) in [("None", crate::Eavesdrops::None), ("Modifiers", crate::Eavesdrops::NonCharacterKeys), ("3", crate::Eavesdrops::All)] {
            let d = tmp(&format!("eaves-{value}"));
            let c = d.join("config");
            std::fs::write(c.join("kwinrc"), format!("[Xwayland]\nXwaylandEavesdrops={value}\nXwaylandEavesdropsMouse=true\n")).unwrap();
            let src = Sources { home: d.clone(), config_home: c, data_home: d.join("data") };
            let config = import(&src).config;
            assert_eq!(config.input.xwayland, crate::XwaylandInput { eavesdrops: want, eavesdrops_mouse: true });
            assert_eq!(Config::from_toml(&config.to_toml().unwrap()).unwrap(), config);
        }
    }

    #[test]
    fn cvt_mode_rate() {
        let d = tmp("outputs");
        let f = d.join("kwinoutputconfig.json");
        std::fs::write(
            &f,
            r#"[{"name":"outputs","data":[{"connectorName":"DP-3","uuid":"u-dp3","scale":1,"vrrPolicy":"Automatic","transform":"Normal","colorProfileSource":"EDID",
            "mode":{"cvt":{"clock":594270,"hdisplay":1920,"vdisplay":1080,"htotal":2040,"vtotal":1215}}},
            {"connectorName":"Virtual-0","mode":{"basic":{"width":1600,"height":1000,"refreshRate":60000}}},
            {"connectorName":"HDMI-A-1","colorProfileSource":"ICC","iccProfilePath":"/p/mon.icc","allowDdcCi":false,"brightness":0.4,"overscan":5,"rgbRange":"Limited","mode":{"basic":{"width":1920,"height":1080,"refreshRate":60000}},
            "customModes":[{"cvt":{"clock":173000,"hdisplay":1920,"hsyncStart":2048,"hsyncEnd":2248,"htotal":2576,"hskew":0,"vdisplay":1080,"vsyncStart":1083,"vsyncEnd":1088,"vtotal":1120,"vscan":1,"flags":6},"flags":1},
            {"basic":{"width":1920,"height":1080,"refreshRate":60000},"flags":3},{"width":1280,"height":800,"refreshRate":75000,"flags":1}]}]},
            {"name":"setups","data":[{"lidClosed":false,"outputs":[{"enabled":true,"outputIndex":0,"position":{"x":0,"y":0},"priority":2},
            {"enabled":true,"outputIndex":2,"position":{"x":1920,"y":0},"priority":1,"replicationSource":"u-dp3"}]}]}]"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        outputs(&f, &mut cfg);
        assert_eq!(cfg.outputs.len(), 2);
        assert_eq!(cfg.outputs[0].mode.as_deref(), Some("1920x1080@239.76"));
        assert_eq!(cfg.outputs[0].position, Some([0, 0]));
        assert_eq!(cfg.outputs[0].color_profile, ColorProfile::Edid);
        // `allowDdcCi`: absent means allowed; false is kept.
        assert!(cfg.outputs[0].allow_ddc_ci);
        assert_eq!(cfg.outputs[1].name, "HDMI-A-1");
        assert!(!cfg.outputs[1].allow_ddc_ci);
        // The setup's priorities: HDMI-A-1 is the primary screen.
        assert_eq!((cfg.outputs[0].priority, cfg.outputs[1].priority), (Some(2), Some(1)));
        assert_eq!((cfg.outputs[0].brightness, cfg.outputs[1].brightness), (1.0, 0.4));
        // Custom modes: CVT timings kept, sizes and rates made into CVT
        // timings (libxcvt's), the second with reduced blanking.
        assert_eq!(
            cfg.outputs[1].custom_modes,
            [
                "173.00 1920 2048 2248 2576 1080 1083 1088 1120 -hsync +vsync",
                "138.50 1920 1968 2000 2080 1080 1083 1088 1111 +hsync -vsync",
                "106.50 1280 1360 1488 1696 800 803 809 838 -hsync +vsync",
            ]
        );
        assert!(cfg.outputs[0].custom_modes.is_empty());
        assert_eq!((cfg.outputs[1].overscan, cfg.outputs[1].rgb_range), (5, RgbRange::Limited));
        assert_eq!((cfg.outputs[0].overscan, cfg.outputs[0].rgb_range), (0, RgbRange::Automatic));
        assert_eq!(
            (cfg.outputs[1].color_profile, cfg.outputs[1].icc_profile.as_deref()),
            (ColorProfile::Icc, Some("/p/mon.icc"))
        );
        assert_eq!(cfg.outputs[0].icc_profile, None);
        // HDMI-A-1 mirrors DP-3 (by uuid in the setup).
        assert_eq!((cfg.outputs[0].mirror.as_deref(), cfg.outputs[1].mirror.as_deref()), (None, Some("DP-3")));
        assert_eq!(cfg.outputs[1].custom_timings().len(), 3);
        assert_eq!(Config::from_toml(&cfg.to_toml().unwrap()).unwrap(), cfg);
        // Configs written before the field existed still allow DDC/CI.
        let old = Config::from_toml("[[output]]\nname = \"DP-3\"\n").unwrap();
        assert!(old.outputs[0].allow_ddc_ci);
        assert_eq!((old.outputs[0].priority, old.outputs[0].brightness), (None, 1.0));
    }
}
