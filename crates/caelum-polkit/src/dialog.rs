//! The password dialogs: one small window per request, drawn with wisp.
//!
//! The answer is not kept in a text-field widget. The dialog takes key
//! presses itself (so typing works the moment the window appears, without a
//! click), keeps them in one buffer reserved up front (so it is never
//! reallocated and left behind in freed memory) and wipes that buffer when
//! it is sent, erased or dropped.

use crate::agent::{Agent, Dialog, Note, Ui, wipe};
use crate::helper::MAX_ANSWER;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use wisp::prelude::*;

/// Messages of the agent's app.
#[derive(Clone, Debug)]
pub enum Msg {
    /// From the agent.
    Ui(Ui),
    Submit(u64),
    Cancel(u64),
    Choose(u64, usize),
    ToggleDetails(u64),
    /// The answer changed; nothing to do but draw it.
    Typed,
    /// A closed dialog's memory can go back to the system.
    Trim,
}

/// How long after a dialog closed: a retry often follows at once.
const TRIM_AFTER: Duration = Duration::from_secs(10);

struct Open {
    window: WindowId,
    dialog: Dialog,
    answer: String,
    details: bool,
}

impl Drop for Open {
    fn drop(&mut self) {
        wipe(&mut self.answer);
    }
}

/// The agent's wisp app: no window until polkitd asks for one.
pub struct PolkitApp {
    agent: Rc<RefCell<Agent>>,
    theme: Theme,
    open: Vec<Open>,
    /// The agent lost the bus: `main` exits non-zero so the session restarts it.
    pub failed: Option<String>,
    /// The session bus that carries the dialog's sound to the shell
    /// (`sound.rs`); `None` plays nothing (tests).
    pub sound_bus: Option<String>,
}

impl PolkitApp {
    pub fn new(agent: Rc<RefCell<Agent>>, theme: Theme) -> PolkitApp {
        PolkitApp {
            agent,
            theme,
            open: Vec::new(),
            failed: None,
            sound_bus: None,
        }
    }

    /// The window showing request `id`.
    pub fn window_of(&self, id: u64) -> Option<WindowId> {
        self.open
            .iter()
            .find(|o| o.dialog.id == id)
            .map(|o| o.window)
    }

    /// The dialog state of request `id`, as last drawn.
    pub fn dialog(&self, id: u64) -> Option<&Dialog> {
        self.open
            .iter()
            .find(|o| o.dialog.id == id)
            .map(|o| &o.dialog)
    }

    fn by_id(&mut self, id: u64) -> Option<&mut Open> {
        self.open.iter_mut().find(|o| o.dialog.id == id)
    }

    fn apply(&mut self, ui: Ui, cx: &mut Ctx<Msg>) {
        match ui {
            Ui::Open(dialog) => {
                let extra = if dialog.identities.len() > 1 {
                    30.0 * dialog.identities.len() as f32
                } else {
                    0.0
                };
                let opts = WindowOptions::new("Authentication Required")
                    .size(460.0, 310.0 + extra)
                    .min_size(360.0, 220.0)
                    .app_id("caelum-polkit");
                let window = cx.open_window(opts);
                if let Some(address) = &self.sound_bus {
                    crate::sound::authenticate(address);
                }
                self.open.push(Open {
                    window,
                    dialog,
                    answer: String::with_capacity(MAX_ANSWER + 4),
                    details: false,
                });
            }
            Ui::Update(dialog) => {
                if let Some(o) = self.by_id(dialog.id) {
                    o.dialog = dialog;
                }
            }
            Ui::Close(id) => {
                if let Some(i) = self.open.iter().position(|o| o.dialog.id == id) {
                    let o = self.open.remove(i);
                    cx.close_window(o.window);
                    // The next request may be days away.
                    cx.after(TRIM_AFTER, Msg::Trim);
                }
            }
            Ui::Quit(why) => {
                eprintln!("caelum-polkit: {why}");
                self.failed = Some(why);
                cx.quit();
            }
        }
    }

    /// Runs an agent call and applies what it asks of the UI.
    fn with_agent(
        &mut self,
        cx: &mut Ctx<Msg>,
        f: impl FnOnce(&mut Agent, &mut Self, &mut Vec<Ui>),
    ) {
        let mut out = Vec::new();
        let agent = self.agent.clone();
        f(&mut agent.borrow_mut(), self, &mut out);
        for ui in out {
            self.apply(ui, cx);
        }
    }

    fn lock_glyph(&self) -> Element<Msg> {
        let (fg, hole) = (self.theme.primary, self.theme.on_primary);
        Element::from(canvas(move |cx, s| {
            let (w, h) = (s.w, s.h);
            let bow = Rect::new(w * 0.27, h * 0.06, w * 0.46, h * 0.62);
            cx.painter.border(bow, Radii::all(w * 0.23), w * 0.09, fg);
            cx.painter.fill(
                Rect::new(w * 0.14, h * 0.4, w * 0.72, h * 0.54),
                Radii::all(w * 0.1),
                fg,
            );
            let r = w * 0.08;
            cx.painter.fill(
                Rect::new(w * 0.5 - r, h * 0.6 - r, 2.0 * r, 2.0 * r),
                Radii::all(r),
                hole,
            );
            cx.painter.fill(
                Rect::new(w * 0.5 - r * 0.45, h * 0.62, r * 0.9, h * 0.16),
                Radii::all(r * 0.3),
                hole,
            );
        }))
        .size_px(44.0, 44.0)
    }

    fn view_dialog(&self, o: &Open) -> Element<Msg> {
        let d = &o.dialog;
        let t = &self.theme;
        let id = d.id;
        let mut body: Vec<Element<Msg>> = vec![
            heading("Authentication Required").into(),
            text(d.message.clone()).into(),
        ];

        if d.identities.len() > 1 {
            let mut ids: Vec<Element<Msg>> = vec![text("Authenticate as").muted().into()];
            for (i, who) in d.identities.iter().enumerate() {
                let label = if who.display == who.name {
                    who.name.clone()
                } else {
                    format!("{} ({})", who.display, who.name)
                };
                ids.push(
                    radio(i == d.chosen, label)
                        .on_change(move |_| Msg::Choose(id, i))
                        .into(),
                );
            }
            body.push(column(ids).gap(4.0).into());
        } else {
            let who = &d.identities[d.chosen];
            body.push(
                text(format!("Authenticating as {}", who.display))
                    .muted()
                    .into(),
            );
        }

        match &d.prompt {
            Some((echo, label)) => {
                let shown = if *echo {
                    o.answer.clone()
                } else {
                    "\u{25CF}".repeat(o.answer.chars().count())
                };
                let field = container(text(format!("{shown}\u{2502}")).no_wrap())
                    .padding((6.0, 10.0))
                    .background(t.surface)
                    .border(2.0, t.primary)
                    .radius(t.radius);
                body.push(
                    column(vec![text(label.trim_end().to_owned()).into(), field.into()])
                        .gap(4.0)
                        .align(Align::Stretch)
                        .into(),
                );
            }
            None if d.busy => body.push(
                row![Spinner::new(16.0), text("Checking\u{2026}").muted()]
                    .gap(8.0)
                    .into(),
            ),
            None => {}
        }

        let error_shown = d.notes.iter().any(|n| matches!(n, Note::Error(_)));
        for n in &d.notes {
            body.push(match n {
                Note::Info(s) => text(s.clone()).muted().into(),
                Note::Error(s) => text(s.clone()).tone(TextTone::Danger).into(),
            });
        }
        if d.failed && !error_shown {
            body.push(
                text("Authentication failed. Try again.")
                    .tone(TextTone::Danger)
                    .into(),
            );
        }

        if o.details {
            let mut lines: Vec<Element<Msg>> =
                vec![text(format!("Action: {}", d.action_id)).muted().into()];
            for (k, v) in &d.details {
                lines.push(text(format!("{k}: {v}")).muted().into());
            }
            body.push(column(lines).gap(2.0).into());
        }

        // Without a prompt and not busy, the helper is gone: the button starts it again.
        let ready = d.prompt.is_some() || !d.busy;
        let buttons = row![
            button(text(if o.details { "Hide details" } else { "Details" }))
                .ghost()
                .on_press(Msg::ToggleDetails(id)),
            spacer(),
            button(text("Cancel")).secondary().on_press(Msg::Cancel(id)),
            button(text(if d.prompt.is_some() {
                "Authenticate"
            } else {
                "Try again"
            }))
            .on_press_maybe(ready.then_some(Msg::Submit(id))),
        ]
        .gap(8.0);

        let content = row![
            self.lock_glyph(),
            Element::from(column(body).gap(10.0).align(Align::Stretch)).fill_width()
        ]
        .gap(16.0)
        .align(Align::Start);
        let page = column(vec![Element::from(scroll(content)).fill(), buttons.into()])
            .gap(12.0)
            .padding(18.0);
        Element::from(container(page).background(t.background)).fill()
    }
}

impl PolkitApp {
    /// The user or the compositor closed a dialog's window: cancel its request.
    fn window_gone(&mut self, window: WindowId, cx: &mut Ctx<Msg>) {
        if let Some(i) = self.open.iter().position(|o| o.window == window) {
            let id = self.open.remove(i).dialog.id;
            // The window is closing already; the agent's Close finds nothing left to close.
            self.with_agent(cx, |agent, _, out| agent.dismiss(id, out));
        }
    }
}

/// Removes the last character and wipes its bytes.
fn backspace(s: &mut String) {
    if let Some((i, _)) = s.char_indices().next_back() {
        // SAFETY: zero bytes are valid UTF-8, and `i` is a character boundary.
        unsafe { s.as_bytes_mut()[i..].fill(0) };
        s.truncate(i);
    }
}

impl App for PolkitApp {
    type Message = Msg;

    fn init(&mut self, cx: &mut Ctx<Msg>) {
        caelum_sysui::pump::attach(self.agent.clone(), cx.proxy(), Msg::Ui);
    }

    fn theme(&self) -> Theme {
        self.theme.clone()
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        match msg {
            Msg::Ui(ui) => self.apply(ui, cx),
            Msg::Submit(id) => self.with_agent(cx, |agent, app, out| {
                if let Some(o) = app.by_id(id) {
                    agent.submit(id, &mut o.answer, out);
                }
            }),
            Msg::Cancel(id) => self.with_agent(cx, |agent, _, out| agent.dismiss(id, out)),
            Msg::Choose(id, i) => self.with_agent(cx, |agent, app, out| {
                if let Some(o) = app.by_id(id) {
                    wipe(&mut o.answer);
                }
                agent.choose(id, i, out);
            }),
            Msg::ToggleDetails(id) => {
                if let Some(o) = self.by_id(id) {
                    o.details = !o.details;
                }
            }
            Msg::Typed => {}
            Msg::Trim => caelum_sysui::memory::trim(),
        }
    }

    fn view(&self, window: WindowId) -> Element<Msg> {
        match self.open.iter().find(|o| o.window == window) {
            Some(o) => self.view_dialog(o),
            None => spacer(),
        }
    }

    fn on_key(&mut self, ke: &KeyEvent, window: WindowId) -> Option<Msg> {
        let o = self.open.iter_mut().find(|o| o.window == window)?;
        let id = o.dialog.id;
        match ke.key {
            Key::Escape => return Some(Msg::Cancel(id)),
            Key::Enter => return Some(Msg::Submit(id)),
            _ => {}
        }
        o.dialog.prompt.as_ref()?;
        if ke.key == Key::Backspace {
            if ke.mods.ctrl {
                wipe(&mut o.answer);
            } else {
                backspace(&mut o.answer);
            }
            return Some(Msg::Typed);
        }
        if ke.mods.ctrl || ke.mods.alt || ke.mods.logo {
            return None;
        }
        let typed = ke.text.as_deref()?;
        if typed.chars().any(char::is_control) || o.answer.len() + typed.len() > MAX_ANSWER {
            return None;
        }
        o.answer.push_str(typed);
        Some(Msg::Typed)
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
