//! `caelum-portal --not-responding --pid PID --windowname CAPTION
//! --applicationname NAME`: KWin's kill prompt. The compositor runs it when a window
//! it asked to close has not answered a ping for the whole kill timeout,
//! places it over that window, and ends it (SIGTERM) when the client
//! answers or the window goes.
//!
//! "Terminate" does what KWin's helper does: it leaves DrKonqi's
//! application-not-responding mark, sends SIGABRT (so a crash handler or
//! coredumpd records the hang), waits up to 4 s for the process to end,
//! then sends SIGKILL. The process is held by a pidfd opened at start, so
//! a recycled pid is never signalled, and its end is seen at once (KWin
//! polls `waitpid` on a process that is not its child, which never
//! reports, so it always waits the full 4 s).

use crate::portal::APP_ID;
use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;
use std::time::Duration;
use wisp::prelude::*;

/// The process was terminated (or was already gone).
pub const TERMINATED: u8 = 0;
/// "Wait Longer", Escape or the window closed.
pub const WAITED: u8 = 1;
/// The arguments were missing or the process could not be held.
pub const USAGE: u8 = 2;

/// `hasPidAborted`: how long SIGABRT gets before SIGKILL.
const ABORT_WAIT: Duration = Duration::from_millis(4000);

/// The command line, as KWin's helper takes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Args {
    pub pid: i32,
    pub window_name: String,
    pub application_name: String,
}

impl Args {
    /// `--pid`, `--windowname` and `--applicationname`, all required (the
    /// helper refuses to start without them).
    pub fn parse(args: &[String]) -> Option<Args> {
        let value = |name: &str| {
            let i = args.iter().position(|a| a == name)?;
            args.get(i + 1).cloned()
        };
        let pid: i32 = value("--pid")?.parse().ok()?;
        let window_name = value("--windowname")?;
        let application_name = value("--applicationname")?;
        (pid > 0 && !window_name.is_empty() && !application_name.is_empty()).then_some(Args {
            pid,
            window_name,
            application_name,
        })
    }
}

/// `KillDialog`: the caption without the application's name after a dash
/// (as Qt appends it), each occurrence.
pub fn caption(window_name: &str, application_name: &str) -> String {
    let mut c = window_name.to_owned();
    for dash in [" \u{2014} ", " \u{2013} ", " - "] {
        c = c.replace(&format!("{dash}{application_name}"), "");
    }
    c
}

/// What the dialog asks.
pub fn question(window_name: &str, application_name: &str) -> String {
    let c = caption(window_name, application_name);
    if c == application_name {
        format!("{application_name} is not responding. Do you want to terminate this application?")
    } else {
        format!(
            "\u{201C}{c}\u{201D} of {application_name} is not responding. Do you want to terminate this application?"
        )
    }
}

/// The warning under the question, in bold.
pub const WARNING: &str =
    "Terminating this application will close all of its windows. Any unsaved data will be lost.";

#[derive(Clone, Debug)]
pub enum Msg {
    Terminate,
    Wait,
    Details,
    /// The termination ended: `Ok` when the process is gone, else errno.
    Done(Result<(), i32>),
}

struct Prompt {
    args: Args,
    pidfd: Rc<OwnedFd>,
    theme: Theme,
    busy: bool,
    details: bool,
    error: Option<String>,
    status: Rc<Cell<u8>>,
}

impl App for Prompt {
    type Message = Msg;

    fn theme(&self) -> Theme {
        self.theme.clone()
    }

    fn update(&mut self, msg: Msg, cx: &mut Ctx<Msg>) {
        match msg {
            Msg::Wait => {
                if !self.busy {
                    self.status.set(WAITED);
                    cx.quit();
                }
            }
            Msg::Details => self.details = !self.details,
            Msg::Terminate => {
                if self.busy {
                    return;
                }
                let pidfd = match self.pidfd.try_clone() {
                    Ok(fd) => fd,
                    Err(e) => {
                        self.error = Some(format!("Could not terminate it: {e}"));
                        return;
                    }
                };
                self.busy = true;
                self.error = None;
                let pid = self.args.pid;
                cx.spawn(move || Msg::Done(terminate(pid, &pidfd)));
            }
            Msg::Done(Ok(())) => {
                self.status.set(TERMINATED);
                cx.quit();
            }
            Msg::Done(Err(errno)) => {
                // Give the user a chance to try again (as KWin does when
                // its privileged retry fails).
                self.busy = false;
                let e = std::io::Error::from_raw_os_error(errno);
                self.error = Some(format!("Could not terminate it: {e}"));
            }
        }
    }

    fn view(&self, _window: WindowId) -> Element<Msg> {
        let name = &self.args.application_name;
        let mut body = vec![
            text(question(&self.args.window_name, name)).into(),
            text(WARNING).bold().into(),
        ];
        let chevron = if self.details {
            IconKind::ChevronUp
        } else {
            IconKind::ChevronDown
        };
        body.push(
            button(row![text("Details"), icon(chevron)].gap(4.0))
                .ghost()
                .on_press(Msg::Details)
                .into(),
        );
        if self.details {
            body.push(text(format!("Process ID: {}", self.args.pid)).muted().into());
        }
        if let Some(e) = &self.error {
            body.push(text(e.clone()).muted().into());
        }
        let mut buttons: Vec<Element<Msg>> = vec![spacer()];
        if self.busy {
            buttons.push(Spinner::new(16.0).into());
            buttons.push(text(format!("Terminating {name}\u{2026}")).into());
        } else {
            buttons.push(
                button(text(format!("Terminate {name}")))
                    .danger()
                    .on_press(Msg::Terminate)
                    .into(),
            );
        }
        buttons.push(
            button(text("Wait Longer"))
                .on_press_maybe((!self.busy).then_some(Msg::Wait))
                .into(),
        );
        let page = column(vec![
            Element::from(column(body).gap(10.0).align(Align::Stretch)).fill(),
            row(buttons).gap(8.0).align(Align::Center).into(),
        ])
        .gap(12.0)
        .padding(18.0);
        Element::from(container(page).background(self.theme.background)).fill()
    }

    fn on_key(&mut self, ke: &KeyEvent, _window: WindowId) -> Option<Msg> {
        match ke.key {
            // "Wait Longer" has the focus: Escape and Enter both wait.
            Key::Escape | Key::Enter => Some(Msg::Wait),
            // The buttons' mnemonics (`&Terminate`, `&Wait Longer`).
            Key::Char('t') if ke.mods.alt => Some(Msg::Terminate),
            Key::Char('w') if ke.mods.alt => Some(Msg::Wait),
            _ => None,
        }
    }
}

/// `pidfd_open(pid)`: the process, held so its pid cannot be recycled
/// under us.
fn open_pidfd(pid: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: plain syscall; the result is checked.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new fd owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// `pidfd_send_signal`; `Err(errno)` on failure.
fn signal(pidfd: &OwnedFd, sig: i32) -> Result<(), i32> {
    // SAFETY: plain syscall on a pidfd we own; no siginfo.
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
    }
    Ok(())
}

/// Whether the process ends within `timeout` (its pidfd turns readable).
fn ends_within(pidfd: &OwnedFd, timeout: Duration) -> bool {
    let mut p = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd.
    let n = unsafe { libc::poll(&mut p, 1, ms) };
    n > 0 && p.revents & libc::POLLIN != 0
}

/// KWin's sequence: the DrKonqi mark, SIGABRT, up to 4 s, SIGKILL. A
/// process already gone counts as terminated.
fn terminate(pid: i32, pidfd: &OwnedFd) -> Result<(), i32> {
    mark_not_responding(pid);
    let gone = |r: Result<(), i32>| match r {
        Err(libc::ESRCH) => Ok(()),
        r => r,
    };
    if signal(pidfd, libc::SIGABRT).is_ok() && ends_within(pidfd, ABORT_WAIT) {
        return Ok(());
    }
    gone(signal(pidfd, libc::SIGKILL))
}

/// `writeApplicationNotResponding`: an empty
/// `$XDG_CACHE_HOME/drkonqi/application-not-responding/
/// $exe.$bootid.$pid.$ms.json`, which DrKonqi reads to tell the crash
/// that follows the SIGABRT is a hang.
fn mark_not_responding(pid: i32) {
    let Some(cache) = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
    else {
        return;
    };
    let dir = cache.join("drkonqi/application-not-responding");
    // `QFileInfo::baseName`: the file name up to its first dot.
    let Some(exe) = std::fs::canonicalize(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .and_then(|n| n.split('.').next().map(str::to_owned))
        .filter(|n| !n.is_empty())
    else {
        return;
    };
    let Ok(boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
        return;
    };
    let boot: String = boot.trim().chars().filter(|c| *c != '-').collect();
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{exe}.{boot}.{pid}.{ms}.json"));
    let _ = std::fs::OpenOptions::new().write(true).create_new(true).open(path);
}

/// Shows the prompt for `args` (the words after `--not-responding`);
/// returns the exit status.
pub fn run(args: &[String]) -> u8 {
    let Some(args) = Args::parse(args) else {
        eprintln!(
            "caelum-portal: --not-responding needs --pid, --windowname and --applicationname; the compositor runs it"
        );
        return USAGE;
    };
    let pidfd = match open_pidfd(args.pid) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("caelum-portal: process {}: {e}", args.pid);
            return USAGE;
        }
    };
    let status = Rc::new(Cell::new(WAITED));
    let app = Prompt {
        args,
        pidfd: Rc::new(pidfd),
        theme: caelum_sysui::theme::load(),
        busy: false,
        details: false,
        error: None,
        status: status.clone(),
    };
    let opts = WindowOptions::new("Not Responding")
        .size(480.0, 220.0)
        .min_size(380.0, 180.0)
        .app_id(APP_ID);
    if let Err(e) = wisp::run(app, opts) {
        eprintln!("caelum-portal: {e}");
        return WAITED;
    }
    status.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_kwins_arguments() {
        let a = Args::parse(&strings(&[
            "--pid",
            "42",
            "--windowname",
            "notes.txt \u{2014} Kate",
            "--applicationname",
            "Kate",
        ]));
        assert_eq!(
            a,
            Some(Args {
                pid: 42,
                window_name: "notes.txt \u{2014} Kate".into(),
                application_name: "Kate".into(),
            })
        );
        assert_eq!(Args::parse(&strings(&["--pid", "0", "--windowname", "a", "--applicationname", "b"])), None);
        assert_eq!(Args::parse(&strings(&["--pid", "7", "--windowname", "a"])), None);
    }

    #[test]
    fn drops_the_application_name_after_a_dash() {
        assert_eq!(caption("notes.txt \u{2014} Kate", "Kate"), "notes.txt");
        assert_eq!(caption("Mozilla \u{2013} Firefox", "Firefox"), "Mozilla");
        assert_eq!(caption("a - Foo - Foo", "Foo"), "a");
        assert_eq!(caption("Kate", "Kate"), "Kate");
    }

    #[test]
    fn asks_as_kwin_does() {
        assert_eq!(
            question("notes.txt \u{2014} Kate", "Kate"),
            "\u{201C}notes.txt\u{201D} of Kate is not responding. Do you want to terminate this application?"
        );
        assert_eq!(
            question("Kate", "Kate"),
            "Kate is not responding. Do you want to terminate this application?"
        );
    }

    #[test]
    fn kills_a_stopped_process_after_the_abort() {
        // Stopped, a process cannot take the SIGABRT; only SIGKILL ends it.
        // The test must never dump core (a crash report on the desktop):
        // the abort goes out only once the stop has taken effect (sent
        // together, the kernel delivers the lower-numbered SIGABRT first),
        // and the child ignores SIGABRT anyway.
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        // SAFETY: only the async-signal-safe `signal` between fork and exec;
        // an ignored signal stays ignored across exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGABRT, libc::SIG_IGN);
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let fd = open_pidfd(child.id() as i32).unwrap();
        assert_eq!(signal(&fd, libc::SIGSTOP), Ok(()));
        let mut status = 0;
        // SAFETY: waits for this test's own child.
        let r = unsafe { libc::waitpid(child.id() as i32, &mut status, libc::WUNTRACED) };
        assert_eq!(r, child.id() as i32);
        assert!(libc::WIFSTOPPED(status));
        assert_eq!(signal(&fd, libc::SIGABRT), Ok(()));
        assert!(!ends_within(&fd, Duration::from_millis(300)));
        assert_eq!(signal(&fd, libc::SIGKILL), Ok(()));
        assert!(ends_within(&fd, Duration::from_secs(2)));
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        // Reaped: the pidfd still names it, so a signal fails with ESRCH
        // instead of reaching a recycled pid.
        assert_eq!(signal(&fd, libc::SIGKILL), Err(libc::ESRCH));
    }
}
