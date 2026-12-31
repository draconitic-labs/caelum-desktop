//! The session's D-Bus calls: the systemd user manager, the bus driver's
//! activation environment, and logind.

use crate::autostart::Launch;
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::time::Duration;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, Value};

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub trait Systemd {
    fn set_environment(&self, assignments: &[&str]) -> zbus::Result<()>;
    fn unset_and_set_environment(&self, names: &[&str], assignments: &[&str]) -> zbus::Result<()>;
    fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn start_transient_unit(
        &self,
        name: &str,
        mode: &str,
        properties: &[(&str, Value<'_>)],
        aux: &[(&str, &[(&str, Value<'_>)])],
    ) -> zbus::Result<OwnedObjectPath>;
    fn subscribe(&self) -> zbus::Result<()>;
    #[zbus(signal)]
    fn job_removed(
        &self,
        id: u32,
        job: zbus::zvariant::ObjectPath<'_>,
        unit: &str,
        result: &str,
    ) -> zbus::Result<()>;
    #[zbus(property)]
    fn environment(&self) -> zbus::Result<Vec<String>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub trait Login {
    fn get_session(&self, id: &str) -> zbus::Result<OwnedObjectPath>;
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<OwnedObjectPath>;
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<OwnedFd>;
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    fn reboot(&self, interactive: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
pub trait LoginSession {
    fn set_locked_hint(&self, locked: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    fn lock(&self) -> zbus::Result<()>;
    #[zbus(signal)]
    fn unlock(&self) -> zbus::Result<()>;
}

/// The session bus side: the user manager and the activation environment.
pub struct User<'a> {
    pub systemd: SystemdProxy<'a>,
    pub driver: zbus::fdo::DBusProxy<'a>,
}

impl<'a> User<'a> {
    pub async fn new(conn: &zbus::Connection) -> zbus::Result<User<'a>> {
        // Uncached: `Environment` must be read when asked, and systemd does
        // not announce its changes.
        let systemd = SystemdProxy::builder(conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        Ok(User {
            systemd,
            driver: zbus::fdo::DBusProxy::new(conn).await?,
        })
    }

    /// The manager's environment now, as `NAME=value` lines.
    pub async fn snapshot(&self) -> zbus::Result<Vec<String>> {
        self.systemd
            .inner()
            .get_property::<Vec<String>>("Environment")
            .await
    }

    /// Imports `vars` into both the user manager and the activation
    /// environment, the two calls in flight together.
    pub async fn import(&self, vars: &[(&str, &str)]) -> zbus::Result<()> {
        let lines: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        let (a, b) = futures_lite::future::zip(
            self.systemd.set_environment(&refs),
            self.driver.update_activation_environment(map),
        )
        .await;
        a?;
        b.map_err(Into::into)
    }

    /// Puts the manager's environment back to `snapshot` exactly
    /// (`restore_exact`: every name set now is unset, then the snapshot is
    /// applied), and empties `display` in the activation environment, which
    /// has no unset.
    pub async fn restore(&self, snapshot: &[String], display: &[&str]) -> zbus::Result<()> {
        let now = self.snapshot().await?;
        let names: Vec<&str> = now
            .iter()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k))
            .collect();
        let set: Vec<&str> = snapshot.iter().map(String::as_str).collect();
        self.systemd.unset_and_set_environment(&names, &set).await?;
        if !display.is_empty() {
            let map: HashMap<&str, &str> = display.iter().map(|k| (*k, "")).collect();
            self.driver.update_activation_environment(map).await?;
        }
        Ok(())
    }

    pub async fn start(&self, unit: &str) -> zbus::Result<OwnedObjectPath> {
        self.systemd.start_unit(unit, "replace").await
    }

    /// Stops `unit` and waits for the job to finish, at most `timeout`.
    pub async fn stop_and_wait(&self, unit: &str, timeout: Duration) -> zbus::Result<bool> {
        self.systemd.subscribe().await?;
        let mut removed = self.systemd.receive_job_removed().await?;
        let job = self.systemd.stop_unit(unit, "replace").await?;
        let wait = async {
            while let Some(sig) = removed.next().await {
                if sig.args().is_ok_and(|a| a.job.as_str() == job.as_str()) {
                    return true;
                }
            }
            false
        };
        let timer = async {
            async_io::Timer::after(timeout).await;
            false
        };
        Ok(futures_lite::future::or(wait, timer).await)
    }

    /// Starts an autostart entry as a transient unit, as systemd's
    /// xdg-autostart generator would have, but decided in-process.
    pub async fn start_app(&self, app: &Launch) -> zbus::Result<String> {
        let unit = format!(
            "app-caelum-{}@autostart.service",
            unit_escape(app.id.trim_end_matches(".desktop"))
        );
        let exec: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![(
            app.argv[0].as_str(),
            app.argv.iter().map(String::as_str).collect(),
            vec!["no-env-expand"],
        )];
        let graphical = vec!["graphical-session.target"];
        let mut props: Vec<(&str, Value)> = vec![
            ("Description", Value::from(app.name.as_str())),
            ("Type", Value::from("exec")),
            ("ExitType", Value::from("cgroup")),
            ("ExecStartEx", Value::from(exec)),
            ("Slice", Value::from("app.slice")),
            ("CollectMode", Value::from("inactive-or-failed")),
            ("TimeoutStopUSec", Value::from(5_000_000u64)),
            ("PartOf", Value::from(graphical.clone())),
            ("After", Value::from(graphical)),
        ];
        if let Some(dir) = &app.workdir {
            props.push(("WorkingDirectory", Value::from(format!("-{dir}"))));
        }
        self.systemd
            .start_transient_unit(&unit, "fail", &props, &[])
            .await?;
        Ok(unit)
    }

    /// Moves the compositor out of the login session's scope, where it
    /// shares one CPU weight with whatever else the login started and has
    /// no memory protection, into a scope of its own under `session.slice`,
    /// beside PipeWire and the portals: where Plasma runs KWin
    /// (`plasma-kwin_wayland.service`, `Slice=session.slice`). The scope
    /// gets the slice's CPU and IO weight (500 with uresourced, against
    /// 100 for `app.slice`), and its memory is never swapped
    /// (`MemorySwapMax=0`): the compositor's few hundred megabytes of
    /// anonymous memory are what every frame touches, and swapped out they
    /// stall input and frames when memory is short. `MemoryMin` keeps the
    /// pages of its program and libraries too, out of the 250 MB uresourced
    /// guarantees the slice. Without it they were dropped and read again all
    /// day, and one such read stopped the screen for up to two seconds
    /// while others wrote to the disk.
    /// Only `pid` moves, so it is called before the compositor starts
    /// Xwayland. The scope is not bound to the session's target: the
    /// session alone ends the compositor. A scope left by a compositor
    /// that just crashed may not be collected yet, so a restart that
    /// finds the name taken uses one with the pid.
    pub async fn scope_compositor(&self, pid: u32) -> zbus::Result<String> {
        let props: Vec<(&str, Value)> = vec![
            ("Description", Value::from("Caelum compositor")),
            ("PIDs", Value::from(vec![pid])),
            ("Slice", Value::from("session.slice")),
            ("MemorySwapMax", Value::from(0u64)),
            ("MemoryMin", Value::from(COMP_MEMORY)),
            ("CollectMode", Value::from("inactive-or-failed")),
        ];
        let first = "caelum-comp.scope".to_owned();
        match self
            .systemd
            .start_transient_unit(&first, "fail", &props, &[])
            .await
        {
            Err(zbus::Error::MethodError(name, ..)) if name.as_str() == UNIT_EXISTS => {
                let unit = format!("caelum-comp-{pid}.scope");
                self.systemd
                    .start_transient_unit(&unit, "fail", &props, &[])
                    .await?;
                Ok(unit)
            }
            Err(e) => Err(e),
            Ok(_) => Ok(first),
        }
    }
}

/// What the compositor and Xwayland use: about 65 MB of data, 25 of shared
/// buffers, 15 in the kernel and 65 of programs and libraries, with 30 to
/// spare. Their data is never swapped, so whatever is short here comes out of
/// the programs' pages. With the shell's 50 MB this is all the slice has.
const COMP_MEMORY: u64 = 200 << 20;

/// systemd's error for a unit name that is taken.
pub const UNIT_EXISTS: &str = "org.freedesktop.systemd1.UnitExists";

/// systemd's unit name escaping: `[A-Za-z0-9:_.]` stay, `/` becomes `-`,
/// everything else (and a leading `.`) becomes `\xNN`.
pub fn unit_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'/' => out.push('-'),
            b'.' if i == 0 => out.push_str("\\x2e"),
            b if b.is_ascii_alphanumeric() || b == b':' || b == b'_' || b == b'.' => {
                out.push(b as char)
            }
            b => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

/// The keys powerdevil takes from logind, less the lid (`Logind::inhibit_keys`).
pub const KEYS: &str = "handle-power-key:handle-suspend-key:handle-hibernate-key";

/// logind: this session's object and the sleep signal.
pub struct Logind<'a> {
    pub manager: LoginProxy<'a>,
    pub session: LoginSessionProxy<'a>,
}

impl<'a> Logind<'a> {
    pub async fn new(conn: &zbus::Connection) -> zbus::Result<Logind<'a>> {
        let manager = LoginProxy::new(conn).await?;
        let path = match std::env::var("XDG_SESSION_ID") {
            Ok(id) if !id.is_empty() => manager.get_session(&id).await?,
            _ => manager.get_session_by_pid(std::process::id()).await?,
        };
        let session = LoginSessionProxy::builder(conn).path(path)?.build().await?;
        Ok(Logind { manager, session })
    }

    /// A delay lock on sleep, so the screen is locked before the machine
    /// sleeps. Closing the fd releases it.
    pub async fn inhibit_sleep(&self) -> zbus::Result<OwnedFd> {
        self.manager
            .inhibit("sleep", "Caelum", "Lock the screen before sleep", "delay")
            .await
    }

    /// A block lock on logind's own handling of the power, suspend and
    /// hibernate keys, as powerdevil takes in Plasma: the compositor gets
    /// them as `XF86PowerOff`, `XF86Sleep` and `XF86Suspend` and does what
    /// the user's powerdevil settings say (by default the power key shows
    /// the logout prompt). Without it logind powers off on the power key.
    /// The lid stays with logind: Caelum has no lid handling. Closing the
    /// fd, or the process ending, releases it.
    pub async fn inhibit_keys(&self) -> zbus::Result<OwnedFd> {
        self.manager
            .inhibit(KEYS, "Caelum", "Caelum handles the power keys", "block")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_matches_systemd() {
        // Names as systemd-xdg-autostart-generator produced them on this machine.
        assert_eq!(
            unit_escape("geoclue-demo-agent"),
            "geoclue\\x2ddemo\\x2dagent"
        );
        assert_eq!(unit_escape("org.kde.kalendarac"), "org.kde.kalendarac");
        assert_eq!(
            unit_escape("com.abdownloadmanager"),
            "com.abdownloadmanager"
        );
        assert_eq!(unit_escape(".x y"), "\\x2ex\\x20y");
    }
}
