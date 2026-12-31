//! The choosers: one small window per request that needs the user to pick
//! a screen, a window or an area, drawn with wisp. Keys work without a
//! click: arrows move the choice, Enter confirms, Escape cancels.

use crate::portal::{APP_ID, ChoiceKind, Chooser, Portal, Purpose, Ui, remote};
use std::cell::RefCell;
use std::rc::Rc;
use wisp::prelude::*;

/// Messages of the portal's app.
#[derive(Clone, Debug)]
pub enum Msg {
    /// From the portal.
    Ui(Ui),
    Select(u64, usize),
    Confirm(u64),
    Cancel(u64),
}

struct Open {
    window: WindowId,
    chooser: Chooser,
    selected: usize,
}

/// The portal's wisp app: no window until a request needs a choice.
pub struct PortalApp {
    portal: Rc<RefCell<Portal>>,
    theme: Theme,
    open: Vec<Open>,
    /// The portal lost the bus: `main` exits non-zero.
    pub failed: Option<String>,
}

impl PortalApp {
    pub fn new(portal: Rc<RefCell<Portal>>, theme: Theme) -> PortalApp {
        PortalApp {
            portal,
            theme,
            open: Vec::new(),
            failed: None,
        }
    }

    /// The window showing chooser `id`.
    pub fn window_of(&self, id: u64) -> Option<WindowId> {
        self.open
            .iter()
            .find(|o| o.chooser.id == id)
            .map(|o| o.window)
    }

    /// The choice chooser `id` has selected.
    pub fn selected(&self, id: u64) -> Option<usize> {
        self.open
            .iter()
            .find(|o| o.chooser.id == id)
            .map(|o| o.selected)
    }

    fn apply(&mut self, ui: Ui, cx: &mut Ctx<Msg>) {
        match ui {
            Ui::Open(chooser) => {
                let title = match chooser.purpose {
                    Purpose::Screenshot => "Screenshot",
                    Purpose::Screencast => "Screen Sharing",
                    Purpose::RemoteControl { .. } => "Remote Control",
                };
                let groups =
                    1 + usize::from(chooser.choices.iter().any(|c| c.kind == ChoiceKind::Window));
                let height =
                    (150.0 + 32.0 * chooser.choices.len() as f32 + 26.0 * groups as f32).min(600.0);
                let opts = WindowOptions::new(title)
                    .size(480.0, height)
                    .min_size(360.0, 220.0)
                    .app_id(APP_ID);
                let window = cx.open_window(opts);
                self.open.push(Open {
                    window,
                    chooser,
                    selected: 0,
                });
            }
            Ui::Close(id) => {
                if let Some(i) = self.open.iter().position(|o| o.chooser.id == id) {
                    let o = self.open.remove(i);
                    cx.close_window(o.window);
                }
            }
            Ui::Quit(why) => {
                eprintln!("caelum-portal: {why}");
                self.failed = Some(why);
                cx.quit();
            }
        }
    }

    /// Runs a portal call and applies what it asks of the UI.
    fn with_portal(&mut self, cx: &mut Ctx<Msg>, f: impl FnOnce(&mut Portal, &mut Vec<Ui>)) {
        let mut out = Vec::new();
        f(&mut self.portal.borrow_mut(), &mut out);
        for ui in out {
            self.apply(ui, cx);
        }
    }

    fn view_chooser(&self, o: &Open) -> Element<Msg> {
        let c = &o.chooser;
        let id = c.id;
        let who = if c.app_id.is_empty() {
            "An application".to_owned()
        } else {
            c.app_id.clone()
        };
        let (heading_text, ask, confirm) = match c.purpose {
            Purpose::Screenshot => (
                "Choose what to capture",
                format!("{who} asks for a screenshot."),
                "Take",
            ),
            Purpose::Screencast => (
                "Choose what to share",
                format!("{who} asks to see your screen."),
                "Share",
            ),
            Purpose::RemoteControl {
                devices,
                screens,
                clipboard,
            } => (
                "Allow remote control?",
                format!(
                    "{who} asks to control the {}{}{}.",
                    remote::devices_text(devices),
                    if screens { ", to see your screen" } else { "" },
                    if clipboard {
                        ", to use the clipboard"
                    } else {
                        ""
                    }
                ),
                "Allow",
            ),
        };
        let mut body: Vec<Element<Msg>> =
            vec![heading(heading_text).into(), text(ask).muted().into()];
        let group = |title: &str, screens: bool, body: &mut Vec<Element<Msg>>| {
            let mut items: Vec<Element<Msg>> = Vec::new();
            for (i, choice) in c.choices.iter().enumerate() {
                if (choice.kind == ChoiceKind::Window) == screens {
                    continue;
                }
                items.push(
                    radio(i == o.selected, choice.label.clone())
                        .on_change(move |_| Msg::Select(id, i))
                        .into(),
                );
            }
            if !items.is_empty() {
                if !title.is_empty() {
                    items.insert(0, text(title.to_owned()).muted().into());
                }
                body.push(column(items).gap(4.0).into());
            }
        };
        if matches!(c.purpose, Purpose::RemoteControl { .. }) {
            group("", true, &mut body);
        } else {
            group("Screens", true, &mut body);
            group("Windows", false, &mut body);
        }
        let buttons = row![
            spacer(),
            button(text("Cancel")).secondary().on_press(Msg::Cancel(id)),
            button(text(confirm)).on_press(Msg::Confirm(id)),
        ]
        .gap(8.0);
        let content = column(body).gap(10.0).align(Align::Stretch);
        let page = column(vec![Element::from(scroll(content)).fill(), buttons.into()])
            .gap(12.0)
            .padding(18.0);
        Element::from(container(page).background(self.theme.background)).fill()
    }

    /// The user or the compositor closed a chooser's window: cancel its request.
    fn window_gone(&mut self, window: WindowId, cx: &mut Ctx<Msg>) {
        if let Some(i) = self.open.iter().position(|o| o.window == window) {
            let id = self.open.remove(i).chooser.id;
            self.with_portal(cx, |portal, out| portal.dismiss(id, out));
        }
    }
}

impl App for PortalApp {
    type Message = Msg;

    fn init(&mut self, cx: &mut Ctx<Msg>) {
        caelum_sysui::pump::attach(self.portal.clone(), cx.proxy(), Msg::Ui);
    }

    fn theme(&self) -> Theme {
        self.theme.clone()
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        match msg {
            Msg::Ui(ui) => self.apply(ui, cx),
            Msg::Select(id, i) => {
                if let Some(o) = self.open.iter_mut().find(|o| o.chooser.id == id) {
                    o.selected = i.min(o.chooser.choices.len().saturating_sub(1));
                }
            }
            Msg::Confirm(id) => {
                let Some(i) = self.selected(id) else { return };
                self.with_portal(cx, |portal, out| portal.choose(id, i, out));
            }
            Msg::Cancel(id) => self.with_portal(cx, |portal, out| portal.dismiss(id, out)),
        }
    }

    fn view(&self, window: WindowId) -> Element<Msg> {
        match self.open.iter().find(|o| o.window == window) {
            Some(o) => self.view_chooser(o),
            None => spacer(),
        }
    }

    fn on_key(&mut self, ke: &KeyEvent, window: WindowId) -> Option<Msg> {
        let o = self.open.iter().find(|o| o.window == window)?;
        let id = o.chooser.id;
        let last = o.chooser.choices.len().saturating_sub(1);
        match ke.key {
            Key::Escape => Some(Msg::Cancel(id)),
            Key::Enter => Some(Msg::Confirm(id)),
            Key::Up => Some(Msg::Select(id, o.selected.saturating_sub(1))),
            Key::Down => Some(Msg::Select(id, (o.selected + 1).min(last))),
            _ => None,
        }
    }

    fn close_requested(&mut self, window: WindowId, cx: &mut Ctx<Msg>) -> bool {
        self.window_gone(window, cx);
        true
    }

    fn display(&mut self, event: DisplayEvent, cx: &mut Ctx<Msg>) {
        if let DisplayEvent::Closed(window) = event {
            self.window_gone(window, cx);
        }
    }
}
