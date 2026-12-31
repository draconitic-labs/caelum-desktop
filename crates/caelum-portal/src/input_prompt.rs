//! `caelum-portal --input-prompt NAME`: asks whether an X11 program may
//! control the keyboard and pointer (XTEST through Xwayland's libei
//! connection). The compositor runs it for a program that is not in
//! `input.remote.xwayland_no_prompt_apps`, as KWin asks for one not in
//! `XwaylandEisNoPromptApps`. The exit status is the answer.
//!
//! The name is what the program calls itself (its argv[0]), so the dialog
//! says so. Enter does not answer: the choice takes a click.

use crate::portal::APP_ID;
use std::cell::Cell;
use std::rc::Rc;
use wisp::prelude::*;

/// Allow this connection.
pub const ALLOW: u8 = 0;
/// Refuse it (also when the window is closed).
pub const DENY: u8 = 1;
/// Allow it and add the name to `input.remote.xwayland_no_prompt_apps`.
pub const ALWAYS: u8 = 10;

#[derive(Clone, Debug)]
pub enum Msg {
    Answer(u8),
}

struct Prompt {
    name: String,
    theme: Theme,
    answer: Rc<Cell<u8>>,
}

/// What the dialog says about program `name`.
pub fn question(name: &str) -> String {
    format!(
        "An X11 program that calls itself \u{201C}{name}\u{201D} asks to control the keyboard and pointer."
    )
}

impl App for Prompt {
    type Message = Msg;

    fn theme(&self) -> Theme {
        self.theme.clone()
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        let Msg::Answer(a) = msg;
        self.answer.set(a);
        cx.quit();
    }

    fn view(&self, _window: WindowId) -> Element<Msg> {
        let buttons = row![
            button(text("Always allow"))
                .secondary()
                .on_press(Msg::Answer(ALWAYS)),
            spacer(),
            button(text("Deny")).secondary().on_press(Msg::Answer(DENY)),
            button(text("Allow")).on_press(Msg::Answer(ALLOW)),
        ]
        .gap(8.0);
        let body = column(vec![
            heading("Allow remote control?").into(),
            text(question(&self.name)).into(),
            text("Allow only if you started it. It could type and click anywhere.")
                .muted()
                .into(),
        ])
        .gap(10.0)
        .align(Align::Stretch);
        let page = column(vec![Element::from(body).fill(), buttons.into()])
            .gap(12.0)
            .padding(18.0);
        Element::from(container(page).background(self.theme.background)).fill()
    }

    fn on_key(&mut self, ke: &KeyEvent, _window: WindowId) -> Option<Msg> {
        (ke.key == Key::Escape).then_some(Msg::Answer(DENY))
    }
}

/// Shows the dialog for program `name`; returns the exit status.
pub fn run(name: &str) -> u8 {
    let answer = Rc::new(Cell::new(DENY));
    let app = Prompt {
        name: name.to_owned(),
        theme: caelum_sysui::theme::load(),
        answer: answer.clone(),
    };
    let opts = WindowOptions::new("Remote Control")
        .size(460.0, 210.0)
        .min_size(360.0, 180.0)
        .app_id(APP_ID);
    if let Err(e) = wisp::run(app, opts) {
        eprintln!("caelum-portal: {e}");
        return DENY;
    }
    answer.get()
}
