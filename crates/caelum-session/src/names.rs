//! Plasma's session names while the shell is away. caelum-shell serves
//! `org.kde.LogoutPrompt` and `org.kde.Shutdown` and takes them with
//! REPLACE_EXISTING. The session asks for them too, with ALLOW_REPLACEMENT
//! and a place in the queue, so the bus gives them back to the session
//! whenever the shell exits or crashes, and to the shell again when it
//! returns. A name that has an owner is never activated, so Plasma's
//! programs (`ksmserver-logout-greeter`, `plasma-shutdown`: plain `Exec=`
//! activation files in /usr/share/dbus-1/services) do not start in a Caelum
//! session while the shell restarts. Like the shell, the session takes the
//! names at runtime, never through an activation file, and only in its own
//! session.
//!
//! A call that reaches the session waits for the shell, which gets it as soon
//! as it holds the name again ([`pass`]). If the shell does not come back
//! (`--shell-wait`, by default the shell unit's start timeout), the session
//! acts on its own ([`Call::fallback`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};

pub const PROMPT: &str = "org.kde.LogoutPrompt";
pub const PROMPT_PATH: &str = "/LogoutPrompt";
pub const SHUTDOWN: &str = "org.kde.Shutdown";
pub const SHUTDOWN_PATH: &str = "/Shutdown";

/// A call to one of Plasma's session methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    PromptLogout,
    PromptShutDown,
    PromptReboot,
    PromptAll,
    Logout,
    LogoutAndShutdown,
    LogoutAndReboot,
    SaveSession,
}

/// What the session does with a call the shell never came back for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// End the session, as SIGTERM does.
    End,
    /// logind's PowerOff, as Plasma's session backend calls it.
    PowerOff,
    /// logind's Reboot.
    Reboot,
    /// Nothing: a prompt needs the shell to show it, and only the shell
    /// knows the open apps.
    Drop,
}

impl Call {
    pub fn name(self) -> &'static str {
        if self.is_prompt() { PROMPT } else { SHUTDOWN }
    }

    pub fn path(self) -> &'static str {
        if self.is_prompt() {
            PROMPT_PATH
        } else {
            SHUTDOWN_PATH
        }
    }

    pub fn member(self) -> &'static str {
        match self {
            Call::PromptLogout => "promptLogout",
            Call::PromptShutDown => "promptShutDown",
            Call::PromptReboot => "promptReboot",
            Call::PromptAll => "promptAll",
            Call::Logout => "logout",
            Call::LogoutAndShutdown => "logoutAndShutdown",
            Call::LogoutAndReboot => "logoutAndReboot",
            Call::SaveSession => "saveSession",
        }
    }

    fn is_prompt(self) -> bool {
        matches!(
            self,
            Call::PromptLogout | Call::PromptShutDown | Call::PromptReboot | Call::PromptAll
        )
    }

    /// The calls that end the session without a prompt still end it, so
    /// powerdevil's critical-battery shutdown is never lost; the rest are
    /// dropped.
    pub fn fallback(self) -> Fallback {
        match self {
            Call::Logout => Fallback::End,
            Call::LogoutAndShutdown => Fallback::PowerOff,
            Call::LogoutAndReboot => Fallback::Reboot,
            _ => Fallback::Drop,
        }
    }
}

type Deliver = Arc<dyn Fn(Call) + Send + Sync>;

struct LogoutPrompt(Deliver);

#[zbus::interface(name = "org.kde.LogoutPrompt")]
impl LogoutPrompt {
    #[zbus(name = "promptLogout")]
    fn prompt_logout(&self) {
        (self.0)(Call::PromptLogout);
    }

    #[zbus(name = "promptShutDown")]
    fn prompt_shut_down(&self) {
        (self.0)(Call::PromptShutDown);
    }

    #[zbus(name = "promptReboot")]
    fn prompt_reboot(&self) {
        (self.0)(Call::PromptReboot);
    }

    #[zbus(name = "promptAll")]
    fn prompt_all(&self) {
        (self.0)(Call::PromptAll);
    }
}

struct Shutdown(Deliver);

#[zbus::interface(name = "org.kde.Shutdown")]
impl Shutdown {
    #[zbus(name = "logout")]
    fn logout(&self) {
        (self.0)(Call::Logout);
    }

    #[zbus(name = "logoutAndShutdown")]
    fn logout_and_shutdown(&self) {
        (self.0)(Call::LogoutAndShutdown);
    }

    #[zbus(name = "logoutAndReboot")]
    fn logout_and_reboot(&self) {
        (self.0)(Call::LogoutAndReboot);
    }

    #[zbus(name = "saveSession")]
    fn save_session(&self) {
        (self.0)(Call::SaveSession);
    }
}

/// Serves both objects on `conn`, then asks for both names behind the
/// shell: the replies, in the order [`PROMPT`], [`SHUTDOWN`].
pub async fn serve(
    conn: &zbus::Connection,
    deliver: impl Fn(Call) + Send + Sync + 'static,
) -> zbus::Result<[RequestNameReply; 2]> {
    let deliver: Deliver = Arc::new(deliver);
    let server = conn.object_server();
    server
        .at(PROMPT_PATH, LogoutPrompt(deliver.clone()))
        .await?;
    server.at(SHUTDOWN_PATH, Shutdown(deliver)).await?;
    // No DO_NOT_QUEUE: replaced by the shell, the session goes back into
    // the queue and is the owner again when the shell's connection closes.
    let flags = RequestNameFlags::AllowReplacement.into();
    let dbus = DBusProxy::new(conn).await?;
    let prompt = dbus.request_name(PROMPT.try_into()?, flags).await?;
    let shutdown = dbus.request_name(SHUTDOWN.try_into()?, flags).await?;
    Ok([prompt, shutdown])
}

/// How long the shell has to answer a call passed to it.
pub const ANSWER: Duration = Duration::from_secs(1);

/// What [`pass`] did with a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Passed {
    /// The shell answered: it has the call.
    Answered,
    /// The session still owns the name: the shell is away.
    Away,
    /// Another connection owns the name but did not answer in time.
    NoAnswer,
}

/// Passes `call` to its name's owner if that is not `conn`: the shell,
/// back. It waits for the answer until `deadline`, because a first copy
/// can be lost. In `plasma_names_wait_for_the_shell` under load, the
/// stand-in shell, which had just taken the name, never got it in two runs
/// of eleven, likely because zbus starts an object server's reader in a
/// task of its own on first use, beside the name request. Unanswered calls
/// stay held and go again (in one run of the next twenty the second copy
/// arrived, once). So the shell gets a call at least once, which its calls
/// bear: it ignores a second prompt or end while one runs.
pub async fn pass(conn: &zbus::Connection, call: Call, deadline: Instant) -> zbus::Result<Passed> {
    let dbus = DBusProxy::new(conn).await?;
    let owner = match dbus.get_name_owner(call.name().try_into()?).await {
        Ok(o) => o,
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => return Ok(Passed::Away),
        Err(e) => return Err(e.into()),
    };
    if conn.unique_name().is_some_and(|me| *me == *owner) {
        return Ok(Passed::Away);
    }
    // To the well-known name: should the shell vanish on the way, the bus
    // brings the call back to the session, next in the queue.
    let proxy = zbus::proxy::Builder::<zbus::Proxy>::new(conn)
        .destination(call.name())?
        .path(call.path())?
        .interface(call.name())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let answer = async {
        let flags = zbus::proxy::MethodFlags::NoAutoStart.into();
        proxy
            .call_with_flags::<_, _, ()>(call.member(), flags, &())
            .await
            .map(|_| Passed::Answered)
    };
    let late = async {
        async_io::Timer::at(deadline).await;
        Ok(Passed::NoAnswer)
    };
    futures_lite::future::or(answer, late).await
}

/// Plasma's names that report on the session, which the session serves
/// itself, alone (nothing else in a Caelum session asks for them; another
/// owner replacing it keeps them):
/// - `org.kde.plasmashell` at `/MainApplication`: `applicationVersion`
///   of `org.qtproject.Qt.QCoreApplication`, a property every Qt app
///   exports. System Monitor (ksystemstats' osinfo plugin) shows it as the
///   KDE Plasma version, "Unknown" without it; Spectacle and inxi read it
///   too. Caelum runs Plasma's apps, portal, daemons and settings, so the
///   installed Plasma's version is the one ([`plasma_version`]). The
///   shell's other objects there (`/PlasmaShell`'s scripting, wallpaper
///   and OSD calls, which callers already handle failing) are not served.
/// - `org.kde.ksmserver` at `/KSMServer`: `isShuttingDown`, which DrKonqi
///   asks before reporting a crash, so apps that crash while the session
///   ends are not reported. Plasma 6's other methods there serve its own
///   session restore, which Caelum does through the shell.
pub const PLASMASHELL: &str = "org.kde.plasmashell";
pub const KSMSERVER: &str = "org.kde.ksmserver";

struct MainApplication {
    version: String,
}

#[zbus::interface(name = "org.qtproject.Qt.QCoreApplication")]
impl MainApplication {
    #[zbus(property, name = "applicationVersion")]
    fn application_version(&self) -> String {
        self.version.clone()
    }
}

struct KsmServer(Arc<AtomicBool>);

#[zbus::interface(name = "org.kde.KSMServerInterface")]
impl KsmServer {
    #[zbus(name = "isShuttingDown")]
    fn is_shutting_down(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Serves [`PLASMASHELL`] (with a `version`) and [`KSMSERVER`], whose
/// `isShuttingDown` is `ending`; the replies, by name.
pub async fn serve_reports(
    conn: &zbus::Connection,
    version: Option<String>,
    ending: Arc<AtomicBool>,
) -> zbus::Result<Vec<(&'static str, RequestNameReply)>> {
    let server = conn.object_server();
    let flags = RequestNameFlags::AllowReplacement | RequestNameFlags::DoNotQueue;
    let dbus = DBusProxy::new(conn).await?;
    let mut replies = Vec::new();
    if let Some(version) = version {
        server
            .at("/MainApplication", MainApplication { version })
            .await?;
        replies.push((
            PLASMASHELL,
            dbus.request_name(PLASMASHELL.try_into()?, flags).await?,
        ));
    }
    server.at("/KSMServer", KsmServer(ending)).await?;
    replies.push((
        KSMSERVER,
        dbus.request_name(KSMSERVER.try_into()?, flags).await?,
    ));
    Ok(replies)
}

/// The installed Plasma's version: the newest release (the first) in
/// plasma-workspace's AppStream file under the data dirs.
pub fn plasma_version(data_dirs: &[PathBuf]) -> Option<String> {
    data_dirs.iter().find_map(|d| {
        let xml =
            std::fs::read_to_string(d.join("metainfo/org.kde.plasmashell.metainfo.xml")).ok()?;
        let release = xml.split("<release ").nth(1)?.split('>').next()?;
        let v = release.split("version=\"").nth(1)?.split('"').next()?;
        (!v.is_empty()).then(|| v.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plasma_version_is_the_newest_release() {
        let dir = std::env::temp_dir().join(format!("caelum-names-{}", std::process::id()));
        let meta = dir.join("share/metainfo");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(
            meta.join("org.kde.plasmashell.metainfo.xml"),
            "<component><releases>\n  <release version=\"6.8.4\" date=\"2026-12-02\"/>\n  \
             <release version=\"6.8.3\" date=\"2026-11-18\"/>\n</releases></component>\n",
        )
        .unwrap();
        let dirs = [dir.join("none"), dir.join("share")];
        assert_eq!(plasma_version(&dirs).as_deref(), Some("6.8.4"));
        assert_eq!(plasma_version(&dirs[..1]), None);
        std::fs::remove_file(meta.join("org.kde.plasmashell.metainfo.xml")).unwrap();
        std::fs::remove_dir(&meta).unwrap();
        std::fs::remove_dir(dir.join("share")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    /// The calls are Plasma's, at Plasma's paths (`plasma-workspace` 6.8:
    /// `ksmserver-logout-greeter`, `plasma-shutdown`), and only the three
    /// that need no answer act without the shell.
    #[test]
    fn calls_match_plasmas_names() {
        let all = [
            Call::PromptLogout,
            Call::PromptShutDown,
            Call::PromptReboot,
            Call::PromptAll,
            Call::Logout,
            Call::LogoutAndShutdown,
            Call::LogoutAndReboot,
            Call::SaveSession,
        ];
        let seen: Vec<_> = all
            .iter()
            .map(|c| (c.name(), c.path(), c.member(), c.fallback()))
            .collect();
        use Fallback::*;
        assert_eq!(
            seen,
            [
                (PROMPT, "/LogoutPrompt", "promptLogout", Drop),
                (PROMPT, "/LogoutPrompt", "promptShutDown", Drop),
                (PROMPT, "/LogoutPrompt", "promptReboot", Drop),
                (PROMPT, "/LogoutPrompt", "promptAll", Drop),
                (SHUTDOWN, "/Shutdown", "logout", End),
                (SHUTDOWN, "/Shutdown", "logoutAndShutdown", PowerOff),
                (SHUTDOWN, "/Shutdown", "logoutAndReboot", Reboot),
                (SHUTDOWN, "/Shutdown", "saveSession", Drop),
            ]
        );
    }
}
