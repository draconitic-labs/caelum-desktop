//! The shell as one wisp app: every panel, popup and catcher is a window of
//! it, and every widget's messages pass through [`Shell::update`].

use crate::desktop::Desktop;
#[cfg(not(target_os = "wasi"))]
use crate::ipc::IpcSource;
use crate::ipc::Outbox;
use crate::osd::Osd;
use crate::popup::{Probe, catcher_options, popup_options};
use crate::sensors::schedule::now_ms;
use crate::sensors::{Need, SensorHub};
use crate::widget::{Context, Effects, Msg, PopupOp, ViewCx, Widget, WidgetCx, timed};
use caelum_config::{Action, Config, Edge, Panel};
use caelum_ipc::Event;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

struct PanelState {
    config: Panel,
    window: Option<WindowId>,
    /// Where the panel's content was last painted: its size is the panel's.
    rect: Rc<Cell<Rect>>,
}

struct Slot {
    panel: usize,
    widget: Box<dyn Widget>,
    need: Option<Need>,
    rect: Rc<Cell<Rect>>,
}

struct OsdState {
    window: WindowId,
    osd: Osd,
    size: (f32, f32),
    /// The change that armed the current timeout.
    generation: u64,
}

struct OpenPopup {
    slot: usize,
    catcher: WindowId,
    window: WindowId,
}

/// A panel's tooltip being shown (`crate::tooltip`): its strip window, the
/// panel, what it says and where along the panel its item's centre is.
struct ShownTip {
    window: WindowId,
    panel: usize,
    tip: wisp::ui::Tooltip,
    centre: f32,
}

/// The shell. Build it with [`Shell::new`] and run it with
/// [`wisp::run_until_quit`].
pub struct Shell {
    config: Config,
    panels: Vec<PanelState>,
    slots: Vec<Slot>,
    desktop: Desktop,
    hub: SensorHub,
    /// Bumped whenever the hub starts or stops, so a timer armed before
    /// then is recognised as stale and ignored.
    hub_gen: u64,
    outbox: Outbox,
    socket: Option<PathBuf>,
    popup: Option<OpenPopup>,
    /// Surfaces widgets opened besides popups, with their slots.
    surfaces: Vec<(WindowId, usize)>,
    osd: Option<OsdState>,
    osd_gen: u64,
    wm: crate::wm::WmUi,
    /// The outputs wisp knows by name; a surface asked for on another
    /// output goes on any output instead of failing to open.
    outputs: Vec<String>,
    theme: wisp::ui::Theme,
    /// Whether to put up the wallpaper (`with_desktop`), and its state.
    desktop_surfaces: bool,
    wall: crate::wallpaper::Wall,
    /// The desktop icons (`with_desktop` or `with_desktop_icons`).
    icons: crate::desktop_icons::Icons,
    icons_on: bool,
    /// The shortcuts no widget takes (`crate::shortcuts`).
    shortcuts: crate::shortcuts::Shortcuts,
    /// The panel tooltip on screen, and the delay before one shows.
    tip: Option<ShownTip>,
    tip_delay: Option<Duration>,
    /// When to hand freed memory back to the system: a while after startup
    /// or a popup closing, on the first sensor tick from then on.
    trim_at: Option<u64>,
}

/// How long after a popup closed its memory is handed back: opening it
/// again soon reuses the memory instead.
const TRIM_AFTER_MS: u64 = 10_000;

impl Shell {
    /// A shell for `config`, talking to the compositor at `socket` (`None`:
    /// no compositor connection, for tests and other compositors).
    pub fn new(config: Config, socket: Option<PathBuf>) -> Shell {
        // Before the widgets are built: they may load icons at once.
        crate::icons::configure(&config.theme, 1);
        crate::apps::configure(&config.session.desktop_names);
        let icons = crate::desktop_icons::Icons::new(&config);
        let mut panels = Vec::new();
        let mut slots = Vec::new();
        for (pi, p) in config.panels.iter().enumerate() {
            panels.push(PanelState {
                config: p.clone(),
                window: None,
                rect: Rc::default(),
            });
            for w in &p.widgets {
                let widget = crate::widgets::build(&Context {
                    widget: w,
                    config: &config,
                });
                slots.push(Slot {
                    panel: pi,
                    need: widget.needs(),
                    widget,
                    rect: Rc::default(),
                });
            }
        }
        let hub = SensorHub::new(slots.iter().filter_map(|s| s.need));
        let background = config
            .panels
            .first()
            .map_or(config.theme.window, |p| p.background);
        let theme = crate::theme::wisp_theme(&config.theme, background);
        Shell {
            config,
            panels,
            slots,
            desktop: Desktop::default(),
            hub,
            hub_gen: 0,
            outbox: Outbox::default(),
            socket,
            popup: None,
            surfaces: Vec::new(),
            osd: None,
            osd_gen: 0,
            wm: Default::default(),
            outputs: Vec::new(),
            theme,
            desktop_surfaces: false,
            wall: crate::wallpaper::Wall::default(),
            icons,
            icons_on: false,
            shortcuts: Default::default(),
            tip: None,
            tip_delay: crate::tooltip::delay(),
            trim_at: Some(now_ms() + TRIM_AFTER_MS),
        }
    }

    /// Also draw the desktop: the wallpaper (on a Wayland connection of its
    /// own, so only for a real compositor, never under `wisp::Headless`).
    pub fn with_desktop(mut self) -> Shell {
        self.desktop_surfaces = true;
        self.icons_on = true;
        self
    }

    /// Also offer the DDC/CI monitors to the compositor's Display page
    /// (`shortcuts::brightness::provider`; a real compositor only).
    #[cfg(not(target_os = "wasi"))]
    pub fn with_brightness_devices(mut self) -> Shell {
        self.shortcuts.brightness.serve();
        self
    }

    /// Only the desktop icons layer (works under `wisp::Headless`, without
    /// the folder watch: send `IconsMsg::Changed` to rescan).
    pub fn with_desktop_icons(mut self) -> Shell {
        self.icons_on = true;
        self
    }

    pub fn icons(&self) -> &crate::desktop_icons::Icons {
        &self.icons
    }

    /// Requests waiting for the compositor (for tests).
    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    pub fn desktop(&self) -> &Desktop {
        &self.desktop
    }

    /// The window of each panel, in config order (`None` while closed).
    pub fn panel_windows(&self) -> Vec<Option<WindowId>> {
        self.panels.iter().map(|p| p.window).collect()
    }

    /// The open popup: its widget's slot, its window and its catcher.
    pub fn open_popup(&self) -> Option<(usize, WindowId, WindowId)> {
        self.popup.as_ref().map(|p| (p.slot, p.window, p.catcher))
    }

    /// Where the widget in `slot` was last painted, in its panel's coordinates.
    pub fn slot_rect(&self, slot: usize) -> Option<Rect> {
        self.slots.get(slot).map(|s| s.rect.get())
    }

    pub fn sensors_running(&self) -> bool {
        self.hub.running()
    }

    /// Opens each closed panel whose output is present. A panel naming an
    /// output that is not connected waits for it, as Plasma's do.
    fn open_panels(&mut self, cx: &mut Ctx<Msg>, outputs: &[OutputInfo]) {
        self.outputs = outputs.iter().map(|o| o.name.clone()).collect();
        for p in &mut self.panels {
            let present = match &p.config.output {
                Some(name) => outputs.iter().any(|o| &o.name == name),
                None => !outputs.is_empty(),
            };
            if p.window.is_none() && present {
                p.window = Some(cx.open_window(crate::panel::panel_options(&p.config)));
            }
        }
    }

    /// Runs the hub only while a panel is shown and the session unlocked.
    fn sync_hub(&mut self, cx: &mut Ctx<Msg>) {
        let want = self.panels.iter().any(|p| p.window.is_some()) && !self.desktop.locked;
        if want == self.hub.running() {
            return;
        }
        self.hub_gen += 1;
        if want {
            self.hub.start(now_ms());
            self.arm(cx);
            for slot in 0..self.slots.len() {
                if self.slots[slot].need.is_some() {
                    self.with_widget(slot, cx, |w, wcx| {
                        w.resumed(wcx);
                        false
                    });
                }
            }
        } else {
            self.hub.stop();
        }
    }

    fn arm(&mut self, cx: &mut Ctx<Msg>) {
        let now = now_ms();
        if let Some(due) = self.hub.next_due(now) {
            cx.after(Duration::from_millis(due - now), Msg::Tick(self.hub_gen));
        }
    }

    /// Panel `pi`'s window in global logical pixels (its output's place,
    /// and the panel against its edge) and its edge.
    fn panel_global(&self, pi: usize) -> (Rect, Edge) {
        let Some(p) = self.panels.get(pi) else {
            return (Rect::new(0.0, 0.0, 0.0, 0.0), Edge::Bottom);
        };
        let c = &p.config;
        let size = p.rect.get();
        let out = self
            .desktop
            .outputs
            .iter()
            .filter(|o| o.enabled)
            .find(|o| c.output.as_ref().is_none_or(|n| &o.name == n))
            .map(|o| o.logical);
        let Some(o) = out else {
            return (Rect::new(0.0, 0.0, size.w, size.h), c.edge);
        };
        let gap = if c.floating {
            crate::panel::FLOAT_GAP as f32
        } else {
            0.0
        };
        let (ox, oy, ow, oh) = (o.x as f32, o.y as f32, o.w as f32, o.h as f32);
        let (x, y) = match c.edge {
            Edge::Bottom => (ox + gap, oy + oh - gap - size.h),
            Edge::Top | Edge::Left => (ox + gap, oy + gap),
            Edge::Right => (ox + ow - gap - size.w, oy + gap),
        };
        (Rect::new(x, y, size.w, size.h), c.edge)
    }

    /// Calls `f` on one widget with a context, then carries out what it asked
    /// of its popup.
    fn with_widget(
        &mut self,
        slot: usize,
        cx: &mut Ctx<Msg>,
        f: impl FnOnce(&mut dyn Widget, &mut WidgetCx) -> bool,
    ) -> bool {
        let mut effects = Effects::default();
        let Some(pi) = self.slots.get(slot).map(|s| s.panel) else {
            return false;
        };
        let (panel, edge) = self.panel_global(pi);
        let done = {
            let Some(s) = self.slots.get_mut(slot) else {
                return false;
            };
            let mut wcx = WidgetCx {
                slot,
                cx,
                outbox: &self.outbox,
                effects: &mut effects,
                desktop: &self.desktop,
                panel,
                edge,
            };
            let name = s.widget.name();
            timed(name, || f(s.widget.as_mut(), &mut wcx))
        };
        for (id, open) in std::mem::take(&mut effects.surfaces) {
            if open {
                self.surfaces.push((id, slot));
            } else {
                self.surfaces.retain(|s| s.0 != id);
            }
        }
        if let Some(op) = effects.popup {
            self.popup_op(slot, op, cx);
        }
        if let Some(osd) = effects.osd {
            self.show_osd(osd, cx);
        }
        done
    }

    /// The windows that show widgets: all that a widget's message or a
    /// sensor tick can change (besides windows it opens).
    fn widget_windows(&self) -> impl Iterator<Item = WindowId> + '_ {
        let panels = self.panels.iter().filter_map(|p| p.window);
        let popup = self.popup.iter().map(|p| p.window);
        let osd = self.osd.iter().map(|o| o.window);
        let surfaces = self.surfaces.iter().map(|s| s.0);
        panels.chain(popup).chain(osd).chain(surfaces)
    }

    /// Shows `osd`: in place when one of the same size is up, otherwise on
    /// a new surface. Either way the timeout starts again.
    fn show_osd(&mut self, osd: Osd, cx: &mut Ctx<Msg>) {
        let output = self.active_output();
        let max_width = self
            .desktop
            .outputs
            .iter()
            .find(|o| Some(&o.name) == output.as_ref())
            .map_or(960.0, |o| o.logical.w as f32 / 2.0);
        let size = osd.size(&self.config.theme, max_width);
        self.osd_gen += 1;
        let generation = self.osd_gen;
        match &mut self.osd {
            Some(s) if s.size == size => {
                s.osd = osd;
                s.generation = generation;
            }
            _ => {
                if let Some(old) = self.osd.take() {
                    cx.close_window(old.window);
                }
                let window = cx.open_window(crate::osd::options(output.as_deref(), size));
                self.osd = Some(OsdState {
                    window,
                    osd,
                    size,
                    generation,
                });
            }
        }
        cx.after(crate::osd::TIMEOUT, Msg::OsdHide(generation));
    }

    /// The output for the OSD: the active window's, else
    /// the first panel's.
    fn active_output(&self) -> Option<String> {
        let active = self
            .desktop
            .active_window
            .and_then(|id| self.desktop.window(id))
            .and_then(|w| w.output.clone());
        active
            .or_else(|| self.panels.first().and_then(|p| p.config.output.clone()))
            .filter(|n| self.outputs.contains(n))
    }

    /// The compositor UI the shell draws (window menu, logout).
    pub fn wm(&self) -> &crate::wm::WmUi {
        &self.wm
    }

    /// Saves the session at its end in `files` ([`crate::ending`]); a
    /// shell built without this saves nothing.
    pub fn with_session_files(mut self, files: crate::ending::SessionFiles) -> Shell {
        self.wm.set_session_files(files);
        self
    }

    /// What the OSD shows, if it is up.
    pub fn osd(&self) -> Option<(WindowId, &Osd)> {
        self.osd.as_ref().map(|s| (s.window, &s.osd))
    }

    fn view_cx(&self, slot: usize) -> ViewCx<'_> {
        let p = &self.panels[self.slots[slot].panel].config;
        ViewCx {
            slot,
            palette: &self.config.theme,
            edge: p.edge,
            thickness: p.thickness as f32,
            desktop: &self.desktop,
            popup_open: self.popup.as_ref().is_some_and(|o| o.slot == slot),
        }
    }

    fn popup_op(&mut self, slot: usize, op: PopupOp, cx: &mut Ctx<Msg>) {
        let is_open = self.popup.as_ref().is_some_and(|o| o.slot == slot);
        match (op, is_open) {
            (PopupOp::Open, true) | (PopupOp::Close, false) => {}
            (PopupOp::Close | PopupOp::Toggle, true) => self.close_popup(cx),
            (PopupOp::Reopen, true) => {
                self.close_popup(cx);
                self.popup_op(slot, PopupOp::Open, cx);
            }
            (PopupOp::Open | PopupOp::Toggle | PopupOp::Reopen, false) => {
                if self.slots[slot].widget.popup(&self.view_cx(slot)).is_none() {
                    return;
                }
                self.close_popup(cx);
                let s = &self.slots[slot];
                let panel = &self.panels[s.panel];
                let output = panel.config.output.as_deref();
                let catcher = cx.open_window(catcher_options(output));
                let window = cx.open_window(popup_options(
                    panel.config.edge,
                    output,
                    s.widget.popup_anchor().unwrap_or_else(|| s.rect.get()),
                    panel.rect.get().size(),
                    s.widget.popup_size(),
                ));
                self.popup = Some(OpenPopup {
                    slot,
                    catcher,
                    window,
                });
            }
        }
    }

    fn close_popup(&mut self, cx: &mut Ctx<Msg>) {
        if let Some(p) = self.popup.take() {
            cx.close_window(p.window);
            cx.close_window(p.catcher);
            if let Some(s) = self.slots.get_mut(p.slot) {
                s.widget.popup_closed();
            }
            self.trim_at = Some(now_ms() + TRIM_AFTER_MS);
        }
    }

    /// The compositor re-read caelum.toml (System Settings through
    /// caelum-kwin, `caelum-msg reload`): colours, icons and the wallpaper
    /// follow at once, as Plasma's panels follow `notifyChange`. Fonts, panels and widgets'
    /// own settings still take a restart.
    fn config_reloaded(&mut self) {
        let Some(path) = std::env::var_os("CAELUM_CONFIG") else {
            return;
        };
        let config = match Config::load_from(std::path::Path::new(&path)) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("caelum-shell: {e}");
                return;
            }
        };
        // The Display page's DDC/CI switch reaches the brightness keys
        // and devices.
        if config.outputs != self.config.outputs {
            self.config.outputs = config.outputs.clone();
            let screens =
                crate::shortcuts::brightness::screens(&self.desktop.outputs, &self.config.outputs);
            self.shortcuts.brightness.outputs(screens);
        }
        // A new wallpaper applies at once (crossfading where Deskloop's
        // frames are involved).
        if config.desktop.wallpaper != self.config.desktop.wallpaper {
            self.wall.set(&config.desktop.wallpaper);
            if self.desktop_surfaces {
                // `caelum-wallpaper select`, or a hand edit.
                self.wall.engine(&config, &self.desktop);
            }
            self.config.desktop.wallpaper = config.desktop.wallpaper.clone();
        }
        if config.theme == self.config.theme {
            return;
        }
        crate::icons::configure(&config.theme, 1);
        let background = self
            .config
            .panels
            .first()
            .map_or(config.theme.window, |p| p.background);
        self.theme = crate::theme::wisp_theme(&config.theme, background);
        self.config.theme = config.theme;
    }

    fn compositor_events(&mut self, events: Vec<Event>, cx: &mut Ctx<Msg>) {
        for ev in events {
            match ev {
                Event::Action { action } => {
                    self.action(&action, cx);
                    continue;
                }
                // The compositor draws the switcher itself.
                Event::Switcher { .. } | Event::SwitcherClosed => continue,
                Event::ConfigReloaded => {
                    self.config_reloaded();
                    continue;
                }
                Event::WindowMenu {
                    id,
                    x,
                    y,
                    fixed_size,
                    no_border_fixed,
                    shortcut_fixed,
                } => {
                    self.close_popup(cx);
                    let facts = crate::wm::MenuFacts::new(
                        fixed_size,
                        no_border_fixed,
                        shortcut_fixed,
                        &self.config.shortcuts,
                    );
                    self.wm.window_menu(
                        (id, x, y),
                        facts,
                        &self.desktop,
                        &self.config.theme,
                        &self.outputs,
                        cx,
                    );
                    continue;
                }
                Event::WindowShortcutDialog { id, x, y, keys } => {
                    self.close_popup(cx);
                    self.wm
                        .shortcut_dialog((id, x, y), keys, &self.desktop, &self.outputs, cx);
                    continue;
                }
                Event::Bell => {
                    crate::sound::bell();
                    continue;
                }
                _ => {}
            }
            // Every event reaches the widgets, including those the model
            // does not hold (clipboard text, replies).
            self.desktop.apply(&ev);
            if let Event::WindowRemoved { id } = ev {
                self.wm.window_removed(id, &self.outbox, cx);
            }
            let mut shortcuts = std::mem::take(&mut self.shortcuts);
            shortcuts.compositor(&ev, &mut self.shortcuts_cx(cx));
            self.shortcuts = shortcuts;
            // A lock cancels the logout prompt, as Plasma's greeter quits
            // when the lock screen takes its focus.
            if self.desktop.locked {
                self.wm.close_logout(cx);
            }
            for slot in 0..self.slots.len() {
                self.with_widget(slot, cx, |w, wcx| {
                    w.compositor(&ev, wcx);
                    false
                });
            }
        }
        self.wall.sync(&self.desktop);
        self.sync_hub(cx);
    }

    /// An action the compositor hands to the shell (a shortcut), or one of
    /// Plasma's session calls ([`crate::session_bus`]).
    fn action(&mut self, action: &Action, cx: &mut Ctx<Msg>) {
        for slot in 0..self.slots.len() {
            if self.with_widget(slot, cx, |w, wcx| w.action(action, wcx)) {
                return;
            }
        }
        // Leaving without a prompt (the compositor hands these shortcuts
        // to the shell): close the apps first.
        if let Some(choice) = crate::ending::choice_for(action) {
            self.close_popup(cx);
            self.wm.end(choice, &self.desktop, &self.outbox, cx);
            return;
        }
        // Not while locked: the prompt would count down behind the lock
        // screen.
        if let Some(prompt) = crate::leave::Prompt::for_action(action) {
            if !self.desktop.locked {
                self.close_popup(cx);
                self.wm.logout(prompt, &self.desktop, &self.outputs, cx);
            }
            return;
        }
        let panels = self.focusable_panels();
        let mut shortcuts = std::mem::take(&mut self.shortcuts);
        shortcuts.action(action, &panels, &mut self.shortcuts_cx(cx));
        self.shortcuts = shortcuts;
        self.sync_focus_items();
    }

    /// What the shortcuts use of the shell.
    fn shortcuts_cx<'a, 'c>(&'a self, cx: &'a mut Ctx<'c, Msg>) -> crate::shortcuts::Cx<'a, 'c> {
        crate::shortcuts::Cx {
            cx,
            outbox: &self.outbox,
            desktop: &self.desktop,
            config: &self.config,
            output: self.active_output(),
        }
    }

    /// Each panel's output and the slots it shows (none while closed).
    /// Tells each widget which of its items has the panel focus.
    fn sync_focus_items(&mut self) {
        for (i, s) in self.slots.iter_mut().enumerate() {
            let item = self.shortcuts.focus.item(i);
            s.widget
                .focus_item(item.filter(|_| s.widget.focus_items(&self.desktop) > 1));
        }
    }

    fn focusable_panels(&self) -> Vec<(Option<String>, Vec<usize>)> {
        self.panels
            .iter()
            .enumerate()
            .map(|(pi, p)| {
                let slots = (0..self.slots.len())
                    .filter(|&i| {
                        p.window.is_some()
                            && self.slots[i].panel == pi
                            && !self.slots[i].widget.hidden(&self.desktop)
                    })
                    .collect();
                (p.config.output.clone(), slots)
            })
            .collect()
    }

    fn panel_view(&self, pi: usize) -> Element<Msg> {
        let p = &self.panels[pi].config;
        let horizontal = matches!(p.edge, Edge::Top | Edge::Bottom);
        let children: Vec<Element<Msg>> = (0..self.slots.len())
            // A hidden widget takes no room (Plasma's `HiddenStatus`).
            .filter(|&i| self.slots[i].panel == pi && !self.slots[i].widget.hidden(&self.desktop))
            .map(|i| {
                let s = &self.slots[i];
                let mut el = s.widget.view(&self.view_cx(i));
                if s.widget.expands() {
                    el = if horizontal {
                        el.fill_width()
                    } else {
                        el.fill_height()
                    };
                }
                // Meta+Alt+P's focus ring (a widget with items rings the
                // focused one itself).
                if self.shortcuts.focus.slot() == Some(i)
                    && s.widget.focus_items(&self.desktop) <= 1
                {
                    let (w, h) = (el.width, el.height);
                    el = Element::new(
                        container(el)
                            .border(2.0, crate::theme::color(self.config.theme.accent))
                            .radius(4.0),
                    );
                    (el.width, el.height) = (w, h);
                }
                Probe::wrap(el, s.rect.clone())
            })
            .collect();
        let line = if horizontal {
            row(children)
        } else {
            column(children)
        }
        .align(Align::Stretch);
        let mut root = container(Element::new(line).fill());
        if p.floating {
            root = root
                .background(crate::theme::color(p.background))
                .radius(self.config.theme.corner_radius);
        }
        let el = Probe::wrap(Element::new(root).fill(), self.panels[pi].rect.clone());
        #[cfg(not(target_os = "wasi"))]
        let el = crate::ready::FirstPaint::wrap(el);
        el
    }

    fn popup_view(&self, slot: usize) -> Element<Msg> {
        let t = &self.config.theme;
        let content = self.slots[slot]
            .widget
            .popup(&self.view_cx(slot))
            .unwrap_or_else(|| gap(0.0));
        Element::new(
            container(content)
                .padding(8.0)
                .background(crate::theme::color(t.window))
                .border(1.0, crate::theme::color(t.text).with_alpha(0.15))
                .radius(t.corner_radius)
                .clip(true),
        )
        .fill()
    }
}

impl App for Shell {
    type Message = Msg;

    fn init(&mut self, cx: &mut Ctx<Msg>) {
        // Icons load off the UI thread and the application index (names
        // and icons of windows) on a startup thread; views draw space until
        // they are ready.
        let proxy = cx.proxy();
        crate::icons::subscribe(move || proxy.send(Msg::Redraw));
        let proxy = cx.proxy();
        crate::thread::Builder::new()
            .name("caelum-apps-load".into())
            .spawn(move || {
                crate::apps::index();
                proxy.send(Msg::Redraw);
            })
            .ok();
        for slot in 0..self.slots.len() {
            self.with_widget(slot, cx, |w, wcx| {
                w.init(wcx);
                false
            });
        }
        // Plasma's session names, taken at runtime in a Caelum session only.
        #[cfg(target_os = "wasi")]
        crate::web::connect(cx.proxy());
        #[cfg(not(target_os = "wasi"))]
        {
        let gates = (
            crate::ready::gate(crate::session_bus::PROMPT),
            crate::ready::gate(crate::session_bus::SHUTDOWN),
        );
        let proxy = cx.proxy();
        crate::bus::spawn(async move {
            crate::session_bus::run(move |c| proxy.send(Msg::Session(c))).await;
            drop(gates);
        })
        .detach();
        // Every bus name claim has its readiness gate now (widgets take
        // them in `init`).
        crate::ready::arm(!self.config.panels.is_empty());
        }
        if self.desktop_surfaces {
            self.wall
                .start(&self.config.desktop.wallpaper, &self.desktop, cx.proxy());
            self.wall.engine(&self.config, &self.desktop);
        }
        if self.icons_on {
            self.icons.start(cx, self.desktop_surfaces);
        }
        // Panels open when the outputs are known (`display`).
        #[cfg(not(target_os = "wasi"))]
        if let Some(path) = self.socket.clone() {
            let proxy = cx.proxy();
            wisp::ext::add_loop_source(IpcSource::new(path, self.outbox.clone(), move |m| {
                proxy.send(m)
            }));
        }
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        match msg {
            Msg::Widget(slot, payload) => {
                self.with_widget(slot, cx, |w, wcx| {
                    w.update(&*payload, wcx);
                    false
                });
                cx.changes_only(self.widget_windows());
            }
            Msg::Ipc(events) => self.compositor_events(events, cx),
            Msg::IpcDown => {
                self.wm.close_all(cx);
                self.shortcuts.close_all(cx);
                self.desktop.disconnect();
                self.wall.sync(&self.desktop);
                self.sync_hub(cx);
            }
            Msg::Tick(generation) if generation == self.hub_gen => {
                for snap in self.hub.tick(now_ms()) {
                    for slot in 0..self.slots.len() {
                        if self.slots[slot]
                            .need
                            .is_some_and(|n| n.period_ms == snap.period_ms)
                        {
                            self.with_widget(slot, cx, |w, wcx| {
                                w.tick(&snap, wcx);
                                false
                            });
                        }
                    }
                }
                self.arm(cx);
                cx.changes_only(self.widget_windows());
                if self.trim_at.take_if(|t| *t <= now_ms()).is_some() {
                    #[cfg(not(target_os = "wasi"))]
                    caelum_sysui::memory::trim();
                }
            }
            Msg::Tick(_) => cx.changes_only([]),
            Msg::ClosePopup => self.close_popup(cx),
            Msg::SurfaceKey(id, key) => {
                if let Some(&(_, slot)) = self.surfaces.iter().find(|s| s.0 == id) {
                    self.with_widget(slot, cx, |w, wcx| {
                        w.surface_key(id, &key, wcx);
                        false
                    });
                }
            }
            Msg::Osd(osd) => self.show_osd(osd, cx),
            Msg::Wm(m) => self.wm.update(m, &self.desktop, &self.outbox, cx),
            Msg::Redraw => {}
            Msg::OsdHide(generation) => {
                if let Some(s) = self.osd.take_if(|s| s.generation == generation) {
                    cx.close_window(s.window);
                }
            }
            Msg::Session(call) => match call {
                crate::session_bus::Call::Action(action) => self.action(&action, cx),
                crate::session_bus::Call::SaveSession => self.wm.save_session(&self.desktop),
            },
            Msg::Wallpaper(note) => self.wall.note(note),
            Msg::Icons(m) => self.icons.update(m, cx),
            Msg::Search(text) => {
                for slot in 0..self.slots.len() {
                    if self.with_widget(slot, cx, |w, wcx| w.search(&text, wcx)) {
                        break;
                    }
                }
            }
            Msg::Shortcuts(m) => {
                use crate::shortcuts::{ShortcutsMsg, panel_focus::FocusMsg};
                if let ShortcutsMsg::Focus(FocusMsg::Activate(slot)) = m {
                    self.shortcuts.focus.end(cx);
                    self.popup_op(slot, PopupOp::Toggle, cx);
                } else if let ShortcutsMsg::Focus(FocusMsg::ActivateItem(slot, item)) = m {
                    // As a click: the focus stays unless a popup opened.
                    self.with_widget(slot, cx, |w, wcx| {
                        w.focus_activate(item, wcx);
                        false
                    });
                    if self.popup.is_some() {
                        self.shortcuts.focus.end(cx);
                    }
                } else {
                    let mut shortcuts = std::mem::take(&mut self.shortcuts);
                    shortcuts.update(m, &mut self.shortcuts_cx(cx));
                    self.shortcuts = shortcuts;
                }
                self.sync_focus_items();
            }
        }
    }

    fn view(&self, window: WindowId) -> Element<Msg> {
        if let Some(pi) = self.panels.iter().position(|p| p.window == Some(window)) {
            return self.panel_view(pi);
        }
        if let Some(&(_, slot)) = self.surfaces.iter().find(|s| s.0 == window) {
            return self.slots[slot]
                .widget
                .surface(window, &self.view_cx(slot))
                .unwrap_or_else(|| gap(0.0));
        }
        if let Some(el) = self.wm.view(window, &self.desktop, &self.config.theme) {
            return el;
        }
        if let Some(el) = self.shortcuts.view(window, &self.config.theme) {
            return el;
        }
        if let Some(el) = self.icons.view(
            window,
            &self.config.theme,
            self.wall.banner.as_deref(),
            self.icons.output().and_then(|o| self.wall.pointer_sink(o)),
        ) {
            return el;
        }
        if let Some(s) = self.osd.as_ref().filter(|s| s.window == window) {
            return crate::osd::view(&s.osd, &self.config.theme);
        }
        if let Some(t) = self.tip.as_ref().filter(|t| t.window == window) {
            let edge = self.panels[t.panel].config.edge;
            return crate::tooltip::view(&t.tip, edge, t.centre);
        }
        match &self.popup {
            Some(p) if p.window == window => self.popup_view(p.slot),
            Some(p) if p.catcher == window => button("").ghost().on_press(Msg::ClosePopup).fill(),
            _ => gap(0.0),
        }
    }

    fn theme(&self) -> wisp::ui::Theme {
        self.theme.clone()
    }

    fn on_key(&mut self, key: &KeyEvent, window: WindowId) -> Option<Msg> {
        if self.surfaces.iter().any(|s| s.0 == window) {
            return Some(Msg::SurfaceKey(window, key.clone()));
        }
        if let Some(m) = self.wm.on_key(window, key) {
            return Some(m);
        }
        let (slots, desktop) = (&self.slots, &self.desktop);
        let items = |slot: usize| slots.get(slot).map_or(0, |s| s.widget.focus_items(desktop));
        if let Some(m) = self.shortcuts.on_key(window, key, items) {
            return Some(m);
        }
        if let Some(m) = self.icons.on_key(window, key) {
            return Some(m);
        }
        let in_popup = self.popup.as_ref().is_some_and(|p| p.window == window);
        (in_popup && key.key == Key::Escape).then_some(Msg::ClosePopup)
    }

    fn close_requested(&mut self, _window: WindowId, _cx: &mut Ctx<Msg>) -> bool {
        false
    }

    /// A panel's tooltip shows beside the panel (`crate::tooltip`); other
    /// windows' tooltips are drawn by wisp inside them. None shows for the
    /// widget whose popup is open, as Plasma's `CompactApplet`.
    fn tooltip(&mut self, window: WindowId, tip: Option<&TooltipInfo>, cx: &mut Ctx<Msg>) -> bool {
        let Some(pi) = self.panels.iter().position(|p| p.window == Some(window)) else {
            return false;
        };
        let edge = self.panels[pi].config.edge;
        let centre = |t: &TooltipInfo| crate::tooltip::centre(edge, t.anchor);
        let covered = |t: &TooltipInfo| {
            let c = Point::new(t.anchor.x + t.anchor.w / 2.0, t.anchor.y + t.anchor.h / 2.0);
            self.popup.as_ref().is_some_and(|p| {
                self.slots[p.slot].panel == pi && self.slots[p.slot].rect.get().contains(c)
            })
        };
        match tip.filter(|t| !covered(t)) {
            Some(t) => {
                if let Some(s) = self.tip.as_mut().filter(|s| s.panel == pi) {
                    s.tip = t.tooltip.clone();
                    s.centre = centre(t);
                } else {
                    if let Some(old) = self.tip.take() {
                        cx.close_window(old.window);
                    }
                    let p = &self.panels[pi].config;
                    let depth = crate::tooltip::strip_depth(edge, self.theme.font_size);
                    let window = cx.open_window(crate::tooltip::strip_options(
                        edge,
                        p.output.as_deref(),
                        depth,
                    ));
                    self.tip = Some(ShownTip {
                        window,
                        panel: pi,
                        tip: t.tooltip.clone(),
                        centre: centre(t),
                    });
                }
            }
            None => {
                if let Some(old) = self.tip.take_if(|s| s.panel == pi) {
                    cx.close_window(old.window);
                }
            }
        }
        true
    }

    fn tooltip_delay(&self) -> Option<Duration> {
        self.tip_delay
    }

    fn display(&mut self, event: DisplayEvent, cx: &mut Ctx<Msg>) {
        match event {
            DisplayEvent::Outputs(outputs) => {
                self.open_panels(cx, &outputs);
                if self.icons_on {
                    self.icons.outputs(cx, &outputs);
                }
            }
            DisplayEvent::Closed(id) => {
                // The compositor closes a layer surface when its output goes
                // away; the panel comes back when the output does.
                for p in &mut self.panels {
                    if p.window == Some(id) {
                        p.window = None;
                    }
                }
                if self
                    .popup
                    .as_ref()
                    .is_some_and(|p| p.window == id || p.catcher == id)
                {
                    self.close_popup(cx);
                }
                if let Some(i) = self.surfaces.iter().position(|s| s.0 == id) {
                    let (_, slot) = self.surfaces.remove(i);
                    self.with_widget(slot, cx, |w, wcx| {
                        w.surface_closed(id, wcx);
                        false
                    });
                }
                self.osd.take_if(|s| s.window == id);
                self.tip.take_if(|t| t.window == id);
                self.wm.closed(id, cx);
                self.icons.closed(id, cx);
                self.shortcuts.closed(id, cx);
                self.sync_focus_items();
            }
            DisplayEvent::Locked | DisplayEvent::LockFinished => {}
        }
        self.sync_hub(cx);
    }
}
