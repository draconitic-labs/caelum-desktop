//! The shell's part of the Plasma shortcuts that had no Caelum equivalent: the actions the compositor forwards
//! (`Event::Action`) that no panel widget takes.
//!
//! | Action | Keys | Here |
//! |---|---|---|
//! | `cycle_power_profile` | Meta+B, XF86Battery | [`power`] |
//! | `keyboard_brightness_up/down`, `keyboard_backlight_toggle` | XF86KbdBrightness…, XF86KbdLightOnOff | [`power`] |
//! | `brightness_up/down` | XF86MonBrightnessUp/Down (Shift: 1 %) | [`brightness`] (DDC/CI) |
//! | `edit_tiles` | Meta+T | [`tiles`] |
//! | `toggle_activity_manager` | Meta+Q | [`activities`] |
//! | `walk_activities` (the switcher while held) | Meta+A, Meta+Shift+A | [`activities`] |
//! | `cycle_panel_focus` | Meta+Alt+P | [`panel_focus`] |
//! | `launch` | Ctrl+Alt+T, Meta+E, Print, … (desktop files' keys) | `launch` below |
//!
//! (`activate_task_entry`, Meta+1…9, is the window list widget's.) Cost:
//! nothing while closed; each key is one bus task or one surface.

pub mod activities;
#[cfg_attr(target_os = "wasi", path = "../web/brightness.rs")]
pub mod brightness;
pub mod panel_focus;
#[cfg_attr(target_os = "wasi", path = "../web/power.rs")]
pub mod power;
pub mod tiles;
pub mod ui;

use crate::desktop::Desktop;
use crate::ipc::Outbox;
use crate::widget::Msg;
use caelum_config::{Action, Config, Theme as Palette};
use caelum_ipc::{Event, OutputInfo};
use wisp::prelude::*;
use wisp::{Ctx, WindowId};

/// `launch`: starts the desktop file `id` as the launcher does (a
/// transient systemd unit, else a direct spawn), off the UI thread: the
/// index may still be loading and the start is a bus round trip.
fn launch(id: String) {
    let run = move || {
        let Some(entry) = crate::apps::index().get(&id).cloned() else {
            eprintln!("caelum-shell: launch: no application {id}");
            return;
        };
        if let Err(e) = crate::apps::launch(&entry, &crate::apps::Launch::default()) {
            eprintln!("caelum-shell: launch {id}: {e}");
        }
    };
    let spawned = crate::thread::Builder::new()
        .name("caelum-launch".into())
        .spawn(run);
    if let Err(e) = spawned {
        eprintln!("caelum-shell: launch: {e}");
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShortcutsMsg {
    Tiles(tiles::TilesMsg),
    Activities(activities::ActivitiesMsg),
    Focus(panel_focus::FocusMsg),
}

/// What the shortcuts use of the shell.
pub struct Cx<'a, 'c> {
    pub cx: &'a mut Ctx<'c, Msg>,
    pub outbox: &'a Outbox,
    pub desktop: &'a Desktop,
    pub config: &'a Config,
    /// The output for overlays (the active window's, else the first
    /// panel's, else any).
    pub output: Option<String>,
}

impl<'a> Cx<'a, '_> {
    pub fn output_info(&self) -> Option<&'a OutputInfo> {
        let d = self.desktop;
        self.output
            .as_ref()
            .and_then(|n| d.outputs.iter().find(|o| &o.name == n))
            .or_else(|| d.outputs.iter().find(|o| o.enabled))
    }
}

#[derive(Default)]
pub struct Shortcuts {
    pub power: power::Power,
    pub brightness: brightness::Brightness,
    pub tiles: tiles::Editor,
    pub activities: activities::Activities,
    pub focus: panel_focus::PanelFocus,
}

impl Shortcuts {
    /// An action no widget took; whether it was one of these.
    /// `panels` lists each panel's output and shown slots (for
    /// `cycle_panel_focus`).
    pub fn action(
        &mut self,
        action: &Action,
        panels: &[(Option<String>, Vec<usize>)],
        s: &mut Cx,
    ) -> bool {
        let osd = |s: &mut Cx| {
            let p = s.cx.proxy();
            move |o| p.send(Msg::Osd(o))
        };
        match action {
            Action::CyclePowerProfile => self.power.cycle_profile(osd(s)),
            Action::KeyboardBrightnessUp => self.power.keyboard(power::Kbd::Up, osd(s)),
            Action::KeyboardBrightnessDown => self.power.keyboard(power::Kbd::Down, osd(s)),
            Action::KeyboardBacklightToggle => self.power.keyboard(power::Kbd::Toggle, osd(s)),
            Action::BrightnessUp { step } | Action::BrightnessDown { step } => {
                let up = matches!(action, Action::BrightnessUp { .. });
                let screens = brightness::screens(&s.desktop.outputs, &s.config.outputs);
                self.brightness.press(screens, up, *step, osd(s))
            }
            Action::EditTiles => self.tiles.toggle(s),
            Action::ToggleActivityManager => self.activities.toggle(s),
            Action::CyclePanelFocus => self.focus.cycle(panels, s.cx),
            Action::Launch { desktop_id } => launch(desktop_id.clone()),
            _ => return false,
        }
        true
    }

    pub fn compositor(&mut self, ev: &Event, s: &mut Cx) {
        self.activities.compositor(ev, s);
        if let Event::OutputsChanged { .. } = ev {
            let screens = brightness::screens(&s.desktop.outputs, &s.config.outputs);
            self.brightness.outputs(screens);
        }
    }

    pub fn update(&mut self, m: ShortcutsMsg, s: &mut Cx) {
        match m {
            ShortcutsMsg::Tiles(m) => self.tiles.update(m, s),
            ShortcutsMsg::Activities(m) => self.activities.update(m, s),
            ShortcutsMsg::Focus(panel_focus::FocusMsg::Moved) => {}
            // The shell opens the popup; the focus ends either way.
            ShortcutsMsg::Focus(_) => self.focus.end(s.cx),
        }
    }

    pub fn view(&self, window: WindowId, palette: &Palette) -> Option<Element<Msg>> {
        self.tiles
            .view(window, palette)
            .or_else(|| self.activities.view(window, palette))
            .or_else(|| self.focus.view(window))
    }

    /// A key; `items(slot)` is that slot's widget's `focus_items`.
    pub fn on_key(
        &mut self,
        window: WindowId,
        key: &KeyEvent,
        items: impl Fn(usize) -> usize,
    ) -> Option<Msg> {
        use panel_focus::{FocusMsg, FocusOp};
        if let Some(op) = self.focus.key(window, key, items) {
            let m = match op {
                FocusOp::Moved => FocusMsg::Moved,
                FocusOp::Activate(slot) => FocusMsg::Activate(slot),
                FocusOp::ActivateItem(slot, item) => FocusMsg::ActivateItem(slot, item),
                FocusOp::End => FocusMsg::End,
            };
            return Some(Msg::Shortcuts(ShortcutsMsg::Focus(m)));
        }
        self.tiles
            .on_key(window, key)
            .or_else(|| self.activities.on_key(window, key))
    }

    /// The compositor closed one of our surfaces (or the connection went).
    pub fn closed(&mut self, id: WindowId, cx: &mut Ctx<Msg>) {
        self.tiles.closed(id, cx);
        self.activities.closed(id, cx);
        self.focus.closed(id);
    }

    pub fn close_all(&mut self, cx: &mut Ctx<Msg>) {
        self.tiles.close(cx);
        self.activities.close(cx);
        self.focus.end(cx);
    }
}
