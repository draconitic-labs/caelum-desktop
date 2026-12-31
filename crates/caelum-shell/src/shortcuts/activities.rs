//! Activities in the shell, as Plasma's:
//!
//! - Meta+Q (`toggle_activity_manager`): the activities side panel at the
//!   left edge of the output under the pointer (plasma-workspace
//!   `ShellCorona::toggleActivityManager` picks the screen holding the
//!   cursor; the compositor puts a layer surface that names no output
//!   there): every activity with its icon, the
//!   current one highlighted; a click switches to it; a new one can be
//!   created and any but the last deleted. Escape, Meta+Q or a click
//!   outside closes it.
//! - Meta+A / Meta+Shift+A walk the activities in the compositor
//!   (`wm/activities.rs`). If the shortcut's modifiers are still held
//!   100 ms after a press (plasma-desktop `SwitcherBackend::
//!   showActivitySwitcherIfNeeded`) the panel shows on every output (each
//!   screen's `Desktop.qml` answers `shouldShowSwitcher`), in last-used
//!   order, until they are released; it takes no keyboard then.
//! - A switch shows the activity's name and icon in the OSD (Plasma's
//!   `showSwitchNotification`), except while the walk's switcher is up; a
//!   walk that ends on another activity than the last one shown shows it
//!   then.
//!
//! The list is `[[windows.activity]]` in the config file; the panel edits
//! it there and asks the compositor to reload.

use super::{Cx, ShortcutsMsg};
use crate::osd::Osd;
use crate::popup::catcher_options;
use crate::theme::{color, pt_to_px};
use crate::widget::Msg;
use caelum_config::{ActivityConfig, Config, Theme as Palette};
use caelum_ipc::{ActivityInfo, Event, Request};
use std::path::Path;
use std::time::Duration;
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::{Ctx, WindowId};

/// The panel's width (Plasma's activity manager is about 20 grid units).
const WIDTH: f32 = 340.0;
/// Plasma shows the switcher when the modifiers are still held this long
/// after a walk press.
const HOLD: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq)]
pub enum ActivitiesMsg {
    Switch(String),
    Delete(String),
    Name(String),
    Create,
    Close,
    /// The walk's hold check, tagged with the walk it belongs to.
    Hold(u64),
}

fn msg(m: ActivitiesMsg) -> Msg {
    Msg::Shortcuts(ShortcutsMsg::Activities(m))
}

struct Panel {
    /// One per output for the walk; for the manager, one.
    windows: Vec<WindowId>,
    catcher: Option<WindowId>,
    /// Shown by a held walk (closes when it ends, takes no keyboard).
    walk: bool,
}

#[derive(Default)]
pub struct Activities {
    list: Vec<ActivityInfo>,
    current: String,
    recent: Vec<String>,
    walking: bool,
    /// Plasma's activity manager keeps the list (`Event::ActivitiesChanged`).
    managed: bool,
    walk_gen: u64,
    /// The activity the OSD last announced (or the first one known).
    announced: Option<String>,
    panel: Option<Panel>,
    new_name: String,
}

impl Activities {
    pub fn windows(&self) -> Vec<WindowId> {
        self.panel
            .iter()
            .flat_map(|p| p.windows.iter().copied().chain(p.catcher))
            .collect()
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    /// `Event::ActivitiesChanged`.
    pub fn compositor(&mut self, ev: &Event, s: &mut Cx) {
        let Event::ActivitiesChanged {
            activities,
            current,
            recent,
            walking,
            managed,
        } = ev
        else {
            return;
        };
        let changed = *current != self.current;
        let walk_started = *walking && !self.walking;
        let walk_ended = !*walking && self.walking;
        self.list.clone_from(activities);
        self.current.clone_from(current);
        self.recent.clone_from(recent);
        self.walking = *walking;
        self.managed = *managed;
        if walk_started {
            self.walk_gen += 1;
            s.cx.after(HOLD, msg(ActivitiesMsg::Hold(self.walk_gen)));
        }
        if walk_ended && self.panel.as_ref().is_some_and(|p| p.walk) {
            self.close(s.cx);
        }
        let Some(announced) = &self.announced else {
            // The first state known: nothing to announce.
            self.announced = Some(current.clone());
            return;
        };
        // Plasma announces every switch (the manager's and the pager's
        // too) except while the walk's switcher shows; when it hides, the
        // activity the walk ended on (`SwitcherBackend::
        // onCurrentActivityChanged`).
        let switcher_up = self.panel.as_ref().is_some_and(|p| p.walk);
        if announced != current && ((changed && !switcher_up) || walk_ended) {
            self.announced = Some(current.clone());
            if let Some(a) = self.list.iter().find(|a| a.id == *current) {
                s.cx.proxy()
                    .send(Msg::Osd(Osd::text(a.icon.clone(), a.name.clone())));
            }
        }
    }

    /// Meta+Q.
    pub fn toggle(&mut self, s: &mut Cx) {
        if self.panel.is_some() {
            self.close(s.cx);
        } else {
            self.open(false, s);
        }
    }

    fn open(&mut self, walk: bool, s: &mut Cx) {
        // The walk's panel on every output; the manager's (and the click
        // catcher closing it) on none named, so under the pointer.
        let outputs: Vec<Option<String>> = if walk {
            s.desktop
                .outputs
                .iter()
                .filter(|o| o.enabled)
                .map(|o| Some(o.name.clone()))
                .collect()
        } else {
            vec![None]
        };
        let catcher = (!walk).then(|| s.cx.open_window(catcher_options(None)));
        let keyboard = if walk {
            KeyboardMode::None
        } else {
            KeyboardMode::Exclusive
        };
        let windows = outputs
            .into_iter()
            .map(|output| {
                let layer =
                    LayerOptions::new(Layer::Overlay, Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM)
                        .keyboard(keyboard)
                        .namespace("caelum-activities");
                let mut opts = WindowOptions::new("caelum-activities")
                    .layer(layer)
                    .size(WIDTH, 0.0);
                opts.output = output;
                s.cx.open_window(opts)
            })
            .collect();
        self.panel = Some(Panel {
            windows,
            catcher,
            walk,
        });
    }

    pub fn close(&mut self, cx: &mut Ctx<Msg>) {
        if let Some(p) = self.panel.take() {
            for w in p.windows {
                cx.close_window(w);
            }
            if let Some(c) = p.catcher {
                cx.close_window(c);
            }
        }
    }

    /// The compositor closed one of our surfaces.
    pub fn closed(&mut self, id: WindowId, cx: &mut Ctx<Msg>) {
        if self.windows().contains(&id) {
            self.close(cx);
        }
    }

    pub fn update(&mut self, m: ActivitiesMsg, s: &mut Cx) {
        match m {
            ActivitiesMsg::Switch(id) => {
                s.outbox
                    .borrow_mut()
                    .push_back(Request::SwitchActivity { id });
                if self.panel.as_ref().is_some_and(|p| !p.walk) {
                    self.close(s.cx);
                }
            }
            ActivitiesMsg::Delete(id) if self.managed => {
                s.outbox
                    .borrow_mut()
                    .push_back(Request::RemoveActivity { id });
            }
            ActivitiesMsg::Delete(id) => self.edit(s, |list| {
                if list.len() > 1 {
                    list.retain(|a| a.id != id);
                }
            }),
            ActivitiesMsg::Name(n) => self.new_name = n,
            ActivitiesMsg::Create => {
                let name = match self.new_name.trim() {
                    "" => "New Activity".to_owned(),
                    n => n.to_owned(),
                };
                self.new_name.clear();
                if self.managed {
                    s.outbox
                        .borrow_mut()
                        .push_back(Request::AddActivity { name });
                    return;
                }
                let id = new_id(&self.list);
                self.edit(s, |list| {
                    list.push(ActivityConfig {
                        id,
                        name,
                        icon: "activities".into(),
                    })
                });
            }
            ActivitiesMsg::Close => self.close(s.cx),
            ActivitiesMsg::Hold(g) => {
                if g == self.walk_gen && self.walking && self.panel.is_none() {
                    self.open(true, s);
                }
            }
        }
    }

    /// Changes the list in the config file and has the compositor reload.
    fn edit(&mut self, s: &mut Cx, f: impl FnOnce(&mut Vec<ActivityConfig>)) {
        let Some(path) = std::env::var_os("CAELUM_CONFIG") else {
            eprintln!("caelum-shell: activities: no config file (CAELUM_CONFIG) to write");
            return;
        };
        match edit_file(Path::new(&path), f) {
            Ok(()) => s.outbox.borrow_mut().push_back(Request::ReloadConfig),
            Err(e) => eprintln!("caelum-shell: activities: {e}"),
        }
    }

    pub fn on_key(&self, window: WindowId, key: &KeyEvent) -> Option<Msg> {
        let p = self
            .panel
            .as_ref()
            .filter(|p| p.windows.contains(&window))?;
        (key.key == Key::Escape && !p.walk).then(|| msg(ActivitiesMsg::Close))
    }

    pub fn view(&self, window: WindowId, palette: &Palette) -> Option<Element<Msg>> {
        let p = self.panel.as_ref()?;
        if p.catcher == Some(window) {
            return Some(
                button("")
                    .ghost()
                    .on_press(msg(ActivitiesMsg::Close))
                    .fill(),
            );
        }
        if !p.windows.contains(&window) {
            return None;
        }
        let fg = color(palette.text);
        let accent = color(palette.accent);
        let font = pt_to_px(palette.font_size);
        // The walk shows last-used order (the order it steps through).
        let mut order: Vec<&ActivityInfo> = self.list.iter().collect();
        if p.walk {
            order.sort_by_key(|a| {
                self.recent
                    .iter()
                    .position(|r| *r == a.id)
                    .unwrap_or(usize::MAX)
            });
        }
        let mut rows: Vec<Element<Msg>> =
            vec![Element::new(text("Activities").color(fg).size(font * 1.3))];
        for a in order {
            let current = a.id == self.current;
            let mut line = vec![
                crate::glyphs::icon(&a.icon, 32.0, fg),
                Element::new(text(a.name.clone()).color(fg).no_wrap()).fill_width(),
            ];
            if !p.walk && self.list.len() > 1 {
                line.push(Element::new(
                    button(crate::glyphs::icon("edit-delete", 16.0, fg))
                        .ghost()
                        .padding(6.0)
                        .on_press(msg(ActivitiesMsg::Delete(a.id.clone()))),
                ));
            }
            let b = button(row(line).gap(10.0).align(Align::Center).width(WIDTH - 48.0))
                .padding((10.0, 8.0))
                .radius(palette.corner_radius)
                .on_press(msg(ActivitiesMsg::Switch(a.id.clone())));
            let b = if current { b.secondary() } else { b.ghost() };
            let el = Element::new(
                container(b)
                    .border(if current { 2.0 } else { 0.0 }, accent)
                    .radius(palette.corner_radius),
            );
            rows.push(el);
        }
        let mut content = column(rows).gap(6.0);
        if !p.walk {
            let input = text_input(self.new_name.clone())
                .placeholder("New activity name")
                .on_input(|t| msg(ActivitiesMsg::Name(t)))
                .on_submit(|| msg(ActivitiesMsg::Create));
            let create = button(
                row![
                    crate::glyphs::icon("list-add", 16.0, fg),
                    text("Create Activity").color(fg)
                ]
                .gap(6.0)
                .align(Align::Center),
            )
            .secondary()
            .padding((10.0, 6.0))
            .on_press(msg(ActivitiesMsg::Create));
            content = content
                .push(gap(12.0))
                .push(Element::new(input).fill_width())
                .push(Element::new(create));
        }
        let card = container(scroll(content.padding(16.0).fill_width()))
            .background(color(palette.window))
            .border(1.0, fg.with_alpha(0.15));
        Some(Element::new(card).fill())
    }
}

/// An id no activity has.
fn new_id(list: &[ActivityInfo]) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut id = format!("activity-{ms}");
    while list.iter().any(|a| a.id == id) {
        id.push('x');
    }
    id
}

/// Rewrites `[[windows.activity]]` in the TOML file at `path` with `f`
/// applied to the list in effect (the implicit "Default" included),
/// keeping the rest of the file.
pub fn edit_file(path: &Path, f: impl FnOnce(&mut Vec<ActivityConfig>)) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let config = Config::from_toml(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut list = config.windows.activity_list();
    f(&mut list);
    let mut tables = toml_edit::ArrayOfTables::new();
    for a in list {
        let mut t = toml_edit::Table::new();
        t["id"] = toml_edit::value(a.id);
        t["name"] = toml_edit::value(a.name);
        t["icon"] = toml_edit::value(a.icon);
        tables.push(t);
    }
    if !doc.contains_table("windows") {
        doc["windows"] = toml_edit::table();
    }
    doc["windows"]["activity"] = toml_edit::Item::ArrayOfTables(tables);
    caelum_config::Config::write_text(path, &doc.to_string()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_keeps_the_implicit_default_and_the_file() {
        let dir = crate::sensors::scratch_dir("activities");
        let f = dir.join("caelum.toml");
        std::fs::write(&f, "# mine\n[windows]\ndesktops = [\"A\"]\n").unwrap();
        edit_file(&f, |l| {
            l.push(ActivityConfig {
                id: "w".into(),
                name: "Work".into(),
                icon: "folder".into(),
            })
        })
        .unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        let cfg = Config::from_toml(&text).unwrap();
        let names: Vec<&str> = cfg
            .windows
            .activities
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, ["Default", "Work"]);
        assert_eq!(cfg.windows.desktops, ["A"]);
        edit_file(&f, |l| l.retain(|a| a.id != "default")).unwrap();
        let cfg = Config::from_toml(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(cfg.windows.activity_list()[0].id, "w");
    }
}
