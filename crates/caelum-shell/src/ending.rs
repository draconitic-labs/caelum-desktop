//! Ending the session as Plasma does, for Log Out, Restart and Shut Down
//! (plasma-workspace 6.8 `plasma-shutdown`, KWin 6.8 `sm.cpp`):
//!
//! 1. A second request while one runs is ignored (`Shutdown::startLogout`).
//! 2. The apps that are open are saved for the next login, unless
//!    `ksmserverrc [General] loginMode` says otherwise
//!    (`plasma-fallback-session-save`; [`save`]). Plasma's
//!    `plasma-fallback-session-restore`, which caelum-session runs at
//!    login, starts them again. With `loginMode=restoreSavedSession` the
//!    list is saved on request instead (`org.kde.Shutdown.saveSession`,
//!    [`crate::session_bus`]).
//! 3. Every Wayland window is asked to close, so each app ends as when its
//!    own window is closed: it saves its state or asks about unsaved work.
//!    X11 windows are not asked, as in KWin (`closeWaylandWindows`).
//! 4. Once they have all gone the session ends, restarts or shuts down.
//!    After 10 s a notice lists the apps still open, with "Cancel Logout"
//!    and "Log Out Anyway"; closing the notice cancels. After 2 minutes
//!    the session ends anyway.
//! 5. Before it ends, the logout sound plays when it is on
//!    (ksmserver's `exitkde`, [`crate::sound::logout`]), and the session
//!    ends once it has played, or after [`LOGOUT_SOUND_MAX`] (`logout.cpp`).
//!
//! Proof obligations: `proofs/SessionServices.lean`, part B
//! (one decision, by 2 minutes) and part C (each app saved once).

use crate::bus::{self, Bus, Task};
use crate::widget::Msg;
use crate::wm::{Choice, WmMsg};
use caelum_config::Action;
use caelum_config::kconfig::{Cascade, KConfig};
use caelum_ipc::WindowInfo;
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use wisp::Ctx;
use zbus::zvariant::Value;
use zbus::{MatchRule, MessageStream};

/// When the notice listing the apps still open appears.
pub const NOTICE_AFTER: Duration = Duration::from_secs(10);
/// When the session ends whatever is still open.
pub const DEADLINE: Duration = Duration::from_secs(120);
/// The longest the logout sound holds the end back (ksmserver's 5 s).
pub const LOGOUT_SOUND_MAX: Duration = Duration::from_secs(5);

/// The notice's buttons (action keys).
pub const CANCEL: &str = "cancel";
pub const ANYWAY: &str = "anyway";

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// What leaves the session without asking first: the shortcuts the
/// compositor hands to the shell ("Log Out Without Confirmation" and the
/// like, or the power button set to shut down).
pub fn choice_for(action: &Action) -> Option<Choice> {
    Some(match action {
        Action::Logout => Choice::LogOut,
        Action::Reboot => Choice::Restart,
        Action::PowerOff => Choice::ShutDown,
        _ => return None,
    })
}

/// Whether `choice` ends the session (the others only lock or sleep).
pub fn ends(choice: Choice) -> bool {
    matches!(choice, Choice::LogOut | Choice::Restart | Choice::ShutDown)
}

/// Where the saved session is kept and where `ksmserverrc` is read.
#[derive(Clone, Debug)]
pub struct SessionFiles {
    /// `plasmasessionrestorestaterc` in `$XDG_STATE_HOME`, KConfig's
    /// `openStateConfig()` for `plasmasessionrestore`, shared with Plasma.
    pub state: PathBuf,
    /// `$XDG_CONFIG_HOME`, then each of `$XDG_CONFIG_DIRS`.
    pub config_dirs: Vec<PathBuf>,
}

impl SessionFiles {
    pub fn from_env() -> SessionFiles {
        let mut config_dirs = vec![caelum_config::paths::config_home()];
        let dirs = std::env::var("XDG_CONFIG_DIRS").unwrap_or_default();
        let dirs: Vec<PathBuf> = dirs
            .split(':')
            .filter(|d| d.starts_with('/'))
            .map(PathBuf::from)
            .collect();
        if dirs.is_empty() {
            config_dirs.push("/etc/xdg".into());
        } else {
            config_dirs.extend(dirs);
        }
        SessionFiles {
            state: caelum_config::paths::state_home().join("plasmasessionrestorestaterc"),
            config_dirs,
        }
    }

    fn ksmserverrc(&self) -> Cascade {
        Cascade(
            self.config_dirs
                .iter()
                .map(|d| KConfig::open(&d.join("ksmserverrc")))
                .collect(),
        )
    }
}

/// The groups `plasma-fallback-session-save` writes: window `i` with a
/// desktop file gets group `i`, unless an earlier window had the same
/// file or `excludeApps` names it.
pub fn saved_apps(ids: &[Option<String>], exclude: &[&str]) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let Some(id) = id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        if out.iter().any(|(_, s)| s == id) || exclude.contains(&id) {
            continue;
        }
        out.push((i, id.to_owned()));
    }
    out
}

/// When Plasma saves the list of open apps, by `ksmserverrc [General]
/// loginMode` (`plasma-shutdown`'s `ksmServerComplete` and `saveSession`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Save {
    /// At the end of the session, for `restorePreviousLogout` (the default).
    AtEnd,
    /// When asked (`saveSession`), for `restoreSavedSession`.
    OnRequest,
}

impl Save {
    fn login_mode(self) -> &'static str {
        match self {
            Save::AtEnd => "restorePreviousLogout",
            Save::OnRequest => "restoreSavedSession",
        }
    }
}

/// Writes the apps open now (their desktop file ids, window by window) as
/// Plasma's save does, replacing the last saved list. Does nothing unless
/// `loginMode` is the one `when` saves for.
pub fn save(files: &SessionFiles, ids: &[Option<String>], when: Save) -> std::io::Result<()> {
    let rc = files.ksmserverrc();
    let mode = rc
        .get(&["General"], "loginMode")
        .unwrap_or("restorePreviousLogout");
    if mode != when.login_mode() {
        return Ok(());
    }
    let exclude: Vec<&str> = rc
        .get(&["General"], "excludeApps")
        .unwrap_or("")
        .split([',', ':'])
        .filter(|s| !s.is_empty())
        .collect();
    let mut text = String::new();
    for (i, id) in saved_apps(ids, &exclude) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[{i}]\nappId={id}\n"));
    }
    if let Some(dir) = files.state.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Whole or not at all, as KConfig's QSaveFile.
    let mut tmp = files.state.clone().into_os_string();
    tmp.push(".caelum-new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &files.state)
}

/// A running end of the session.
pub struct Ending {
    pub choice: Choice,
    pub generation: u64,
    /// The Wayland windows asked to close and still open, with what the
    /// notice calls their apps.
    pub open: Vec<(u64, String)>,
    /// The notice's id, once shown.
    pub notice: Option<u32>,
    /// The text last sent for the notice.
    sent: String,
    /// Hears the notice's buttons for as long as it lives.
    listen: Option<Task<()>>,
}

/// The application entry of a window, by its app id.
fn entry<'a>(
    index: &'a crate::apps::AppIndex,
    w: &WindowInfo,
) -> Option<&'a std::sync::Arc<crate::apps::DesktopEntry>> {
    (!w.app_id.is_empty())
        .then(|| index.for_app_id(&w.app_id))
        .flatten()
}

/// [`save`] for the windows open now; a failure is logged.
pub fn save_windows(files: &SessionFiles, windows: &[WindowInfo], when: Save) {
    let index = crate::apps::index();
    let ids: Vec<Option<String>> = windows
        .iter()
        .map(|w| entry(&index, w).map(|e| e.id.clone()))
        .collect();
    if let Err(e) = save(files, &ids, when) {
        eprintln!(
            "caelum-shell: cannot save the session to {}: {e}",
            files.state.display()
        );
    }
}

impl Ending {
    /// Saves the session and lists the windows to close. The caller sends
    /// `CloseWindow` for each of [`Ending::open`].
    pub fn start(
        choice: Choice,
        generation: u64,
        windows: &[WindowInfo],
        files: Option<&SessionFiles>,
    ) -> Ending {
        if let Some(files) = files {
            save_windows(files, windows, Save::AtEnd);
        }
        let index = crate::apps::index();
        let open = windows
            .iter()
            .filter(|w| !w.xwayland)
            .map(|w| {
                let name = entry(&index, w).map_or_else(|| w.title.clone(), |e| e.name.clone());
                (w.id, name)
            })
            .collect();
        Ending {
            choice,
            generation,
            open,
            notice: None,
            sent: String::new(),
            listen: None,
        }
    }

    /// KWin's text: each app still open once.
    pub fn notice_text(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        for (_, n) in &self.open {
            if !names.contains(&n.as_str()) {
                names.push(n);
            }
        }
        let list: Vec<String> = names.iter().map(|n| format!("• {n}")).collect();
        format!(
            "The following applications did not close:\n{}\nLogging out anyway in 2 minutes.",
            list.join("\n")
        )
    }

    /// Shows the notice and hears its buttons: `EndingShown` with its id,
    /// then one `EndingAnswer`.
    pub fn show_notice(&mut self, cx: &mut Ctx<Msg>) {
        let proxy = cx.proxy();
        let generation = self.generation;
        let summary = self.choice_summary();
        let body = self.notice_text();
        self.sent = body.clone();
        self.listen = Some(bus::spawn(async move {
            let Ok(conn) = bus::connection(Bus::Session).await else {
                return;
            };
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(DEST)
                .and_then(|b| b.path(PATH))
                .map(|b| b.build());
            let Ok(rule) = rule else { return };
            // Listen first, so no answer comes before the subscription.
            let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, Some(64)).await else {
                return;
            };
            let id = match notify(&conn, 0, summary, &body).await {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("caelum-shell: cannot show the logout notice: {e}");
                    return;
                }
            };
            proxy.send(Msg::Wm(WmMsg::EndingShown(generation, id)));
            while let Some(m) = stream.next().await {
                let Ok(m) = m else { continue };
                let member = m.header().member().map(|m| m.to_string());
                let answer = match member.as_deref() {
                    Some("ActionInvoked") => match m.body().deserialize::<(u32, String)>() {
                        Ok((i, key)) if i == id => key == ANYWAY,
                        _ => continue,
                    },
                    Some("NotificationClosed") => match m.body().deserialize::<(u32, u32)>() {
                        Ok((i, _)) if i == id => false,
                        _ => continue,
                    },
                    _ => continue,
                };
                proxy.send(Msg::Wm(WmMsg::EndingAnswer(generation, answer)));
                return;
            }
        }));
    }

    /// The notice follows the windows still open.
    pub fn update_notice(&mut self) {
        let Some(id) = self.notice else { return };
        let body = self.notice_text();
        if body == self.sent {
            return;
        }
        self.sent = body.clone();
        let summary = self.choice_summary();
        bus::spawn(async move {
            if let Ok(conn) = bus::connection(Bus::Session).await {
                let _ = notify(&conn, id, summary, &body).await;
            }
        })
        .detach();
    }

    /// Takes the notice away, unless the server already did (a button).
    pub fn close_notice(&mut self) {
        let listen = self.listen.take();
        if let Some(id) = self.notice.take() {
            close_notice_by_id(id);
        } else if let Some(t) = listen {
            // A notice on its way: its id still arrives (`EndingShown`),
            // finds no ending, and takes it away again.
            t.detach();
        }
    }

    fn choice_summary(&self) -> &'static str {
        match self.choice {
            Choice::Restart => "Restarting",
            Choice::ShutDown => "Shutting down",
            _ => "Logging out",
        }
    }
}

/// Takes notice `id` away.
pub fn close_notice_by_id(id: u32) {
    bus::spawn(async move {
        if let Ok(conn) = bus::connection(Bus::Session).await {
            let _ = conn
                .call_method(Some(DEST), PATH, Some(DEST), "CloseNotification", &(id,))
                .await;
        }
    })
    .detach();
}

/// A persistent notice with KWin's two buttons; the server's id for it.
async fn notify(
    conn: &zbus::Connection,
    replaces: u32,
    summary: &str,
    body: &str,
) -> zbus::Result<u32> {
    let actions = vec![CANCEL, "Cancel Logout", ANYWAY, "Log Out Anyway"];
    let hints: HashMap<&str, Value> = HashMap::new();
    let reply = conn
        .call_method(
            Some(DEST),
            PATH,
            Some(DEST),
            "Notify",
            &(
                "Caelum",
                replaces,
                "system-log-out",
                summary,
                body,
                actions,
                hints,
                0i32,
            ),
        )
        .await?;
    reply.body().deserialize::<u32>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[Option<&str>]) -> Vec<Option<String>> {
        v.iter().map(|s| s.map(str::to_owned)).collect()
    }

    #[test]
    fn each_app_once_by_window_index_without_the_excluded() {
        let got = saved_apps(
            &ids(&[
                Some("org.kde.dolphin.desktop"),
                None,
                Some("firefox.desktop"),
                Some("org.kde.dolphin.desktop"),
                Some(""),
                Some("org.kde.konsole.desktop"),
            ]),
            &["org.kde.konsole.desktop"],
        );
        assert_eq!(
            got,
            vec![
                (0, "org.kde.dolphin.desktop".to_owned()),
                (2, "firefox.desktop".to_owned()),
            ]
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = caelum_config::paths::cache_home()
            .join(format!("caelum-test/ending-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn save_writes_plasmas_file_and_follows_ksmserverrc() {
        let root = scratch("save");
        let user = root.join("config");
        let sys = root.join("xdg");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&sys).unwrap();
        let files = SessionFiles {
            state: root.join("state/plasmasessionrestorestaterc"),
            config_dirs: vec![user.clone(), sys.clone()],
        };
        let open = ids(&[
            Some("org.kde.dolphin.desktop"),
            Some("org.kde.konsole.desktop"),
            Some("firefox.desktop"),
        ]);
        // No ksmserverrc: Plasma's defaults.
        save(&files, &open, Save::AtEnd).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files.state).unwrap(),
            "[0]\nappId=org.kde.dolphin.desktop\n\n[1]\nappId=org.kde.konsole.desktop\n\n[2]\nappId=firefox.desktop\n"
        );
        // A system default excludes one; the user's file wins over it.
        std::fs::write(
            sys.join("ksmserverrc"),
            "[General]\nexcludeApps=org.kde.konsole.desktop:xterm\nloginMode=emptySession\n",
        )
        .unwrap();
        std::fs::write(
            user.join("ksmserverrc"),
            "[General]\nloginMode=restorePreviousLogout\n",
        )
        .unwrap();
        save(&files, &open[..2], Save::AtEnd).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files.state).unwrap(),
            "[0]\nappId=org.kde.dolphin.desktop\n"
        );
        // Another login mode leaves the last list alone.
        std::fs::write(
            user.join("ksmserverrc"),
            "[General]\nloginMode=emptySession\n",
        )
        .unwrap();
        save(&files, &ids(&[]), Save::AtEnd).unwrap();
        save(&files, &ids(&[]), Save::OnRequest).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files.state).unwrap(),
            "[0]\nappId=org.kde.dolphin.desktop\n"
        );
        // A saved session: saved when asked, never at the end.
        std::fs::write(
            user.join("ksmserverrc"),
            "[General]\nloginMode=restoreSavedSession\n",
        )
        .unwrap();
        save(&files, &open[2..], Save::AtEnd).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files.state).unwrap(),
            "[0]\nappId=org.kde.dolphin.desktop\n"
        );
        save(&files, &open[2..], Save::OnRequest).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files.state).unwrap(),
            "[0]\nappId=firefox.desktop\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_notice_lists_each_app_once() {
        let e = Ending {
            choice: Choice::LogOut,
            generation: 1,
            open: vec![
                (1, "Dolphin".into()),
                (2, "Kate".into()),
                (3, "Dolphin".into()),
            ],
            notice: None,
            sent: String::new(),
            listen: None,
        };
        assert_eq!(
            e.notice_text(),
            "The following applications did not close:\n• Dolphin\n• Kate\nLogging out anyway in 2 minutes."
        );
    }
}
