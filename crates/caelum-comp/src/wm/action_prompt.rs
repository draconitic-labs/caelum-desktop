//! KWin's `UserActionPrompt` (`useractionprompt.cpp`, 6.8): turning a window
//! fullscreen or taking its title bar away from the window menu starts
//! `kwin_dialog_helper`, which says how to undo it without the mouse and
//! offers to undo it now (exit code 2). Not shown once its "Do not show
//! again" was ticked (`kwin_dialogsrc` `[Notification Messages]`
//! `altf3warning`). One prompt per window; it is placed over the window as
//! its transient (`wm_parent`, by the helper's pid, as the kill prompt is),
//! and ended (SIGTERM, as `UserActionPrompt::quit`) when the window leaves
//! the state or goes.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use caelum_config::kconfig::KConfig;
use caelum_config::{Action, DecorationPolicy};
use smithay::desktop::Window;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};

use super::WmData;
use crate::state::State;

/// KWin's `KWIN_DIALOG_BIN`.
const HELPER: &str = "/usr/libexec/kwin_dialog_helper";

/// What a prompt is about (`UserActionPrompt::Prompt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    FullScreen,
    NoBorder,
}

impl Ask {
    /// The prompt the window menu's `action` on `w` shows, if any
    /// (`UserActionsMenu::slotWindowOperation`): turning fullscreen on, or
    /// taking the title bar away where the user may.
    fn for_menu(action: &Action, w: &Window, no_border_fixed: bool) -> Option<Ask> {
        let d = WmData::get(w);
        match action {
            Action::ToggleFullscreen if !d.fullscreen.get() => Some(Ask::FullScreen),
            Action::ToggleNoBorder
                if d.decoration.get() != DecorationPolicy::None && !no_border_fixed =>
            {
                Some(Ask::NoBorder)
            }
            _ => None,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Ask::FullScreen => "fullscreen",
            Ask::NoBorder => "noborder",
        }
    }

    /// `w` is still in the state the prompt is about.
    fn holds(self, w: &Window) -> bool {
        let d = WmData::get(w);
        match self {
            Ask::FullScreen => d.fullscreen.get(),
            Ask::NoBorder => d.decoration.get() == DecorationPolicy::None,
        }
    }
}

/// A running prompt and the window it is about.
struct Prompt {
    window: Window,
    ask: Ask,
    child: Child,
}

/// The running prompts (part of `Wm`).
#[derive(Default)]
pub struct Prompts {
    list: Vec<Prompt>,
}

/// KConfig's reading of a bool.
fn kconfig_true(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "on" | "yes" | "1"
    )
}

/// "Do not show again" was ticked (`UserActionPrompt::shouldShow`).
fn dont_show_again(rc: &KConfig) -> bool {
    rc.get(&["Notification Messages"], "altf3warning")
        .is_some_and(kconfig_true)
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

impl State {
    /// Hook (the window menu chose `action` for `w`, before it runs):
    /// `UserActionsMenu::showUserActionPrompt`, unless that prompt runs for
    /// `w` already; another prompt for `w` ends.
    pub fn wm_action_prompt(&mut self, w: &Window, action: &Action) {
        let fixed = self.wm_rules_decoration_forced(w);
        let Some(ask) = Ask::for_menu(action, w, fixed) else {
            return;
        };
        let list = &self.wm.action_prompts.list;
        if list.iter().any(|p| p.window == *w && p.ask == ask) {
            return;
        }
        self.wm_action_prompt_quit(w);
        let off = config_home()
            .is_some_and(|h| dont_show_again(&KConfig::open(&h.join("kwin_dialogsrc"))));
        if off || !Path::new(HELPER).exists() {
            return;
        }
        let token = self.ipc_activation_token();
        // The helper parents itself to an xdg-foreign handle; smithay's
        // xdg-foreign exports only what clients export, so Caelum passes
        // the window's KWin uuid (which imports as nothing) and makes the
        // dialog the window's transient by its pid instead.
        let handle = crate::kwin::window_uuid(crate::shell::window_id(w));
        let mut cmd = Command::new(HELPER);
        cmd.args(["-platform", "wayland", "--wid", &handle, "--timestamp", ""])
            .args(["--message", ask.message()])
            .envs(self.child_env())
            .env("XDG_ACTIVATION_TOKEN", token)
            .env_remove("QT_WAYLAND_RECONNECT")
            .stdin(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("{HELPER}: {e}");
                return;
            }
        };
        let id = child.id();
        // SAFETY: pidfd_open on our own child; the result is checked.
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, id, 0) } as RawFd;
        let watched = pidfd >= 0 && {
            // SAFETY: a new fd owned by nobody else.
            let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
            self.loop_handle
                .insert_source(
                    Generic::new(pidfd, Interest::READ, Mode::Level),
                    move |_, _, state| {
                        state.wm_action_prompt_done(id);
                        Ok(PostAction::Remove)
                    },
                )
                .is_ok()
        };
        if !watched {
            // It could never be reaped; no prompt then.
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        self.wm.action_prompts.list.push(Prompt {
            window: w.clone(),
            ask,
            child,
        });
    }

    /// The window a prompt is about, if `w` is that prompt's window.
    pub fn wm_action_prompt_parent(&self, w: &Window) -> Option<Window> {
        let list = &self.wm.action_prompts.list;
        if list.is_empty() {
            return None;
        }
        let pid = self.wm_pid(w)?;
        let p = list.iter().find(|p| p.child.id() as i32 == pid)?;
        self.wm.stack.contains(&p.window).then(|| p.window.clone())
    }

    /// `UserActionPrompt::quit` for `w`'s prompts.
    pub fn wm_action_prompt_quit(&mut self, w: &Window) {
        for p in self
            .wm
            .action_prompts
            .list
            .iter()
            .filter(|p| p.window == *w)
        {
            // Our child, not yet reaped (its pidfd watch reaps it).
            // SAFETY: plain kill(2) on a pid we own.
            unsafe { libc::kill(p.child.id() as i32, libc::SIGTERM) };
        }
    }

    /// Hook (fullscreen or the decoration changed): a prompt about a state
    /// `w` has left ends.
    pub fn wm_action_prompt_check(&mut self, w: &Window) {
        let list = &self.wm.action_prompts.list;
        for p in list.iter().filter(|p| p.window == *w && !p.ask.holds(w)) {
            // SAFETY: plain kill(2) on a pid we own.
            unsafe { libc::kill(p.child.id() as i32, libc::SIGTERM) };
        }
    }

    /// The prompt with process `id` ended; exit code 2 asks to undo
    /// ("Undo Fullscreen", "Restore Border").
    fn wm_action_prompt_done(&mut self, id: u32) {
        let list = &mut self.wm.action_prompts.list;
        let Some(i) = list.iter().position(|p| p.child.id() == id) else {
            return;
        };
        let mut p = list.remove(i);
        let code = p.child.wait().ok().and_then(|s| s.code());
        if code != Some(2) || !self.wm.stack.contains(&p.window) {
            return;
        }
        match p.ask {
            Ask::FullScreen => self.wm_set_fullscreen(&p.window, false, None),
            Ask::NoBorder => self.wm_set_decoration(&p.window, DecorationPolicy::ClientPreference),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn do_not_show_again_is_read_as_kconfig_does() {
        let rc = |t: &str| dont_show_again(&KConfig::parse(t));
        assert!(!rc(""));
        assert!(rc("[Notification Messages]\naltf3warning=true\n"));
        assert!(rc("[Notification Messages]\naltf3warning=On\n"));
        assert!(!rc("[Notification Messages]\naltf3warning=false\n"));
        assert!(!rc("[Other]\naltf3warning=true\n"));
    }
}
