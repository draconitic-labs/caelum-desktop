//! Plasma's session names, served by the shell in a Caelum session so that
//! what calls them reaches Caelum's prompt and end of the session, not
//! Plasma's programs (libkworkspace's `SessionManagement`, 6.8:
//! powerdevil's power button, lid and critical battery actions, and
//! anything else that asks Plasma to log out).
//!
//! - `org.kde.LogoutPrompt` at `/LogoutPrompt` (`ksmserver-logout-greeter`):
//!   `promptAll` is Ctrl+Alt+Delete's prompt; `promptLogout`,
//!   `promptReboot` and `promptShutDown` the single-choice prompts.
//! - `org.kde.Shutdown` at `/Shutdown` (`plasma-shutdown`): `logout`,
//!   `logoutAndReboot` and `logoutAndShutdown` end the session without a
//!   prompt ([`crate::ending`]); `saveSession` saves the open apps when
//!   `ksmserverrc` `loginMode` is `restoreSavedSession`.
//!
//! The names are taken at runtime and only where the shell may take
//! names ([`bus::may_own_names`]): never by a D-Bus activation file, which
//! would also reach a Plasma session on the same account. The shell takes
//! them with REPLACE_EXISTING from caelum-session, which queues for both
//! (ALLOW_REPLACEMENT) and holds them while the shell restarts, so the bus
//! never activates Plasma's programs in a Caelum session; calls made then
//! reach the shell when it is back (caelum-session's `names`).

use crate::bus::{self, Bus};
use caelum_config::Action;
use std::sync::Arc;

pub const PROMPT: &str = "org.kde.LogoutPrompt";
pub const PROMPT_PATH: &str = "/LogoutPrompt";
pub const SHUTDOWN: &str = "org.kde.Shutdown";
pub const SHUTDOWN_PATH: &str = "/Shutdown";

/// A call, for the shell's UI thread.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// Do what the compositor's shortcut for this action does.
    Action(Action),
    /// Save the open apps for the next login (`saveSession`).
    SaveSession,
}

type Deliver = Arc<dyn Fn(Call) + Send + Sync>;

struct LogoutPrompt(Deliver);

#[zbus::interface(name = "org.kde.LogoutPrompt")]
impl LogoutPrompt {
    #[zbus(name = "promptLogout")]
    fn prompt_logout(&self) {
        (self.0)(Call::Action(Action::LogoutConfirm));
    }

    #[zbus(name = "promptShutDown")]
    fn prompt_shut_down(&self) {
        (self.0)(Call::Action(Action::PowerOffConfirm));
    }

    #[zbus(name = "promptReboot")]
    fn prompt_reboot(&self) {
        (self.0)(Call::Action(Action::RebootConfirm));
    }

    #[zbus(name = "promptAll")]
    fn prompt_all(&self) {
        (self.0)(Call::Action(Action::LogoutPrompt));
    }
}

struct Shutdown(Deliver);

#[zbus::interface(name = "org.kde.Shutdown")]
impl Shutdown {
    #[zbus(name = "logout")]
    fn logout(&self) {
        (self.0)(Call::Action(Action::Logout));
    }

    #[zbus(name = "logoutAndShutdown")]
    fn logout_and_shutdown(&self) {
        (self.0)(Call::Action(Action::PowerOff));
    }

    #[zbus(name = "logoutAndReboot")]
    fn logout_and_reboot(&self) {
        (self.0)(Call::Action(Action::Reboot));
    }

    #[zbus(name = "saveSession")]
    fn save_session(&self) {
        (self.0)(Call::SaveSession);
    }
}

/// Serves both interfaces and takes both names. Returns how many of the
/// two names the shell owns.
pub async fn run(deliver: impl Fn(Call) + Send + Sync + 'static) -> usize {
    if !bus::may_own_names(Bus::Session) {
        return 0;
    }
    let deliver: Deliver = Arc::new(deliver);
    let served = async {
        bus::serve(Bus::Session, PROMPT_PATH, LogoutPrompt(deliver.clone())).await?;
        bus::serve(Bus::Session, SHUTDOWN_PATH, Shutdown(deliver)).await
    };
    if let Err(e) = served.await {
        eprintln!("caelum-shell: {PROMPT}, {SHUTDOWN}: {e}");
        return 0;
    }
    let mut owned = 0;
    for name in [PROMPT, SHUTDOWN] {
        match bus::request_name(Bus::Session, name).await {
            Ok(
                zbus::fdo::RequestNameReply::PrimaryOwner
                | zbus::fdo::RequestNameReply::AlreadyOwner,
            ) => owned += 1,
            Ok(reply) => eprintln!("caelum-shell: {name}: {reply:?} (another owner has it)"),
            Err(e) => eprintln!("caelum-shell: {name}: {e}"),
        }
    }
    owned
}
