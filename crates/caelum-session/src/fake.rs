//! `--nested`: a private bus with stand-ins for the systemd user manager
//! and logind, so the whole start-up and shutdown can run without touching
//! the user's real session bus, user manager or login session.
//!
//! The private `dbus-daemon` gets a config with no service directories, so
//! it cannot activate anything, and a minimal environment, so nothing it
//! might start could reach the user's display.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

/// A private `dbus-daemon` that never outlives the session.
///
/// It gets the parent-death signal every child of the session gets, so
/// the kernel stops it however the session ends, SIGKILL included. Exec
/// would move `dbus-daemon` into its own SELinux domain
/// (`unconfined_dbusd_t`), and that transition clears the signal: a bus
/// whose parent was SIGKILLed then ran on under `systemd --user`. So the
/// bus is started in the session's own domain ([`same_domain`]). A shell
/// supervisor used to stand in for the signal, but it could be killed
/// itself, or die before its trap was set, and leave the bus behind.
pub struct PrivateBus {
    pub address: String,
    daemon: Child,
    dir: PathBuf,
}

impl PrivateBus {
    pub fn start(dir: &Path) -> std::io::Result<PrivateBus> {
        std::fs::create_dir_all(dir)?;
        let conf = dir.join("bus.conf");
        let sock = dir.join("bus");
        std::fs::write(
            &conf,
            format!(
                "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \
                 \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
                 <busconfig><type>session</type><listen>unix:path={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n",
                sock.display()
            ),
        )?;
        let mut cmd = Command::new("dbus-daemon");
        cmd.arg(format!("--config-file={}", conf.display()))
            .args(["--nofork", "--print-address"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        crate::child::harden(&mut cmd, Vec::new());
        let domain = same_domain(&mut cmd);
        let daemon = cmd.spawn()?;
        let mut bus = PrivateBus {
            address: String::new(),
            daemon,
            dir: dir.to_owned(),
        };
        let mut line = String::new();
        let out = bus.daemon.stdout.take().expect("piped");
        BufReader::new(out).read_line(&mut line)?;
        bus.address = line.trim().to_owned();
        if bus.address.is_empty() {
            return Err(std::io::Error::other("dbus-daemon printed no address"));
        }
        // It has printed, so it runs dbus-daemon now, in its final domain.
        if let Some(ours) = domain {
            let theirs = label(&format!("/proc/{}/attr/current", bus.daemon.id()));
            if theirs.as_deref() != Some(ours.as_slice()) {
                crate::log!(
                    "the private bus runs as {}, not in the session's SELinux domain: \
                     it lost its parent-death signal and outlives a session killed outright",
                    String::from_utf8_lossy(theirs.as_deref().unwrap_or(b"?"))
                );
            }
        }
        Ok(bus)
    }
}

/// An SELinux label from procfs, without its trailing NUL or newline.
fn label(path: &str) -> Option<Vec<u8>> {
    let mut l = std::fs::read(path).ok()?;
    while l.last().is_some_and(|b| *b == 0 || *b == b'\n') {
        l.pop();
    }
    (!l.is_empty()).then_some(l)
}

/// Asks that `cmd`'s child keep this process's SELinux domain across exec
/// (`setexeccon`); returns that domain, or `None` without SELinux. A
/// refusal is not fatal: [`PrivateBus::start`] notices the transition.
fn same_domain(cmd: &mut Command) -> Option<Vec<u8>> {
    if !Path::new("/sys/fs/selinux/enforce").exists() {
        return None;
    }
    let ours = label("/proc/self/attr/current")?;
    let ctx = ours.clone();
    // SAFETY: only open, write and close run between fork and exec, all
    // async-signal-safe; `ctx` was allocated before the fork.
    unsafe {
        cmd.pre_exec(move || {
            let fd = libc::open(
                c"/proc/thread-self/attr/exec".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if fd >= 0 {
                libc::write(fd, ctx.as_ptr().cast(), ctx.len());
                libc::close(fd);
            }
            Ok(())
        });
    }
    Some(ours)
}

impl Drop for PrivateBus {
    /// Stops the bus, waits for it and removes its files.
    fn drop(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.daemon.id() as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let _ = self.daemon.wait();
        let _ = std::fs::remove_file(self.dir.join("bus"));
        let _ = std::fs::remove_file(self.dir.join("bus.conf"));
        // Only if nothing else is in it.
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// What the stand-ins were asked to do, for the log and for tests.
pub type Journal = Arc<Mutex<Vec<String>>>;

fn note(j: &Journal, s: String) {
    crate::log!("[fake] {s}");
    j.lock().expect("journal").push(s);
}

/// The user manager's environment and units, in memory.
pub struct FakeSystemd {
    pub env: BTreeMap<String, String>,
    pub journal: Journal,
    next_job: u32,
    /// Scopes started; like a crashed compositor's scope not yet
    /// collected, they keep their name.
    scopes: Vec<String>,
}

/// systemd's errors that the session handles.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.systemd1")]
enum SystemdError {
    #[zbus(error)]
    ZBus(zbus::Error),
    UnitExists(String),
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl FakeSystemd {
    fn set_environment(&mut self, assignments: Vec<String>) {
        note(
            &self.journal,
            format!("SetEnvironment {}", assignments.len()),
        );
        for a in assignments {
            if let Some((k, v)) = a.split_once('=') {
                self.env.insert(k.to_owned(), v.to_owned());
            }
        }
    }

    fn unset_and_set_environment(&mut self, names: Vec<String>, assignments: Vec<String>) {
        note(
            &self.journal,
            format!(
                "UnsetAndSetEnvironment unset={} set={}",
                names.len(),
                assignments.len()
            ),
        );
        for n in names {
            self.env.remove(&n);
        }
        for a in assignments {
            if let Some((k, v)) = a.split_once('=') {
                self.env.insert(k.to_owned(), v.to_owned());
            }
        }
    }

    fn start_unit(&mut self, name: String, mode: String) -> OwnedObjectPath {
        note(&self.journal, format!("StartUnit {name} {mode}"));
        let display = self.env.get("DISPLAY").map_or("", String::as_str);
        note(&self.journal, format!("{name} starts with DISPLAY={display}"));
        self.job()
    }

    async fn stop_unit(
        &mut self,
        name: String,
        mode: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        note(&self.journal, format!("StopUnit {name} {mode}"));
        let job = self.job();
        let id = self.next_job;
        Self::job_removed(&emitter, id, job.clone(), name, "done".into()).await?;
        Ok(job)
    }

    fn start_transient_unit(
        &mut self,
        name: String,
        mode: String,
        properties: Vec<(String, OwnedValue)>,
        _aux: Vec<(String, Vec<(String, OwnedValue)>)>,
    ) -> Result<OwnedObjectPath, SystemdError> {
        let prop = |key: &str| properties.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        if name.ends_with(".scope") {
            if self.scopes.contains(&name) {
                note(&self.journal, format!("StartTransientUnit {name}: exists"));
                return Err(SystemdError::UnitExists(format!(
                    "Unit {name} already exists."
                )));
            }
            self.scopes.push(name.clone());
            let slice = prop("Slice").and_then(|v| String::try_from(v.clone()).ok());
            let pids = prop("PIDs").and_then(|v| Vec::<u32>::try_from(v.clone()).ok());
            let swap = prop("MemorySwapMax").and_then(|v| u64::try_from(v).ok());
            let min = prop("MemoryMin").and_then(|v| u64::try_from(v).ok());
            note(
                &self.journal,
                format!(
                    "StartTransientUnit {name} {mode} Slice={} PIDs={pids:?} MemorySwapMax={swap:?} MemoryMin={min:?}",
                    slice.unwrap_or_default()
                ),
            );
            return Ok(self.job());
        }
        let exec = prop("ExecStartEx")
            .map(|v| format!("{v:?}"))
            .unwrap_or_default();
        note(
            &self.journal,
            format!(
                "StartTransientUnit {name} {mode} {}",
                exec.chars().take(160).collect::<String>()
            ),
        );
        Ok(self.job())
    }

    fn subscribe(&self) {}

    #[zbus(property)]
    fn environment(&self) -> Vec<String> {
        self.env.iter().map(|(k, v)| format!("{k}={v}")).collect()
    }

    #[zbus(signal)]
    async fn job_removed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;
}

impl FakeSystemd {
    fn job(&mut self) -> OwnedObjectPath {
        self.next_job += 1;
        OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{}", self.next_job))
            .expect("valid path")
    }
}

pub const SESSION_PATH: &str = "/org/freedesktop/login1/session/_1";

pub struct FakeLogin {
    pub journal: Journal,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogin {
    fn get_session(&self, id: String) -> OwnedObjectPath {
        note(&self.journal, format!("GetSession {id}"));
        OwnedObjectPath::try_from(SESSION_PATH).expect("valid path")
    }

    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> OwnedObjectPath {
        note(&self.journal, format!("GetSessionByPID {pid}"));
        OwnedObjectPath::try_from(SESSION_PATH).expect("valid path")
    }

    fn inhibit(
        &self,
        what: String,
        _who: String,
        _why: String,
        mode: String,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        // As logind: the caller gets the write end of a pipe and the
        // manager watches the read end, which reports a hangup once every
        // copy of the caller's end is closed (it exits, crashes or drops
        // it). The pipe's inode names it for the tests.
        let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let pipe = std::fs::read_link(format!("/proc/self/fd/{}", w.as_raw_fd()))
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        note(&self.journal, format!("Inhibit {what} {mode} {pipe}"));
        let journal = self.journal.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1];
            // Nothing is ever written: read returns 0 at the hangup.
            while matches!(rustix::io::read(&r, &mut buf), Err(rustix::io::Errno::INTR)) {}
            note(&journal, format!("Released {what} {mode}"));
        });
        Ok(w.into())
    }

    fn power_off(&self, interactive: bool) {
        note(&self.journal, format!("PowerOff {interactive}"));
    }

    fn reboot(&self, interactive: bool) {
        note(&self.journal, format!("Reboot {interactive}"));
    }

    #[zbus(signal)]
    async fn prepare_for_sleep(emitter: &SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
}

pub struct FakeSession {
    pub journal: Journal,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl FakeSession {
    fn set_locked_hint(&self, locked: bool) {
        note(&self.journal, format!("SetLockedHint {locked}"));
    }

    #[zbus(signal)]
    async fn lock(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn unlock(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Test controls: make the fake logind emit its signals.
pub struct FakeControl;

#[zbus::interface(name = "org.caelum.FakeLogin")]
impl FakeControl {
    async fn emit_lock(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let e = SignalEmitter::new(conn, SESSION_PATH)?;
        Ok(FakeSession::lock(&e).await?)
    }

    async fn emit_unlock(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let e = SignalEmitter::new(conn, SESSION_PATH)?;
        Ok(FakeSession::unlock(&e).await?)
    }

    async fn emit_prepare_for_sleep(
        &self,
        start: bool,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let e = SignalEmitter::new(conn, "/org/freedesktop/login1")?;
        Ok(FakeLogin::prepare_for_sleep(&e, start).await?)
    }
}

/// Serves the stand-ins on `address` under the real services' names. The
/// fake user manager starts with `initial` as its environment.
pub async fn serve(
    address: &str,
    initial: BTreeMap<String, String>,
    journal: Journal,
) -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::address(address)?
        .name("org.freedesktop.systemd1")?
        .name("org.freedesktop.login1")?
        .serve_at(
            "/org/freedesktop/systemd1",
            FakeSystemd {
                env: initial,
                journal: journal.clone(),
                next_job: 0,
                scopes: Vec::new(),
            },
        )?
        .serve_at(
            "/org/freedesktop/login1",
            FakeLogin {
                journal: journal.clone(),
            },
        )?
        .serve_at("/org/freedesktop/login1", FakeControl)?
        .serve_at(SESSION_PATH, FakeSession { journal })?
        .build()
        .await
}
