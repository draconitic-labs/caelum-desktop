//! The session's life: start the compositor beside the systemd chain, run
//! autostart once the compositor is ready, lock on demand, and put
//! everything back at the end. Notebook §3 has the schedule.

use crate::autostart::{self, Launch, Skip};
use crate::bus::{Logind, User};
use crate::child::{self, Line, WaylandSocket};
use crate::env::{self, Env};
use crate::log;
use crate::names::{self, Call, Fallback, Passed};
use crate::units;
use async_executor::LocalExecutor;
use caelum_config::Config;
use futures_lite::{AsyncReadExt, StreamExt};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const TARGET: &str = "caelum-session.target";
/// Plasma's login sound, a oneshot unit of its own.
const STARTUP_SOUND: &str = "plasma-startupsound.service";
/// How long the compositor may take to accept clients before the session
/// gives up and returns to the login screen.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the compositor gets to exit after SIGTERM.
const QUIT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long sleep may wait for the lock screen.
const SLEEP_LOCK_TIMEOUT: Duration = Duration::from_secs(3);
/// Crashes of a running compositor that are restarted, per minute.
/// caelum-lock's exit status when the compositor refuses the lock.
const LOCKER_REFUSED: i32 = 2;
/// caelum-lock's exit status when the compositor never locked.
const LOCKER_NOT_LOCKED: i32 = 3;
const COMP_RESTARTS_PER_MIN: usize = 3;

pub struct Opts {
    pub compositor: Vec<String>,
    pub locker: Vec<String>,
    pub state_dir: PathBuf,
    /// Connect to this bus for both the user manager and logind (the private
    /// bus of `--nested`) instead of the real session and system buses.
    pub bus: Option<String>,
    /// Keep the parent's display variables in the compositor's environment,
    /// so a nested compositor can open its window.
    pub nested: bool,
    /// Write logs to these files instead of stderr.
    pub log_files: bool,
    /// How long a call to Plasma's session names waits for the shell
    /// ([`names`]) before the session acts on its own.
    pub shell_wait: Duration,
}

/// The default `shell_wait`: caelum-shell.service's `TimeoutStartSec`. By
/// then the shell has restarted and taken the names, or systemd gave up on it.
pub const SHELL_WAIT: Duration = Duration::from_secs(30);
/// How soon a call the shell did not answer goes again.
const PASS_AGAIN: Duration = Duration::from_millis(250);

enum Ev {
    Comp(u32, Option<Line>),
    CompExit(u32, io::Result<ExitStatus>),
    Locker(u32, Option<Line>),
    LockerExit(u32, io::Result<ExitStatus>),
    Signal(u32),
    Lock,
    Unlock,
    Sleep(bool),
    StartTimeout(u32),
    QuitTimeout(u32),
    SleepLockTimeout,
    LockerRespawn,
    /// A call to Plasma's session names reached the session: the shell is away.
    Plasma(Call),
    /// One of those names has a new owner.
    NameOwner,
    /// A held call has waited `shell_wait`.
    ShellWait,
}

type Tx = async_channel::Sender<Ev>;

fn send(tx: &Tx, ev: Ev) {
    let _ = tx.try_send(ev);
}

fn after(ex: &LocalExecutor<'_>, tx: &Tx, d: Duration, ev: Ev) {
    let tx = tx.clone();
    ex.spawn(async move {
        async_io::Timer::after(d).await;
        send(&tx, ev);
    })
    .detach();
}

struct Proc {
    generation: u32,
    pid: u32,
    pidfd: OwnedFd,
}

impl Proc {
    fn signal(&self, sig: rustix::process::Signal) {
        let _ = rustix::process::pidfd_send_signal(self.pidfd.as_fd(), sig);
    }
}

struct Session<'r, 'x, 'e> {
    ex: &'x LocalExecutor<'e>,
    tx: Tx,
    opts: &'r Opts,
    cfg: &'r Config,
    env: Env,
    socket: WaylandSocket,
    /// The socket refuses new clients: the session is ending ([`Session::stop_accepting`]).
    refusing: bool,
    user: Option<User<'static>>,
    logind: Option<Logind<'static>>,
    snapshot: Option<Vec<String>>,
    comp: Option<Proc>,
    comp_generation: u32,
    comp_crashes: Vec<Instant>,
    announced: bool,
    unknown_lines: u32,
    target_started: bool,
    autostarted: bool,
    quitting: bool,
    locker: Option<Proc>,
    locker_generation: u32,
    locker_locked: bool,
    locker_failures: Vec<Instant>,
    /// A lock was requested and has not been ended by authentication. A
    /// crashed locker leaves this set (the compositor keeps the screen
    /// locked), so a compositor crash now ends the session (`unlock_needs_auth`).
    lock_active: bool,
    pending_lock: bool,
    /// The grace period the next locker gets (an idle lock, Plasma's
    /// `LockGrace`), and whether the running one has one.
    lock_grace: Option<Duration>,
    locker_grace: bool,
    inhibit: Option<OwnedFd>,
    release_inhibit_when_locked: bool,
    /// logind's power, suspend and hibernate keys, held for the session's
    /// life (`Logind::inhibit_keys`).
    key_inhibit: Option<OwnedFd>,
    /// The connection that serves Plasma's session names ([`names`]).
    names: Option<zbus::Connection>,
    /// Calls to them waiting for the shell, each once, with when it came.
    held: Vec<(Call, Instant)>,
    /// The session is ending (`org.kde.ksmserver`'s `isShuttingDown`).
    ending: Arc<AtomicBool>,
}

/// Runs the session; returns the process exit code.
pub async fn run(
    ex: &LocalExecutor<'_>,
    opts: &Opts,
    cfg: &Config,
    env: Env,
    signals: OwnedFd,
) -> i32 {
    let (tx, rx) = async_channel::unbounded();
    watch_signals(ex, &tx, signals);

    // Rehearsals use names no ordinary client defaults to.
    let prefix = if opts.nested {
        "wayland-caelum-test-"
    } else {
        "wayland-"
    };
    let socket = match WaylandSocket::bind(&caelum_config::paths::runtime_dir(), prefix) {
        Ok(s) => s,
        Err(e) => {
            log!("cannot bind a Wayland socket: {e}");
            return 1;
        }
    };
    log!("bound {}", socket.name);
    let mut s = Session {
        ex,
        tx,
        opts,
        cfg,
        env,
        socket,
        refusing: false,
        user: None,
        logind: None,
        snapshot: None,
        comp: None,
        comp_generation: 0,
        comp_crashes: Vec::new(),
        announced: false,
        unknown_lines: 0,
        target_started: false,
        autostarted: false,
        quitting: false,
        locker: None,
        locker_generation: 0,
        locker_locked: false,
        locker_failures: Vec::new(),
        lock_active: false,
        pending_lock: false,
        lock_grace: None,
        locker_grace: false,
        inhibit: None,
        release_inhibit_when_locked: false,
        key_inhibit: None,
        names: None,
        held: Vec::new(),
        ending: Arc::new(AtomicBool::new(false)),
    };
    // The compositor first: everything below runs beside its start-up.
    if let Err(e) = s.spawn_compositor() {
        log!("cannot start the compositor {:?}: {e}", s.opts.compositor);
        return 1;
    }
    after(
        ex,
        &s.tx,
        START_TIMEOUT,
        Ev::StartTimeout(s.comp_generation),
    );
    s.connect().await;

    let code = loop {
        let Ok(ev) = rx.recv().await else { break 1 };
        if let Some(code) = s.handle(ev).await {
            break code;
        }
    };
    s.finish(&rx).await;
    code
}

impl Session<'_, '_, '_> {
    fn log_file(&self, name: &str) -> Option<File> {
        if !self.opts.log_files {
            return None;
        }
        crate::log::open_rotated(&self.opts.state_dir, name).ok()
    }

    fn spawn_compositor(&mut self) -> io::Result<()> {
        let mut env = self.env.clone();
        env.insert("CAELUM_WAYLAND_DISPLAY".into(), self.socket.name.clone());
        let (k, v) = caelum_config::NVIDIA_NO_TIMES;
        env.entry(k.into()).or_insert_with(|| v.into());
        if self.opts.nested {
            for k in ["WAYLAND_DISPLAY", "DISPLAY"] {
                if let Ok(v) = std::env::var(k) {
                    env.insert(k.into(), v);
                }
            }
        }
        let fd = self.socket.listener.as_raw_fd();
        let log = if self.comp_generation == 0 {
            self.log_file("comp.log")
        } else if self.opts.log_files {
            crate::log::open_again(&self.opts.state_dir, "comp.log").ok()
        } else {
            None
        };
        let mut sp = child::spawn(
            &self.opts.compositor,
            &env,
            &[("CAELUM_WAYLAND_FD", fd)],
            log.as_ref(),
            true,
        )?;
        self.comp_generation += 1;
        let generation = self.comp_generation;
        log!(
            "started compositor (pid {}, generation {generation})",
            sp.child.id()
        );
        let tx = self.tx.clone();
        let ready = sp.ready.take().expect("fresh child");
        self.ex
            .spawn(child::read_lines(ready, move |l| {
                send(&tx, Ev::Comp(generation, l))
            }))
            .detach();
        // A compositor that prints `WAYLAND_DISPLAY=...` instead of using
        // the readiness pipe is heard too; its other output goes to the log.
        let tx = self.tx.clone();
        let out = sp.stdout.take().expect("captured");
        let log = log.and_then(|f| f.try_clone().ok());
        self.ex
            .spawn(child::relay_stdout(out, log, move |l| {
                send(&tx, Ev::Comp(generation, Some(l)))
            }))
            .detach();
        let tx = self.tx.clone();
        let pidfd = sp.pidfd.as_fd().try_clone_to_owned()?;
        let pid = sp.child.id();
        self.ex
            .spawn(async move {
                let st = child::Spawned::exited(&sp.pidfd, &mut sp.child).await;
                send(&tx, Ev::CompExit(generation, st));
            })
            .detach();
        self.comp = Some(Proc {
            generation,
            pid,
            pidfd,
        });
        Ok(())
    }

    async fn connect(&mut self) {
        let (user_conn, system_conn) = match &self.opts.bus {
            Some(addr) => (bus_at(addr).await, bus_at(addr).await),
            None => (
                zbus::Connection::session().await,
                zbus::Connection::system().await,
            ),
        };
        match user_conn {
            Ok(c) => match User::new(&c).await {
                Ok(u) => {
                    self.user = Some(u);
                    self.scope_compositor().await;
                    let u = self.user.as_ref().expect("just set");
                    match u.snapshot().await {
                        Ok(snap) => self.snapshot = Some(snap),
                        Err(e) => log!("cannot read the user manager's environment: {e}"),
                    }
                }
                Err(e) => log!("user manager unavailable: {e}"),
            },
            Err(e) => log!("session bus unavailable: {e}"),
        }
        self.serve_names().await;
        match system_conn {
            Ok(c) => match Logind::new(&c).await {
                Ok(l) => {
                    self.watch_logind(&l).await;
                    match l.inhibit_keys().await {
                        Ok(fd) => self.key_inhibit = Some(fd.into()),
                        Err(e) => log!("cannot take the power keys from logind: {e}"),
                    }
                    self.logind = Some(l);
                    if self.cfg.idle.lock_before_sleep {
                        self.take_inhibitor().await;
                    }
                }
                Err(e) => log!("logind unavailable, no lock on request or before sleep: {e}"),
            },
            Err(e) => log!("system bus unavailable: {e}"),
        }
    }

    async fn watch_logind(&self, l: &Logind<'static>) {
        let (lock, unlock, sleep) = (
            l.session.receive_lock().await,
            l.session.receive_unlock().await,
            l.manager.receive_prepare_for_sleep().await,
        );
        if let Ok(mut st) = lock {
            let tx = self.tx.clone();
            self.ex
                .spawn(async move {
                    while st.next().await.is_some() {
                        send(&tx, Ev::Lock);
                    }
                })
                .detach();
        }
        if let Ok(mut st) = unlock {
            let tx = self.tx.clone();
            self.ex
                .spawn(async move {
                    while st.next().await.is_some() {
                        send(&tx, Ev::Unlock);
                    }
                })
                .detach();
        }
        if let Ok(mut st) = sleep {
            let tx = self.tx.clone();
            self.ex
                .spawn(async move {
                    while let Some(sig) = st.next().await {
                        if let Ok(a) = sig.args() {
                            send(&tx, Ev::Sleep(a.start));
                        }
                    }
                })
                .detach();
        }
    }

    async fn take_inhibitor(&mut self) {
        let Some(l) = &self.logind else { return };
        match l.inhibit_sleep().await {
            Ok(fd) => self.inhibit = Some(fd.into()),
            Err(e) => log!("cannot delay sleep for the lock screen: {e}"),
        }
    }

    async fn handle(&mut self, ev: Ev) -> Option<i32> {
        match ev {
            Ev::Comp(g, line) if g == self.comp_generation => return self.comp_line(line).await,
            Ev::CompExit(g, st) if g == self.comp_generation => {
                let end = self.comp_exit(st);
                if end.is_none() {
                    self.scope_compositor().await;
                }
                return end;
            }
            Ev::Comp(..) | Ev::CompExit(..) => {}
            Ev::StartTimeout(g) => {
                if g == self.comp_generation && !self.announced {
                    log!("the compositor did not accept clients within {START_TIMEOUT:?}");
                    return Some(1);
                }
            }
            Ev::QuitTimeout(g) => {
                if let Some(c) = self.comp.as_ref().filter(|c| c.generation == g) {
                    log!("the compositor ignored SIGTERM; killing it");
                    c.signal(rustix::process::Signal::KILL);
                }
            }
            Ev::Signal(sig) => {
                log!("signal {sig}: ending the session");
                return self.end();
            }
            Ev::Plasma(call) => {
                if !self.held.iter().any(|(c, _)| *c == call) {
                    log!(
                        "{} reached the session: the shell is away; holding it for up to {:?}",
                        call.member(),
                        self.opts.shell_wait
                    );
                    self.held.push((call, Instant::now()));
                    after(self.ex, &self.tx, self.opts.shell_wait, Ev::ShellWait);
                }
                self.pass_held().await;
            }
            Ev::NameOwner => self.pass_held().await,
            Ev::ShellWait => return self.shell_did_not_return().await,
            Ev::Lock => {
                log!("logind: lock");
                self.end_grace();
                self.lock();
            }
            Ev::Unlock => {
                log!("logind: unlock");
                if let Some(l) = &self.locker {
                    // The locker unlocks on SIGUSR1, as swaylock does.
                    l.signal(rustix::process::Signal::USR1);
                }
            }
            Ev::Sleep(true) => {
                // As kscreenlocker's lock before sleep: the password is
                // needed after it.
                self.end_grace();
                if self.cfg.idle.lock_before_sleep {
                    if self.locker.is_some() && self.locker_locked {
                        self.inhibit = None;
                    } else {
                        log!("locking before sleep");
                        self.release_inhibit_when_locked = true;
                        self.lock();
                        after(self.ex, &self.tx, SLEEP_LOCK_TIMEOUT, Ev::SleepLockTimeout);
                    }
                }
            }
            Ev::Sleep(false) => {
                if self.cfg.idle.lock_before_sleep && self.inhibit.is_none() {
                    self.take_inhibitor().await;
                }
            }
            Ev::SleepLockTimeout => {
                if self.release_inhibit_when_locked {
                    log!(
                        "the lock screen did not confirm within {SLEEP_LOCK_TIMEOUT:?}; letting sleep go ahead"
                    );
                    self.release_inhibit_when_locked = false;
                    self.inhibit = None;
                }
            }
            Ev::Locker(g, Some(Line::Word(w))) if g == self.locker_generation && w == "LOCKED" => {
                log!("screen locked");
                self.locker_locked = true;
                if self.release_inhibit_when_locked {
                    self.release_inhibit_when_locked = false;
                    self.inhibit = None;
                }
                self.set_locked_hint(true).await;
            }
            Ev::Locker(..) => {}
            Ev::LockerExit(g, st) if g == self.locker_generation => {
                self.locker = None;
                self.locker_locked = false;
                self.locker_grace = false;
                match st {
                    Ok(st) if st.success() => {
                        log!("unlocked");
                        self.lock_active = false;
                        self.set_locked_hint(false).await;
                    }
                    // caelum-lock's "the compositor refused the lock": another
                    // locker holds the session. Starting ours again would only
                    // be refused again, and this is no unlock either.
                    Ok(st) if st.code() == Some(LOCKER_REFUSED) => {
                        log!(
                            "the compositor refused the lock (another lock screen holds the session)"
                        );
                        self.lock_active = false;
                    }
                    // caelum-lock's "the compositor never locked" (it has no
                    // ext-session-lock): nothing is locked, and a new locker
                    // would fare no better.
                    Ok(st) if st.code() == Some(LOCKER_NOT_LOCKED) => {
                        log!(
                            "the compositor did not lock the screen (no ext-session-lock?); the session is NOT locked"
                        );
                        self.lock_active = false;
                    }
                    other => {
                        // The compositor keeps the session locked; start a new locker.
                        log!("the lock screen failed ({other:?}); starting it again");
                        let now = Instant::now();
                        self.locker_failures
                            .retain(|t| now.duration_since(*t) < Duration::from_secs(10));
                        self.locker_failures.push(now);
                        let delay = if self.locker_failures.len() >= 3 {
                            Duration::from_secs(1)
                        } else {
                            Duration::ZERO
                        };
                        after(self.ex, &self.tx, delay, Ev::LockerRespawn);
                    }
                }
            }
            Ev::LockerExit(..) => {}
            Ev::LockerRespawn => {
                if self.lock_active && self.locker.is_none() {
                    self.spawn_locker();
                }
            }
        }
        None
    }

    async fn comp_line(&mut self, line: Option<Line>) -> Option<i32> {
        match line {
            Some(Line::Var(k, v)) if env::valid_name(&k) && env::valid_value(&v) => {
                let changed = self.env.get(&k) != Some(&v);
                self.env.insert(k.clone(), v.clone());
                if k == "WAYLAND_DISPLAY" {
                    if !self.announced {
                        log!("compositor accepts clients on {v}");
                    }
                    self.announced = true;
                    if !self.target_started {
                        self.start_session().await;
                    } else if changed {
                        self.import(&[(&k, &v)]).await;
                    }
                    // A compositor that ignored the handed-off socket bound its
                    // own, and announces it only once it serves: that is READY.
                    if v != self.socket.name && !self.autostarted {
                        log!(
                            "the compositor serves its own socket {v}, not {}; taking that as ready",
                            self.socket.name
                        );
                        self.autostarted = true;
                        self.autostart().await;
                    }
                    if self.pending_lock {
                        self.pending_lock = false;
                        self.lock();
                    }
                } else if self.target_started && changed {
                    log!("compositor set {k}={v}");
                    self.import(&[(&k, &v)]).await;
                }
            }
            // The compositor has the session's socket: clients that connect
            // now wait in its backlog, so the units start beside its set-up
            // (GPU, outputs), which takes longer than theirs. Whether the
            // compositor works out is still `WAYLAND_DISPLAY`'s to say.
            Some(Line::Word(w)) if w == "ADOPTED" => {
                if !self.target_started {
                    log!("compositor took over {}", self.socket.name);
                    let name = self.socket.name.clone();
                    self.env.insert("WAYLAND_DISPLAY".into(), name);
                    self.start_session().await;
                }
            }
            Some(Line::Word(w)) if w == "READY" => {
                log!("compositor ready");
                if !self.autostarted {
                    self.autostarted = true;
                    self.autostart().await;
                }
            }
            // The compositor's lock shortcut, D-Bus lock request or idle
            // policy: lock as for logind's Lock, so one supervised locker
            // owns the lock. An idle lock gets Plasma's grace period
            // (`KSldApp`: the idle timeout locks `Delayed`, a shortcut or a
            // request `Immediate`); a request, which the compositor also
            // passes on while locked, ends it.
            Some(Line::Word(w)) if w == "LOCK" || w == "LOCK idle" => {
                log!(
                    "compositor asks to lock{}",
                    if w == "LOCK" { "" } else { " (idle)" }
                );
                let secs = self.cfg.idle.lock_grace_seconds;
                if w == "LOCK" {
                    self.end_grace();
                } else if secs > 0 && self.locker.is_none() {
                    self.lock_grace = Some(Duration::from_secs(secs.into()));
                }
                self.lock();
            }
            Some(other) => {
                self.unknown_lines += 1;
                if self.unknown_lines <= 5 {
                    log!("compositor said {other:?}; ignored");
                }
            }
            None => {
                if !self.announced {
                    log!("the compositor closed its readiness pipe without accepting clients");
                    return Some(1);
                }
            }
        }
        None
    }

    fn comp_exit(&mut self, st: io::Result<ExitStatus>) -> Option<i32> {
        self.comp = None;
        let ok = matches!(&st, Ok(s) if s.success());
        log!("compositor exited: {st:?}");
        if self.quitting || ok {
            return Some(0);
        }
        if !self.announced {
            return Some(1);
        }
        if self.lock_active {
            // Never restart into an unlocked desktop (`naive_restart_unlocks`).
            log!("the compositor crashed while the screen was locked; ending the session");
            return Some(1);
        }
        let now = Instant::now();
        self.comp_crashes
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        self.comp_crashes.push(now);
        if self.comp_crashes.len() > COMP_RESTARTS_PER_MIN {
            log!(
                "the compositor crashed {} times in a minute; ending the session",
                self.comp_crashes.len()
            );
            return Some(1);
        }
        log!("restarting the compositor on {}", self.socket.name);
        if let Err(e) = self.spawn_compositor() {
            log!("cannot restart the compositor: {e}");
            return Some(1);
        }
        None
    }

    /// Puts the running compositor in its scope ([`User::scope_compositor`]).
    async fn scope_compositor(&self) {
        let (Some(user), Some(comp)) = (&self.user, &self.comp) else {
            return;
        };
        match user.scope_compositor(comp.pid).await {
            Ok(unit) => log!("compositor in session.slice/{unit}"),
            Err(e) => log!("cannot move the compositor to session.slice: {e}"),
        }
    }

    /// Clients may connect: hand the environment to the user manager and
    /// the bus, then start the session's units.
    async fn start_session(&mut self) {
        self.target_started = true;
        let Some(user) = &self.user else { return };
        let vars = env::importable(&self.env);
        if let Err(e) = user.import(&vars).await {
            log!("importing the environment failed: {e}");
        } else {
            log!("imported {} variables", vars.len());
        }
        match user.start(TARGET).await {
            Ok(_) => log!("started {TARGET}"),
            Err(e) => log!("cannot start {TARGET}: {e}"),
        }
    }

    async fn import(&self, vars: &[(&str, &str)]) {
        if let Some(user) = &self.user
            && let Err(e) = user.import(vars).await
        {
            log!("importing {vars:?} failed: {e}");
        }
    }

    async fn autostart(&self) {
        if !self.cfg.session.autostart {
            return;
        }
        let dirs = config_dirs(&self.env);
        let jobs = unit_jobs();
        let cx = autostart::Context {
            desktop_names: &self.cfg.session.desktop_names,
            skip: &self.cfg.session.autostart_skip,
            path: self
                .env
                .get("PATH")
                .map(String::as_str)
                .unwrap_or("/usr/bin:/bin"),
            config_dirs: &dirs,
            jobs: &jobs,
        };
        let entries = autostart::scan(&cx);
        let Some(user) = &self.user else { return };
        let mut started = 0;
        for (id, d) in &entries {
            match d {
                Ok(app) => match user.start_app(app).await {
                    Ok(unit) => {
                        started += 1;
                        log!("autostart {id}: {unit}");
                    }
                    Err(e) => log!("autostart {id} failed: {e}"),
                },
                Err(Skip::ShowIn | Skip::Hidden) => {}
                Err(why) => log!("autostart {id} skipped: {why:?}"),
            }
        }
        log!("autostart: {started} of {} entries started", entries.len());
        // Plasma's login sound (plasma-workspace.target wants it): it plays
        // only if the "Login" sound is on.
        if let Err(e) = user.start(STARTUP_SOUND).await {
            log!("cannot start {STARTUP_SOUND}: {e}");
        }
    }

    fn lock(&mut self) {
        self.lock_active = true;
        if !self.announced {
            self.pending_lock = true;
            return;
        }
        if self.locker.is_none() {
            self.spawn_locker();
        }
    }

    fn spawn_locker(&mut self) {
        let log = self.log_file("lock.log");
        // Only the first locker of an idle lock: one started again after a
        // crash needs the password.
        let grace = self.lock_grace.take();
        let mut env = self.env.clone();
        if let Some(g) = grace {
            env.insert("CAELUM_LOCK_GRACE_MS".into(), g.as_millis().to_string());
        }
        match child::spawn(&self.opts.locker, &env, &[], log.as_ref(), false) {
            Ok(mut sp) => {
                self.locker_generation += 1;
                let g = self.locker_generation;
                self.locker_grace = grace.is_some();
                match grace {
                    Some(d) => log!(
                        "started the lock screen (pid {}); input within {d:?} unlocks it",
                        sp.child.id()
                    ),
                    None => log!("started the lock screen (pid {})", sp.child.id()),
                }
                let tx = self.tx.clone();
                let ready = sp.ready.take().expect("fresh child");
                self.ex
                    .spawn(child::read_lines(ready, move |l| {
                        send(&tx, Ev::Locker(g, l))
                    }))
                    .detach();
                let tx = self.tx.clone();
                let Ok(pidfd) = sp.pidfd.as_fd().try_clone_to_owned() else {
                    return;
                };
                let pid = sp.child.id();
                self.ex
                    .spawn(async move {
                        let st = child::Spawned::exited(&sp.pidfd, &mut sp.child).await;
                        send(&tx, Ev::LockerExit(g, st));
                    })
                    .detach();
                self.locker = Some(Proc {
                    generation: g,
                    pid,
                    pidfd,
                });
            }
            Err(e) => log!("cannot start the lock screen {:?}: {e}", self.opts.locker),
        }
    }

    /// A lock request or sleep during an idle lock's grace period: from now
    /// on the lock screen needs the password (kscreenlocker's
    /// `endGraceTime`; the lock screen counts the period on the boot
    /// clock, so it never outlasts a sleep either way).
    fn end_grace(&mut self) {
        self.lock_grace = None;
        if let Some(l) = self.locker.as_ref().filter(|_| self.locker_grace) {
            log!("the lock screen's grace period ends");
            l.signal(rustix::process::Signal::USR2);
        }
        self.locker_grace = false;
    }

    async fn set_locked_hint(&self, locked: bool) {
        if let Some(l) = &self.logind
            && let Err(e) = l.session.set_locked_hint(locked).await
        {
            log!("SetLockedHint({locked}) failed: {e}");
        }
    }

    /// From here on the session's socket refuses new clients, before the
    /// compositor gets any signal and wherever the session stops restarting
    /// it. Apps reconnect as their compositor goes; queued on a socket
    /// nobody accepts any more (the session keeps it open until it exits),
    /// Krusader, KWrite, Dolphin and Konsole crashed. Refused, they exit.
    fn stop_accepting(&mut self) {
        if std::mem::replace(&mut self.refusing, true) {
            return;
        }
        self.ending.store(true, Ordering::Relaxed);
        match self.socket.stop_accepting() {
            Ok(()) => log!("{} refuses new clients", self.socket.name),
            Err(e) => log!("cannot make {} refuse new clients: {e}", self.socket.name),
        }
    }

    /// Ends the session as SIGTERM does: the socket stops accepting, then
    /// the compositor gets SIGTERM, and SIGKILL if it ignores it.
    fn end(&mut self) -> Option<i32> {
        self.stop_accepting();
        match &self.comp {
            Some(c) if !self.quitting => {
                self.quitting = true;
                c.signal(rustix::process::Signal::TERM);
                after(
                    self.ex,
                    &self.tx,
                    QUIT_TIMEOUT,
                    Ev::QuitTimeout(c.generation),
                );
                None
            }
            Some(_) => None,
            None => Some(0),
        }
    }

    /// Serves Plasma's session names behind the shell ([`names`]) on the
    /// user manager's bus, and follows who owns them.
    async fn serve_names(&mut self) {
        let Some(user) = &self.user else { return };
        let conn = user.driver.inner().connection().clone();
        let tx = self.tx.clone();
        match names::serve(&conn, move |c| send(&tx, Ev::Plasma(c))).await {
            Ok(replies) => log!(
                "{}: {:?}, {}: {:?} (the shell takes them over; the session holds them while it is away)",
                names::PROMPT,
                replies[0],
                names::SHUTDOWN,
                replies[1]
            ),
            Err(e) => {
                log!("cannot hold Plasma's session names for the shell: {e}");
                return;
            }
        }
        let data_dirs: Vec<PathBuf> = self
            .env
            .get("XDG_DATA_DIRS")
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or("/usr/local/share:/usr/share")
            .split(':')
            .map(PathBuf::from)
            .collect();
        let version = names::plasma_version(&data_dirs);
        match names::serve_reports(&conn, version.clone(), self.ending.clone()).await {
            Ok(replies) => log!(
                "{replies:?} (Plasma {})",
                version.as_deref().unwrap_or("not found")
            ),
            Err(e) => log!(
                "cannot serve {} and {}: {e}",
                names::PLASMASHELL,
                names::KSMSERVER
            ),
        }
        for name in [names::PROMPT, names::SHUTDOWN] {
            match user
                .driver
                .receive_name_owner_changed_with_args(&[(0, name)])
                .await
            {
                Ok(mut st) => {
                    let tx = self.tx.clone();
                    self.ex
                        .spawn(async move {
                            while st.next().await.is_some() {
                                send(&tx, Ev::NameOwner);
                            }
                        })
                        .detach();
                }
                Err(e) => log!("cannot follow the owner of {name}: {e}"),
            }
        }
        self.names = Some(conn);
    }

    /// Passes the held calls to the shell once it owns their names again;
    /// those it does not answer within [`names::ANSWER`] go again shortly.
    async fn pass_held(&mut self) {
        let Some(conn) = &self.names else { return };
        let deadline = Instant::now() + names::ANSWER;
        let mut kept = Vec::new();
        let mut again = false;
        for (call, at) in std::mem::take(&mut self.held) {
            match names::pass(conn, call, deadline).await {
                Ok(Passed::Answered) => log!("passed {} to the shell", call.member()),
                Ok(Passed::Away) => kept.push((call, at)),
                Ok(Passed::NoAnswer) => {
                    log!(
                        "the shell did not answer {}; sending it again",
                        call.member()
                    );
                    kept.push((call, at));
                    again = true;
                }
                // An error answer: retrying would only repeat it; the call
                // waits for `shell_wait` like the others.
                Err(e) => {
                    log!("cannot pass {} to the shell: {e}", call.member());
                    kept.push((call, at));
                }
            }
        }
        self.held = kept;
        if again {
            after(self.ex, &self.tx, PASS_AGAIN, Ev::NameOwner);
        }
    }

    /// The shell did not take its names back within `shell_wait`: the calls
    /// that end the session do so without it; the others are dropped.
    async fn shell_did_not_return(&mut self) -> Option<i32> {
        let wait = self.opts.shell_wait;
        let (due, kept) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|(_, at)| at.elapsed() >= wait);
        self.held = kept;
        let mut code = None;
        for (call, _) in due {
            let member = call.member();
            match call.fallback() {
                Fallback::Drop => {
                    log!("the shell did not return within {wait:?}; dropped {member}")
                }
                Fallback::End => {
                    log!("the shell did not return within {wait:?}; {member}: ending the session");
                    code = code.or(self.end());
                }
                Fallback::PowerOff | Fallback::Reboot => {
                    log!("the shell did not return within {wait:?}; {member}: asking logind");
                    let Some(l) = &self.logind else {
                        log!("logind unavailable: {member} not done");
                        continue;
                    };
                    // As Plasma's session backend: interactive, so polkit may ask.
                    let res = if call.fallback() == Fallback::PowerOff {
                        l.manager.power_off(true).await
                    } else {
                        l.manager.reboot(true).await
                    };
                    if let Err(e) = res {
                        log!("logind refused {member}: {e}");
                    }
                }
            }
        }
        code
    }

    /// Stops what is still running, stops the target and restores the user
    /// manager's environment. Every way the session ends comes here, among
    /// them each place it gives up on the compositor (`comp_exit`, the start
    /// timeout, a readiness pipe closed early), so the socket stops
    /// accepting first.
    async fn finish(&mut self, rx: &async_channel::Receiver<Ev>) {
        self.stop_accepting();
        if let Some(c) = &self.comp {
            c.signal(rustix::process::Signal::TERM);
            let g = c.generation;
            after(self.ex, &self.tx, QUIT_TIMEOUT, Ev::QuitTimeout(g));
            while let Ok(ev) = rx.recv().await {
                match ev {
                    Ev::CompExit(eg, st) if eg == g => {
                        log!("compositor exited: {st:?}");
                        break;
                    }
                    Ev::QuitTimeout(eg) if eg == g => {
                        log!("the compositor ignored SIGTERM; killing it");
                        c.signal(rustix::process::Signal::KILL);
                    }
                    _ => {}
                }
            }
        }
        if let Some(l) = &self.locker {
            l.signal(rustix::process::Signal::TERM);
        }
        let Some(user) = &self.user else { return };
        if self.target_started {
            match user.stop_and_wait(TARGET, Duration::from_secs(10)).await {
                Ok(true) => log!("stopped {TARGET}"),
                Ok(false) => log!("{TARGET} did not stop within 10 s"),
                Err(e) => log!("cannot stop {TARGET}: {e}"),
            }
        }
        if let Some(snap) = &self.snapshot {
            match user.restore(snap, &["WAYLAND_DISPLAY", "DISPLAY"]).await {
                Ok(()) => log!(
                    "restored the user manager's environment ({} variables)",
                    snap.len()
                ),
                Err(e) => log!("cannot restore the user manager's environment: {e}"),
            }
        }
    }
}

async fn bus_at(addr: &str) -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::address(addr)?.build().await
}

/// The programs the units of Caelum's and Plasma's sessions run, from the
/// user unit files (for `X-systemd-skip` autostart entries).
fn unit_jobs() -> units::Jobs {
    use caelum_config::paths;
    units::Jobs::scan(&units::search_path(
        &paths::config_home(),
        &paths::data_home(),
        &paths::runtime_dir(),
    ))
}

/// `$XDG_CONFIG_HOME` then each of `$XDG_CONFIG_DIRS`, as the session sees them.
pub fn config_dirs(env: &Env) -> Vec<PathBuf> {
    let mut dirs = vec![caelum_config::paths::config_home()];
    let sys = env
        .get("XDG_CONFIG_DIRS")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("/etc/xdg");
    dirs.extend(sys.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs
}

/// Blocks SIGTERM, SIGINT and SIGHUP in every thread (call before any
/// thread starts) and returns a signalfd that reads them.
pub fn block_signals() -> io::Result<OwnedFd> {
    // SAFETY: plain libc calls on a local sigset; the returned descriptor is
    // checked and owned from here on.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        let r = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn watch_signals(ex: &LocalExecutor<'_>, tx: &Tx, fd: OwnedFd) {
    let tx = tx.clone();
    ex.spawn(async move {
        let Ok(mut f) = async_io::Async::new(File::from(fd)) else {
            return;
        };
        let mut buf = [0u8; std::mem::size_of::<libc::signalfd_siginfo>()];
        while let Ok(n) = f.read(&mut buf).await {
            if n == buf.len() {
                let signo = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
                send(&tx, Ev::Signal(signo));
            }
        }
    })
    .detach();
}

/// The `--dry-run` report: everything the session would do, doing none of it.
pub fn dry_run(cfg: &Config, env: &Env, opts: &Opts) {
    println!("# environment imported into systemd --user and D-Bus activation");
    println!("# (values shown for what the session sets; inherited values, which");
    println!("# may be secrets, by name only)");
    let inherited: std::collections::HashMap<String, String> =
        env::inherited().into_iter().collect();
    for (k, v) in env::importable(env) {
        if inherited.get(k).map(String::as_str) == Some(v) {
            println!("{k} (inherited)");
        } else {
            println!("{k}={v}");
        }
    }
    println!("WAYLAND_DISPLAY=<the socket the session binds, e.g. wayland-0>");
    println!("\n# compositor");
    println!(
        "{:?} with CAELUM_WAYLAND_FD, CAELUM_WAYLAND_DISPLAY, CAELUM_READY_FD",
        opts.compositor
    );
    println!("\n# units\nstart {TARGET} once the compositor has the socket; stop it at the end");
    println!("\n# autostart (after the compositor reports READY)");
    if !cfg.session.autostart {
        println!("disabled in config");
    }
    let dirs = config_dirs(env);
    let jobs = unit_jobs();
    let cx = autostart::Context {
        desktop_names: &cfg.session.desktop_names,
        skip: &cfg.session.autostart_skip,
        path: env
            .get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/bin:/bin"),
        config_dirs: &dirs,
        jobs: &jobs,
    };
    for (id, d) in autostart::scan(&cx) {
        match d {
            Ok(Launch { argv, .. }) => println!("run   {id}: {argv:?}"),
            Err(why) => println!("skip  {id}: {why:?}"),
        }
    }
    println!(
        "\n# lock\non logind Lock: {:?}; before sleep: {}",
        opts.locker, cfg.idle.lock_before_sleep
    );
}
