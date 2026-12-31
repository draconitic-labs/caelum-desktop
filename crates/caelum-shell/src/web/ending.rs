//! The end of the session: its windows close and the page goes dark.

use crate::widget::Msg;
use crate::wm::Choice;
use caelum_config::Action;
use caelum_ipc::WindowInfo;
use std::time::Duration;
use wisp::Ctx;

pub const NOTICE_AFTER: Duration = Duration::from_secs(10);
pub const DEADLINE: Duration = Duration::from_secs(120);
pub const LOGOUT_SOUND_MAX: Duration = Duration::from_secs(5);

pub fn choice_for(action: &Action) -> Option<Choice> {
    Some(match action {
        Action::Logout => Choice::LogOut,
        Action::Reboot => Choice::Restart,
        Action::PowerOff => Choice::ShutDown,
        _ => return None,
    })
}

pub fn ends(choice: Choice) -> bool {
    matches!(choice, Choice::LogOut | Choice::Restart | Choice::ShutDown)
}

#[derive(Clone, Debug)]
pub struct SessionFiles;

pub enum Save {
    OnRequest,
}

pub struct Ending {
    pub choice: Choice,
    pub generation: u64,
    pub open: Vec<(u64, String)>,
    pub notice: Option<u32>,
}

pub fn save_windows(_: &SessionFiles, _: &[WindowInfo], _: Save) {}

impl Ending {
    pub fn start(choice: Choice, generation: u64, windows: &[WindowInfo], _: Option<&SessionFiles>) -> Ending {
        let open = windows.iter().map(|w| (w.id, w.title.clone())).collect();
        Ending { choice, generation, open, notice: None }
    }
    pub fn show_notice(&mut self, _: &mut Ctx<Msg>) {}
    pub fn update_notice(&mut self) {}
    pub fn close_notice(&mut self) {}
}

pub fn close_notice_by_id(_: u32) {}
