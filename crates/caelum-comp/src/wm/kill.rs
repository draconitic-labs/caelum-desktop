//! KWin's kill prompt:
//! a window asked to close that has not answered a ping for the whole kill
//! timeout gets `caelum-portal --not-responding`, which asks whether to
//! terminate its process and does it. One prompt per window; it is placed
//! over the window as its transient (`wm_parent`), and ended (SIGTERM, as
//! `KillPrompt::quit`) when the client answers or the window goes.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};

use smithay::desktop::{Window, WindowSurface};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};

use crate::state::State;

/// A running prompt and the window it asks about.
struct Prompt {
    window: Window,
    child: Child,
}

/// The running prompts (part of `Wm`).
#[derive(Default)]
pub struct Prompts {
    list: Vec<Prompt>,
}

/// The name the prompt shows: the desktop file's `Name=` (as the helper's
/// `KService::serviceByDesktopName`), else the app id or class, else the
/// process's own name.
fn application_name(app_id: &str, pid: i32) -> String {
    super::icons::desktop_value(app_id, "Name")
        .flatten()
        .filter(|n| !n.is_empty())
        .or_else(|| (!app_id.is_empty()).then(|| app_id.to_owned()))
        .or_else(|| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty())
        })
        .unwrap_or_else(|| format!("Process {pid}"))
}

impl State {
    /// The process a prompt asks about: the Wayland client's, or for X11
    /// the X server's record of the client (XRes, KWin's `fetchPid`), never
    /// the window's own `_NET_WM_PID` claim (missing in many clients, and
    /// any number a client likes).
    fn wm_kill_pid(&self, w: &Window) -> Option<i32> {
        match w.underlying_surface() {
            WindowSurface::X11(x) => x.get_client_pid().ok().map(|p| p as i32),
            WindowSurface::Wayland(_) => self.wm_pid(w),
        }
    }

    /// `KillPrompt::start` for `w`, unless one runs for it.
    pub fn wm_kill_prompt(&mut self, w: &Window) {
        if self.wm.kill.list.iter().any(|p| p.window == *w) {
            return;
        }
        // `killProcess`: no prompt without a process to kill; never for
        // the compositor's own windows.
        let Some(pid) = self.wm_kill_pid(w).filter(|p| *p > 0) else {
            return;
        };
        if pid as u32 == std::process::id() {
            return;
        }
        let name = application_name(&super::app_id(w), pid);
        // The helper needs a caption; an untitled window is named by its
        // application ("NAME is not responding").
        let caption = Some(super::title(w))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| name.clone());
        let mut cmd = Command::new("caelum-portal");
        cmd.arg("--not-responding")
            .arg("--pid")
            .arg(pid.to_string())
            .arg("--windowname")
            .arg(&caption)
            .arg("--applicationname")
            .arg(&name)
            .envs(self.child_env())
            .stdin(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("caelum-portal --not-responding: {e}");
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
                        state.wm_kill_prompt_done(id);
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
        tracing::info!(
            pid,
            name,
            "asking whether to terminate an unresponsive application"
        );
        self.wm.kill.list.push(Prompt {
            window: w.clone(),
            child,
        });
    }

    /// `KillPrompt::quit`: the client answered or `w` is gone.
    pub fn wm_kill_prompt_quit(&mut self, w: &Window) {
        for p in self.wm.kill.list.iter().filter(|p| p.window == *w) {
            // Our child, not yet reaped (its pidfd watch reaps it).
            // SAFETY: plain kill(2) on a pid we own.
            unsafe { libc::kill(p.child.id() as i32, libc::SIGTERM) };
        }
    }

    /// The prompt with process `id` ended.
    fn wm_kill_prompt_done(&mut self, id: u32) {
        let list = &mut self.wm.kill.list;
        let Some(i) = list.iter().position(|p| p.child.id() == id) else {
            return;
        };
        let mut p = list.remove(i);
        let code = p.child.wait().ok().and_then(|s| s.code());
        tracing::info!(?code, "kill prompt ended");
    }

    /// The window a prompt asks about, if `w` is that prompt's window
    /// (KWin makes the dialog its transient).
    pub fn wm_kill_prompt_parent(&self, w: &Window) -> Option<Window> {
        if self.wm.kill.list.is_empty() {
            return None;
        }
        let pid = self.wm_pid(w)?;
        let p = self
            .wm
            .kill
            .list
            .iter()
            .find(|p| p.child.id() as i32 == pid)?;
        self.wm.stack.contains(&p.window).then(|| p.window.clone())
    }
}
