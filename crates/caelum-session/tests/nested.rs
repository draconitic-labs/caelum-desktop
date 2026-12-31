//! The whole session lifecycle in `--nested` mode: a private bus with
//! stand-in systemd and logind, and this test binary itself as the
//! compositor and the lock screen. Nothing touches the real user manager,
//! session bus, logind session or display.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SESSION: &str = env!("CARGO_BIN_EXE_caelum-session");

extern "C" fn exit_ok(_: libc::c_int) {
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(0) }
}

fn on_signal_exit(sig: libc::c_int) {
    // SAFETY: installs a handler that only calls _exit, and unblocks the
    // signal in case the mask was inherited blocked.
    unsafe {
        libc::signal(sig, exit_ok as *const () as libc::sighandler_t);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// A stand-in never outlives its test, whatever happens to the session.
fn deadline() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        // SAFETY: _exit ends this stand-in process only.
        unsafe { libc::_exit(3) }
    });
}

fn ready_pipe() -> std::fs::File {
    let fd: i32 = std::env::var("CAELUM_READY_FD").unwrap().parse().unwrap();
    // SAFETY: the session passed this descriptor to us and nothing else owns it.
    unsafe { std::fs::File::from_raw_fd(fd) }
}

/// With `CAELUM_FAKE_PROBE` naming a file: on SIGTERM this stand-in first
/// connects to the session's socket, as an app reconnecting while its
/// compositor goes would, writes what happened there (`refused`,
/// `connected`, `gone` or the error), then exits 0. The handler only wakes
/// a thread that does the work; libtest runs a test on a thread of its own,
/// so blocking the signal here would not keep it from the main thread.
/// Returns whether it took SIGTERM.
fn probe_on_term() -> bool {
    let Ok(report) = std::env::var("CAELUM_FAKE_PROBE") else {
        return false;
    };
    let name = std::env::var("CAELUM_WAYLAND_DISPLAY")
        .or_else(|_| std::env::var("WAYLAND_DISPLAY"))
        .unwrap();
    let path = runtime_dir().join(name);
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two descriptors into the array.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    PROBE_PIPE.store(fds[1], std::sync::atomic::Ordering::SeqCst);
    std::thread::spawn(move || {
        let mut b = 0u8;
        // SAFETY: reads one byte into `b` from the pipe this thread owns.
        unsafe { libc::read(fds[0], (&raw mut b).cast(), 1) };
        // With `CAELUM_FAKE_PROBE_KSM` naming a file: what DrKonqi would
        // hear from `isShuttingDown` now.
        if let Ok(ksm) = std::env::var("CAELUM_FAKE_PROBE_KSM") {
            let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
            let out = Command::new("busctl")
                .args(["--address", &bus, "call", "org.kde.ksmserver", "/KSMServer"])
                .args(["org.kde.KSMServerInterface", "isShuttingDown"])
                .output()
                .unwrap();
            std::fs::write(&ksm, out.stdout).unwrap();
        }
        let what = match UnixStream::connect(&path) {
            Ok(_) => "connected".to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => "refused".to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "gone".to_owned(),
            Err(e) => e.to_string(),
        };
        std::fs::write(&report, what).unwrap();
        // SAFETY: _exit ends this stand-in process only.
        unsafe { libc::_exit(0) }
    });
    // SAFETY: installs a handler that only calls write(2), and unblocks the
    // signal in case the mask was inherited blocked.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            probe_signalled as *const () as libc::sighandler_t,
        );
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    true
}

static PROBE_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn probe_signalled(_: libc::c_int) {
    let b = 1u8;
    let fd = PROBE_PIPE.load(std::sync::atomic::Ordering::SeqCst);
    // SAFETY: write is async-signal-safe; `b` lives for the call.
    unsafe { libc::write(fd, (&raw const b).cast(), 1) };
}

/// What a stand-in's [`probe_on_term`] found, once it has written it.
fn probe_found(report: &std::path::Path) -> String {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(t) = std::fs::read_to_string(report)
            && !t.is_empty()
        {
            let _ = std::fs::remove_file(report);
            return t;
        }
        assert!(Instant::now() < end, "no probe report");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The stand-in compositor: adopts the handed-off socket and says so at
/// once, "initialises" for 300 ms, announces the socket, then greets every
/// client with `C`.
#[test]
fn fake_comp() {
    if std::env::var("CAELUM_FAKE").is_err() || std::env::var("CAELUM_WAYLAND_FD").is_err() {
        return;
    }
    if !probe_on_term() {
        on_signal_exit(libc::SIGTERM);
    }
    deadline();
    let fd: i32 = std::env::var("CAELUM_WAYLAND_FD").unwrap().parse().unwrap();
    // SAFETY: the session handed us this listening socket.
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    let mut ready = ready_pipe();
    // One that says nothing before it serves clients.
    if std::env::var("CAELUM_FAKE_COMP_PLAIN").is_err() {
        writeln!(ready, "DISPLAY=:77\nADOPTED").unwrap();
    }
    // A compositor that dies inside: it closes its readiness pipe without
    // ever accepting clients, and waits for SIGTERM.
    if std::env::var("CAELUM_FAKE_COMP_SILENT").is_ok() {
        drop(ready);
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    let name = std::env::var("CAELUM_WAYLAND_DISPLAY").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    writeln!(ready, "WAYLAND_DISPLAY={name}").unwrap();
    // `children_keep_to_their_own_dirs`: where this compositor would keep
    // its config, state and data.
    if let Ok(report) = std::env::var("CAELUM_FAKE_COMP_DIRS") {
        let mut out = String::new();
        for (k, _) in SCRATCH_XDG {
            out += &format!("{k}={}\n", std::env::var(k).unwrap_or_default());
        }
        let home = std::env::var("XDG_CONFIG_HOME").unwrap_or_default();
        let cfg = std::path::Path::new(&home).join("caelum/caelum.toml");
        out += &format!("config {}\n", cfg.is_file());
        std::fs::write(report, out).unwrap();
    }
    writeln!(ready, "DISPLAY=:77").unwrap();
    writeln!(ready, "READY").unwrap();
    // The lock shortcut (or, with `idle`, the idle policy) asks the
    // session to lock. After an idle lock, SIGUSR1 stands for a D-Bus lock
    // request while locked, which the compositor passes on as `LOCK`.
    let how = std::env::var("CAELUM_FAKE_COMP_LOCK").ok();
    if let Some(how) = &how {
        writeln!(
            ready,
            "{}",
            if how == "idle" { "LOCK idle" } else { "LOCK" }
        )
        .unwrap();
    }
    if how.as_deref() == Some("idle") {
        READY.store(ready.into_raw_fd(), std::sync::atomic::Ordering::SeqCst);
        // SAFETY: installs a handler that only calls write(2).
        unsafe { libc::signal(libc::SIGUSR1, relock as *const () as libc::sighandler_t) };
    } else {
        drop(ready);
    }
    for c in listener.incoming() {
        let _ = c.and_then(|mut c| c.write_all(b"C"));
    }
}

static READY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn relock(_: libc::c_int) {
    let msg = b"LOCK\n";
    let fd = READY.load(std::sync::atomic::Ordering::SeqCst);
    // SAFETY: write is async-signal-safe; the buffer is static.
    unsafe { libc::write(fd, msg.as_ptr().cast(), msg.len()) };
}

extern "C" fn grace_ended(_: libc::c_int) {
    let msg = b"[fake lock] grace ended\n";
    // SAFETY: write is async-signal-safe; the buffer is static.
    unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
}

/// The stand-in lock screen: reports `LOCKED`, unlocks on SIGUSR1. With
/// `CAELUM_FAKE_LOCK_CRASH` naming an existing file, it removes the file and
/// dies by SIGKILL instead (once), a crash without a core dump.
#[test]
fn fake_lock() {
    if std::env::var("CAELUM_FAKE").is_err()
        || std::env::var("CAELUM_WAYLAND_FD").is_ok()
        || std::env::var("CAELUM_READY_FD").is_err()
    {
        return;
    }
    if let Ok(f) = std::env::var("CAELUM_FAKE_LOCK_CRASH")
        && std::fs::remove_file(&f).is_ok()
    {
        // Die by a signal, as a crash does, but one that leaves no core
        // dump in the user's coredump store (abort's SIGABRT did, on every
        // run).
        // SAFETY: raise is async-signal-safe; this process ends here.
        unsafe { libc::raise(libc::SIGKILL) };
        unreachable!("SIGKILL ends the process");
    }
    if std::env::var("CAELUM_FAKE_LOCK_REFUSED").is_ok() {
        // caelum-lock's status when the compositor refuses the lock.
        std::process::exit(2);
    }
    on_signal_exit(libc::SIGUSR1);
    if !probe_on_term() {
        on_signal_exit(libc::SIGTERM);
    }
    // caelum-lock's grace period: SIGUSR2 ends it. Without one, SIGUSR2
    // kills this stand-in, so a stray one shows as a failed lock screen.
    if let Ok(ms) = std::env::var("CAELUM_LOCK_GRACE_MS") {
        // One write(2), as the session's log! does: the two share stderr,
        // and a line written in pieces interleaves with the session's.
        let line = format!("[fake lock] grace {ms} ms\n");
        let _ = std::io::stderr().write_all(line.as_bytes());
        // SAFETY: installs a handler that only calls write(2).
        unsafe {
            libc::signal(
                libc::SIGUSR2,
                grace_ended as *const () as libc::sighandler_t,
            )
        };
    }
    deadline();
    let mut ready = ready_pipe();
    writeln!(ready, "LOCKED").unwrap();
    drop(ready);
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The stand-in shell: serves Plasma's session names on the session's
/// private bus as caelum-shell does (REPLACE_EXISTING, without
/// ALLOW_REPLACEMENT), prints `OWNS <unique name>`, then `CALL <member>` for
/// each call it gets.
#[test]
fn fake_shell() {
    let Ok(addr) = std::env::var("CAELUM_FAKE_SHELL_BUS") else {
        return;
    };
    deadline();
    async_io::block_on(async {
        let conn = zbus::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let server = conn.object_server();
        server.at("/LogoutPrompt", ShellPrompt).await.unwrap();
        server.at("/Shutdown", ShellShutdown).await.unwrap();
        let dbus = zbus::fdo::DBusProxy::new(&conn).await.unwrap();
        for name in ["org.kde.LogoutPrompt", "org.kde.Shutdown"] {
            let flags = zbus::fdo::RequestNameFlags::ReplaceExisting.into();
            let r = dbus
                .request_name(name.try_into().unwrap(), flags)
                .await
                .unwrap();
            assert_eq!(r, zbus::fdo::RequestNameReply::PrimaryOwner, "{name}");
        }
        println!("OWNS {}", conn.unique_name().unwrap());
        std::future::pending::<()>().await;
    });
}

fn shell_got(member: &str) {
    println!("CALL {member}");
}

struct ShellPrompt;

#[zbus::interface(name = "org.kde.LogoutPrompt")]
impl ShellPrompt {
    #[zbus(name = "promptLogout")]
    fn prompt_logout(&self) {
        shell_got("promptLogout");
    }

    #[zbus(name = "promptShutDown")]
    fn prompt_shut_down(&self) {
        shell_got("promptShutDown");
    }

    #[zbus(name = "promptReboot")]
    fn prompt_reboot(&self) {
        shell_got("promptReboot");
    }

    #[zbus(name = "promptAll")]
    fn prompt_all(&self) {
        shell_got("promptAll");
    }
}

struct ShellShutdown;

#[zbus::interface(name = "org.kde.Shutdown")]
impl ShellShutdown {
    #[zbus(name = "logout")]
    fn logout(&self) {
        shell_got("logout");
    }

    #[zbus(name = "logoutAndShutdown")]
    fn logout_and_shutdown(&self) {
        shell_got("logoutAndShutdown");
    }

    #[zbus(name = "logoutAndReboot")]
    fn logout_and_reboot(&self) {
        shell_got("logoutAndReboot");
    }

    #[zbus(name = "saveSession")]
    fn save_session(&self) {
        shell_got("saveSession");
    }
}

/// A running [`fake_shell`]; killed when dropped.
struct Shell {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    unique: String,
}

impl Shell {
    fn start(bus: &str) -> Shell {
        let me = std::env::current_exe().unwrap();
        let mut cmd = Command::new(me);
        cmd.args(["fake_shell", "--exact", "--nocapture", "--test-threads=1"])
            .env("CAELUM_FAKE_SHELL_BUS", bus)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let (tx, lines) = mpsc::channel();
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                eprintln!("  shell| {l}");
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let mut s = Shell {
            child,
            lines,
            seen: Vec::new(),
            unique: String::new(),
        };
        // libtest's "test fake_shell ... " starts the same line.
        let owns = s.expect("OWNS ");
        s.unique = owns.split("OWNS ").nth(1).unwrap().trim().to_owned();
        s
    }

    fn expect(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        if let Some(l) = self.seen.iter().find(|l| l.contains(needle)) {
            return l.clone();
        }
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let l = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("the shell stand-in never printed {needle:?}"));
            self.seen.push(l.clone());
            if l.contains(needle) {
                return l;
            }
        }
    }

    /// The lines so far that contain `needle`, after waiting `settle` for more.
    fn count(&mut self, needle: &str, settle: Duration) -> usize {
        while let Ok(l) = self.lines.recv_timeout(settle) {
            self.seen.push(l);
        }
        self.seen.iter().filter(|l| l.contains(needle)).count()
    }

    /// Dies as a crashed shell does: its connection closes.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `busctl --address bus ARGS`: its stdout, or its stderr as the error.
fn busctl(bus: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new("busctl")
        .args(["--address", bus])
        .args(args)
        .output()
        .unwrap();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// The unique name that owns `name`, if any.
fn owner(bus: &str, name: &str) -> Option<String> {
    let out = busctl(
        bus,
        &[
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            "s",
            name,
        ],
    )
    .ok()?;
    Some(
        out.trim()
            .trim_start_matches("s ")
            .trim_matches('"')
            .to_owned(),
    )
}

/// Calls one of Plasma's session methods, as libkworkspace does.
fn plasma_call(bus: &str, member: &str) -> Result<String, String> {
    let (name, path) = if member.starts_with("prompt") {
        ("org.kde.LogoutPrompt", "/LogoutPrompt")
    } else {
        ("org.kde.Shutdown", "/Shutdown")
    };
    busctl(bus, &["call", name, path, name, member])
}

struct Run {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    bus: Option<String>,
    /// This session's own runtime directory, where it binds its socket.
    runtime: std::path::PathBuf,
}

/// Runs started by this test process, for their runtime directories' names.
static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl Run {
    fn start(extra_env: &[(&str, &str)]) -> Run {
        Run::start_with(extra_env, &[])
    }

    fn start_with(extra_env: &[(&str, &str)], extra_args: &[&str]) -> Run {
        let me = std::env::current_exe().unwrap();
        let me = me.to_str().unwrap();
        let cfg = caelum_config_dir().join("empty.toml");
        std::fs::write(&cfg, "").unwrap();
        let mut cmd = Command::new(SESSION);
        // Commands use desktop-entry Exec quoting; the path may have spaces.
        cmd.args(["--nested", "--config", cfg.to_str().unwrap()])
            .args([
                "--compositor",
                &format!("\"{me}\" fake_comp --exact --nocapture --test-threads=1"),
            ])
            .args([
                "--locker",
                &format!("\"{me}\" fake_lock --exact --nocapture --test-threads=1"),
            ])
            .args(extra_args)
            .env("CAELUM_FAKE", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // Never the user's config, state or data, even for reading.
        for (k, sub) in SCRATCH_XDG {
            let d = caelum_config_dir().join("nested-xdg").join(sub);
            std::fs::create_dir_all(&d).unwrap();
            cmd.env(k, d);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        // Its own runtime directory: sessions of tests running side by side
        // each take the lowest free `wayland-caelum-test-N`, so in a shared
        // one a session starting just after another ended took its name,
        // and "socket left behind" saw the newcomer's socket (`lifecycle`,
        // under load). Short, under the runner's, for socket path limits.
        let n = RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let runtime = runtime_dir().join(format!("r{}-{n}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(
            &runtime,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        cmd.env("XDG_RUNTIME_DIR", &runtime);
        // A test killed outright (a timeout) still ends its session: SIGKILL
        // when the spawning test thread dies, and the session's compositor,
        // locker and bus get their own parent-death signals. Not SIGTERM: a
        // session stuck before its event loop never reads it, and lived on
        // with its bus (`a_killed_test_leaves_nothing`). A passing or
        // failing test ends its session gently first, in `Drop`.
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let (tx, lines) = mpsc::channel();
        let err = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                eprintln!("  | {l}");
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Run {
            child,
            lines,
            seen: Vec::new(),
            bus: None,
            runtime,
        }
    }

    /// Waits for a log line containing `needle`; returns it.
    /// Where the first line with `needle` came among those seen so far.
    fn nth(&self, needle: &str) -> usize {
        let at = self.seen.iter().position(|l| l.contains(needle));
        at.unwrap_or_else(|| panic!("no log line with {needle:?} yet"))
    }

    fn expect(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        if let Some(l) = self.seen.iter().find(|l| l.contains(needle)) {
            return l.clone();
        }
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let l = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no log line with {needle:?}"));
            if self.bus.is_none()
                && let Some(a) = l.split("private bus ").nth(1)
            {
                self.bus = Some(a.trim().to_owned());
            }
            self.seen.push(l.clone());
            if l.contains(needle) {
                return l;
            }
        }
    }

    fn call(&mut self, method: &str, args: &[&str]) {
        self.expect("private bus ");
        let bus = self.bus.clone().unwrap();
        let st = Command::new("busctl")
            .args([
                "--address",
                &bus,
                "call",
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.caelum.FakeLogin",
                method,
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "busctl {method}");
    }

    fn comp_pid(&mut self, generation: u32) -> i32 {
        let l = self.expect(&format!("generation {generation})"));
        l.split("pid ")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn wait(&mut self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                while let Ok(l) = self.lines.recv_timeout(Duration::from_millis(200)) {
                    self.seen.push(l);
                }
                return st.code().unwrap_or(-1);
            }
            assert!(Instant::now() < deadline, "session did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn term(&self) {
        // SAFETY: signalling our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
    }
}

/// A failed test still ends its session: SIGTERM (it stops its compositor
/// and locker), then SIGKILL after 5 s (they get SIGTERM as their parent
/// dies). Then the files of a session that could not remove them go.
impl Drop for Run {
    fn drop(&mut self) {
        let pid = self.child.id();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            self.term();
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && !matches!(self.child.try_wait(), Ok(Some(_))) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        if !bus_gone(pid) {
            eprintln!("the private bus outlived its session; stopping it");
            stop_private_bus(pid);
        }
        let dir = caelum_config_dir().join(format!("nested-{pid}"));
        clear_run_dir(&dir);
        clear_runtime_dir(&self.runtime);
    }
}

/// A run's runtime directory ([`Run::runtime`]), where a session killed
/// outright leaves its socket and its lock file.
fn clear_runtime_dir(dir: &std::path::Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name()
            .to_string_lossy()
            .starts_with("wayland-caelum-test-")
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// The nested session's private dbus-daemon, found by its config path.
fn private_bus(session: u32) -> Vec<i32> {
    let want = format!("nested-{session}/bus.conf");
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse::<i32>().ok()?;
            let cmd = std::fs::read(e.path().join("cmdline")).ok()?;
            let cmd = String::from_utf8_lossy(&cmd);
            (cmd.starts_with("dbus-daemon\0") && cmd.contains(&want)).then_some(pid)
        })
        .collect()
}

/// The session's bus supervisor stops it however the session ends; this
/// is the last resort if that ever fails.
fn stop_private_bus(session: u32) {
    for pid in private_bus(session) {
        // SAFETY: signalling the bus this test's session started.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// Waits up to 5 s for the session's private bus to be gone.
fn bus_gone(session: u32) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if private_bus(session).is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// The config, state and data directories a nested session gives its
/// compositor and lock screen, under its run directory (main.rs
/// `SCRATCH_XDG`).
const SCRATCH_XDG: [(&str, &str); 3] = [
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_DATA_HOME", "data"),
];

/// A nested session's run directory, which a session killed outright
/// leaves behind: its bus's files and its children's directories.
fn clear_run_dir(dir: &std::path::Path) {
    for f in ["bus", "bus.conf"] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    for (_, sub) in SCRATCH_XDG {
        let _ = std::fs::remove_dir_all(dir.join(sub));
    }
    let _ = std::fs::remove_dir(dir);
}

/// Where nested sessions keep their run directories: resolved as the
/// session does (`caelum_config::paths::cache_home`, so `$XDG_CACHE_HOME`
/// when set), not assumed to be `~/.cache`.
fn caelum_config_dir() -> std::path::PathBuf {
    let d = caelum_config::paths::cache_home().join("caelum-test");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn runtime_dir() -> std::path::PathBuf {
    std::env::var("XDG_RUNTIME_DIR").map(Into::into).unwrap()
}

/// Processes holding `pipe` (`pipe:[inode]`), among those this user can read.
fn holders(pipe: &str) -> Vec<i32> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|f| std::fs::read_link(f.path()).is_ok_and(|l| l.to_str() == Some(pipe)))
        {
            out.push(pid);
        }
    }
    out
}

/// The session takes the power, suspend and hibernate keys from logind as
/// powerdevil does, and only the session process holds that lock: no child
/// inherits it, so it ends the moment the session exits or crashes and
/// logind handles the keys again.
#[test]
fn key_inhibitor_ends_with_the_session() {
    let mut r = Run::start(&[]);
    let line = r.expect(
        "[fake] Inhibit handle-power-key:handle-suspend-key:handle-hibernate-key block pipe:[",
    );
    let pipe = line.rsplit(' ').next().unwrap().to_owned();
    let session = r.child.id() as i32;
    let comp = r.comp_pid(1);
    r.expect("compositor ready");
    // Within the nested session the stand-in logind keeps the read end in
    // the same process; the compositor (and anything else) holds neither.
    assert_eq!(holders(&pipe), [session], "only the session holds {pipe}");
    assert!(!holders(&pipe).contains(&comp));
    // A crash: nothing can release it but the kernel closing the fd.
    r.child.kill().unwrap();
    r.child.wait().unwrap();
    assert_eq!(
        holders(&pipe),
        Vec::<i32>::new(),
        "{pipe} outlived the session"
    );
    // Nor does the private bus outlive a SIGKILLed session.
    assert!(
        bus_gone(session as u32),
        "the private bus outlived the session"
    );
}

/// Run by `a_killed_test_leaves_nothing` as a test of its own: starts a
/// session, locks it (so the stand-in lock screen runs too), prints
/// `SESSION <pid>`, then `panic`s or waits to be killed.
#[test]
fn victim() {
    let Ok(how) = std::env::var("CAELUM_VICTIM") else {
        return;
    };
    let mut r = Run::start(&[("CAELUM_FAKE_COMP_LOCK", "1")]);
    r.expect("screen locked");
    println!("SESSION {}", r.child.id());
    if how == "panic" {
        std::thread::sleep(Duration::from_millis(200));
        panic!("the victim fails on purpose");
    }
    std::thread::sleep(Duration::from_secs(30));
}

/// `/proc/<pid>/stat`'s start time, which tells a process from a later
/// one with its PID.
fn start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised name; the start time is field 22.
    stat.rsplit_once(") ")?.1.split(' ').nth(19)?.parse().ok()
}

/// Ended, not yet reaped by its parent: the victim never waits for a
/// session that is killed under it.
fn zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| Some(s.rsplit_once(") ")?.1.starts_with('Z')))
        .unwrap_or(true)
}

fn parent(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()
}

/// `root`'s descendants with their start times and command lines.
fn descendants(root: i32) -> Vec<(i32, u64, String)> {
    let all: Vec<i32> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    let mut tree = vec![root];
    let mut out = Vec::new();
    while let Some(p) = tree.pop() {
        for &c in &all {
            if parent(c) == Some(p)
                && let Some(t) = start_time(c)
            {
                let cmd = std::fs::read(format!("/proc/{c}/cmdline")).unwrap_or_default();
                let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
                out.push((c, t, cmd));
                tree.push(c);
            }
        }
    }
    out
}

/// A nested test leaves no process behind, whichever way it ends: it
/// fails (a panic), it is killed outright mid-run (a timeout), it is
/// killed while its session hangs (stopped, so it reads no signal), or its
/// session is killed outright. Each run starts the session, its private
/// bus, the stand-in compositor and the stand-in lock screen.
#[test]
fn a_killed_test_leaves_nothing() {
    let me = std::env::current_exe().unwrap();
    for how in [
        "panic",
        "kill the test",
        "kill the test, session hung",
        "kill the session",
    ] {
        let mut cmd = Command::new(&me);
        cmd.args(["victim", "--exact", "--nocapture", "--test-threads=1"])
            .env(
                "CAELUM_VICTIM",
                if how == "panic" { "panic" } else { "wait" },
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut test = cmd.spawn().unwrap();
        let tid = test.id() as i32;
        let (tx, rx) = mpsc::channel();
        let out = test.stdout.take().unwrap();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(p) = l.split("SESSION ").nth(1) {
                    let _ = tx.send(p.trim().parse::<i32>().unwrap());
                }
            }
        });
        let session = rx
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{how}: the victim printed no session"));
        let procs = descendants(tid);
        let has = |what: &str| procs.iter().any(|(_, _, c)| c.contains(what));
        assert!(
            procs.iter().any(|(p, _, _)| *p == session)
                && has("dbus-daemon")
                && has("fake_comp")
                && has("fake_lock"),
            "{how}: {procs:#?}"
        );
        match how {
            "panic" => {}
            "kill the test" => test.kill().unwrap(),
            "kill the test, session hung" => {
                // SAFETY: stopping, then killing, this test's own processes.
                unsafe { libc::kill(session, libc::SIGSTOP) };
                test.kill().unwrap();
            }
            "kill the session" => {
                // SAFETY: killing the session the victim started.
                unsafe { libc::kill(session, libc::SIGKILL) };
            }
            _ => unreachable!(),
        }
        let end = Instant::now() + Duration::from_secs(10);
        let alive = || {
            procs
                .iter()
                .filter(|(p, t, _)| start_time(*p) == Some(*t) && !zombie(*p))
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut left = alive();
        while !left.is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            left = alive();
        }
        let _ = test.kill();
        let _ = test.wait();
        for (p, _, _) in &left {
            // SAFETY: still the process recorded above (same start time).
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        assert!(left.is_empty(), "{how}: left behind {left:#?}");
        // A session killed outright leaves its run directory, and a victim
        // killed outright its first run's runtime directory.
        let dir = caelum_config_dir().join(format!("nested-{session}"));
        clear_run_dir(&dir);
        clear_runtime_dir(&runtime_dir().join(format!("r{tid}-0")));
        eprintln!(
            "{how}: all {} processes under the test are gone",
            procs.len()
        );
    }
}

/// The nested compositor and lock screen keep their config, state and data
/// in the run's directory, with a copy of the session's config, never in
/// the user's (the real compositor writes state at every start); the
/// session clears them at the end.
#[test]
fn children_keep_to_their_own_dirs() {
    let report = caelum_config_dir().join(format!("dirs-{}", std::process::id()));
    let mut r = Run::start(&[("CAELUM_FAKE_COMP_DIRS", report.to_str().unwrap())]);
    r.expect("compositor ready");
    let run = caelum_config_dir().join(format!("nested-{}", r.child.id()));
    let text = std::fs::read_to_string(&report).unwrap();
    let _ = std::fs::remove_file(&report);
    for (k, sub) in SCRATCH_XDG {
        let want = format!("{k}={}", run.join(sub).display());
        assert!(text.lines().any(|l| l == want), "{want} in\n{text}");
    }
    assert!(
        text.contains("config true"),
        "the session's config copied:\n{text}"
    );
    r.term();
    r.expect("is back to its");
    assert_eq!(r.wait(), 0);
    for (_, sub) in SCRATCH_XDG {
        assert!(!run.join(sub).exists(), "{sub} left behind");
    }
}

/// Start, connect before the compositor is ready, lock, unlock, log out.
#[test]
fn lifecycle() {
    let mut r = Run::start(&[]);
    let bound = r.expect("bound wayland-caelum-test-");
    let name = bound.rsplit(' ').next().unwrap().to_owned();
    // The handoff: a client connects while the compositor is still
    // initialising and is served once it is up.
    let t0 = Instant::now();
    let mut c = UnixStream::connect(r.runtime.join(&name)).unwrap();
    let connect_ms = t0.elapsed().as_millis();
    let mut b = [0u8; 1];
    c.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"C");
    eprintln!(
        "connected in {connect_ms} ms, served after {} ms",
        t0.elapsed().as_millis()
    );
    // The systemd chain ran beside the compositor's start-up: the target was
    // started before the compositor was far enough to serve clients.
    r.expect("[fake] StartUnit caelum-session.target replace");
    r.expect("compositor ready");
    let started = r.nth("StartUnit caelum-session.target");
    assert!(started < r.nth("compositor accepts clients"));
    assert!(started < r.nth("compositor ready"));
    // A process keeps the environment it starts with, so kded6 and the
    // others would never see a `DISPLAY` that came later. (That caelum-comp
    // names it before `ADOPTED`: its `tests/xwm.rs`.)
    r.nth("caelum-session.target starts with DISPLAY=:77");
    r.expect("autostart: ");
    // Plasma's login sound, once autostart has run.
    r.expect("[fake] StartUnit plasma-startupsound.service replace");

    r.call("EmitLock", &[]);
    r.expect("screen locked");
    r.expect("[fake] SetLockedHint true");
    r.call("EmitUnlock", &[]);
    r.expect("unlocked");
    r.expect("[fake] SetLockedHint false");

    // Sleep while unlocked: lock first, then let sleep go ahead.
    r.call("EmitPrepareForSleep", &["b", "true"]);
    r.expect("locking before sleep");
    r.expect("screen locked");
    r.call("EmitPrepareForSleep", &["b", "false"]);
    r.call("EmitUnlock", &[]);
    r.expect("unlocked");

    r.term();
    r.expect("[fake] StopUnit caelum-session.target replace");
    r.expect("stopped caelum-session.target");
    r.expect("is back to its");
    assert_eq!(r.wait(), 0);
    assert!(!r.runtime.join(&name).exists(), "socket left behind");
}

/// A compositor that does not say it has the session's socket: the units
/// start once it announces one, not before.
#[test]
fn a_compositor_without_adopted() {
    let mut r = Run::start(&[("CAELUM_FAKE_COMP_PLAIN", "1")]);
    r.expect("[fake] StartUnit caelum-session.target replace");
    r.expect("compositor set DISPLAY=:77");
    r.expect("compositor ready");
    let started = r.nth("StartUnit caelum-session.target");
    assert!(r.nth("compositor accepts clients") < started);
    r.expect("autostart: ");
    r.term();
    r.expect("stopped caelum-session.target");
    assert_eq!(r.wait(), 0);
}

/// The compositor's `LOCK` (idle policy, lock shortcut) starts the session's
/// supervised lock screen, as logind's Lock does.
#[test]
fn compositor_lock_request_locks() {
    let mut r = Run::start(&[("CAELUM_FAKE_COMP_LOCK", "1")]);
    r.expect("compositor ready");
    r.expect("compositor asks to lock");
    r.expect("screen locked");
    // A lock on request has no grace period, so nothing ends one.
    r.call("EmitLock", &[]);
    r.call("EmitUnlock", &[]);
    r.expect("unlocked");
    r.term();
    assert_eq!(r.wait(), 0);
    assert!(
        !r.seen
            .iter()
            .any(|l| l.contains("grace") || l.contains("the lock screen failed")),
        "{:#?}",
        r.seen
    );
}

/// The idle policy's lock gets Plasma's grace period (`LockGrace`, 5 s by
/// default), as the first lock screen's `CAELUM_LOCK_GRACE_MS`. A lock
/// request (logind's Lock, or the compositor passing on one made while
/// locked) or sleep ends it, by SIGUSR2; a lock screen started again after a
/// crash has none.
#[test]
fn idle_lock_has_a_grace_period() {
    for end in ["EmitLock", "EmitPrepareForSleep", "compositor"] {
        let mut r = Run::start(&[("CAELUM_FAKE_COMP_LOCK", "idle")]);
        r.expect("compositor asks to lock (idle)");
        r.expect("input within 5s unlocks it");
        r.expect("[fake lock] grace 5000 ms");
        r.expect("screen locked");
        let args: &[&str] = if end == "EmitPrepareForSleep" {
            &["b", "true"]
        } else {
            &[]
        };
        let comp = r.comp_pid(1);
        let request = |r: &mut Run| {
            if end == "compositor" {
                // SAFETY: signals the stand-in compositor this test started.
                unsafe { libc::kill(comp, libc::SIGUSR1) };
            } else {
                r.call(end, args);
            }
        };
        request(&mut r);
        r.expect("the lock screen's grace period ends");
        r.expect("[fake lock] grace ended");
        // Only once.
        request(&mut r);
        if end == "EmitPrepareForSleep" {
            r.call(end, &["b", "false"]);
        }
        // The second request reaches the session before the unlock.
        while end == "compositor"
            && r.seen
                .iter()
                .filter(|l| l.contains("compositor asks to lock"))
                .count()
                < 3
        {
            let l = r.lines.recv_timeout(Duration::from_secs(10));
            r.seen.push(l.expect("the second request arrives"));
        }
        r.call("EmitUnlock", &[]);
        r.expect("unlocked");
        r.term();
        assert_eq!(r.wait(), 0);
        let count = |what: &str| r.seen.iter().filter(|l| l.contains(what)).count();
        assert_eq!(count("grace period ends"), 1, "{end}: {:#?}", r.seen);
        assert_eq!(count("the lock screen failed"), 0, "{end}: {:#?}", r.seen);
    }

    let flag = caelum_config_dir().join(format!("crash-once-grace-{}", std::process::id()));
    std::fs::write(&flag, "").unwrap();
    let mut r = Run::start(&[
        ("CAELUM_FAKE_COMP_LOCK", "idle"),
        ("CAELUM_FAKE_LOCK_CRASH", flag.to_str().unwrap()),
    ]);
    r.expect("input within 5s unlocks it");
    r.expect("the lock screen failed");
    r.expect("screen locked");
    r.call("EmitUnlock", &[]);
    r.expect("unlocked");
    r.term();
    assert_eq!(r.wait(), 0);
    let started: Vec<&String> = r
        .seen
        .iter()
        .filter(|l| l.contains("started the lock screen"))
        .collect();
    assert_eq!(started.len(), 2, "{started:#?}");
    assert!(
        !started[1].contains("unlocks it"),
        "a lock screen started again needs the password: {started:#?}"
    );
}

/// A crashed lock screen is started again; the screen stays locked.
#[test]
fn locker_crash_respawns() {
    let flag = caelum_config_dir().join(format!("crash-once-{}", std::process::id()));
    std::fs::write(&flag, "").unwrap();
    let mut r = Run::start(&[("CAELUM_FAKE_LOCK_CRASH", flag.to_str().unwrap())]);
    r.expect("compositor ready");
    r.call("EmitLock", &[]);
    r.expect("the lock screen failed");
    r.expect("screen locked");
    r.call("EmitUnlock", &[]);
    r.expect("unlocked");
    r.term();
    assert_eq!(r.wait(), 0);
}

/// A compositor crash while unlocked restarts it on the same socket; while
/// locked it ends the session (never an unlocked desktop without a password).
#[test]
fn compositor_crash_policy() {
    let mut r = Run::start(&[]);
    r.expect("compositor ready");
    let pid = r.comp_pid(1);
    // The compositor runs in a scope of its own in session.slice, its
    // memory never swapped, not in the login session's scope.
    r.expect(&format!(
        "[fake] StartTransientUnit caelum-comp.scope fail Slice=session.slice \
         PIDs=Some([{pid}]) MemorySwapMax=Some(0) MemoryMin=Some(209715200)"
    ));
    r.expect("compositor in session.slice/caelum-comp.scope");
    // SAFETY: killing the stand-in compositor this test started.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    r.expect("restarting the compositor on wayland-caelum-test-");
    let pid2 = r.comp_pid(2);
    // The restarted one too; the crashed one's scope still has the name.
    r.expect("[fake] StartTransientUnit caelum-comp.scope: exists");
    r.expect(&format!(
        "[fake] StartTransientUnit caelum-comp-{pid2}.scope fail Slice=session.slice \
         PIDs=Some([{pid2}]) MemorySwapMax=Some(0) MemoryMin=Some(209715200)"
    ));
    r.expect(&format!(
        "compositor in session.slice/caelum-comp-{pid2}.scope"
    ));
    // A restart keeps the socket accepting: a client is served by the new
    // compositor.
    let bound = r.expect("bound wayland-caelum-test-");
    let name = bound.rsplit(' ').next().unwrap().to_owned();
    let mut c = UnixStream::connect(r.runtime.join(&name)).unwrap();
    let mut b = [0u8; 1];
    c.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"C");
    assert!(!r.seen.iter().any(|l| l.contains("refuses new clients")));
    r.call("EmitLock", &[]);
    r.expect("screen locked");
    // SAFETY: as above.
    unsafe { libc::kill(pid2, libc::SIGKILL) };
    r.expect("crashed while the screen was locked");
    r.expect("is back to its");
    assert_eq!(r.wait(), 1);
}

/// Plasma's names that report on the session: the Plasma version System
/// Monitor shows (from plasma-workspace's AppStream file), and DrKonqi's
/// `isShuttingDown`, false while the session runs and true once it ends,
/// when apps crash as their compositor goes (asked by the stand-in
/// compositor at its SIGTERM).
#[test]
fn plasma_reports_version_and_ending() {
    let data = caelum_config_dir().join(format!("data-dirs-{}", std::process::id()));
    std::fs::create_dir_all(data.join("metainfo")).unwrap();
    let meta = data.join("metainfo/org.kde.plasmashell.metainfo.xml");
    std::fs::write(&meta, "<releases><release version=\"6.8.4\"/></releases>").unwrap();
    let report = caelum_config_dir().join(format!("probe-ksm-end-{}", std::process::id()));
    let ksm = caelum_config_dir().join(format!("probe-ksm-{}", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&ksm);
    let mut r = Run::start(&[
        ("CAELUM_FAKE_PROBE", report.to_str().unwrap()),
        ("CAELUM_FAKE_PROBE_KSM", ksm.to_str().unwrap()),
        ("XDG_DATA_DIRS", data.to_str().unwrap()),
    ]);
    r.expect("compositor ready");
    r.expect("(Plasma 6.8.4)");
    let bus = r.bus.clone().unwrap();
    let busctl = |args: &[&str]| {
        let out = Command::new("busctl")
            .args(["--address", &bus])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "busctl {args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let version = busctl(&[
        "get-property",
        "org.kde.plasmashell",
        "/MainApplication",
        "org.qtproject.Qt.QCoreApplication",
        "applicationVersion",
    ]);
    assert_eq!(version.trim(), "s \"6.8.4\"");
    let ending = busctl(&[
        "call",
        "org.kde.ksmserver",
        "/KSMServer",
        "org.kde.KSMServerInterface",
        "isShuttingDown",
    ]);
    assert_eq!(ending.trim(), "b false");
    r.term();
    assert_eq!(r.wait(), 0);
    assert_eq!(probe_found(&report), "refused");
    assert_eq!(std::fs::read_to_string(&ksm).unwrap().trim(), "b true");
    std::fs::remove_file(&ksm).unwrap();
    std::fs::remove_file(&meta).unwrap();
    std::fs::remove_dir(data.join("metainfo")).unwrap();
    std::fs::remove_dir(&data).unwrap();
}

/// The session ends: its socket refuses new clients before the compositor
/// gets SIGTERM, so an app that reconnects while its compositor goes gets
/// ECONNREFUSED and exits instead of waiting in the backlog (Krusader,
/// KWrite, Dolphin and Konsole crashed there). The stand-in compositor
/// connects as such an app the moment SIGTERM reaches it.
#[test]
fn a_client_after_the_end_is_refused() {
    let report = caelum_config_dir().join(format!("probe-end-{}", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let mut r = Run::start(&[("CAELUM_FAKE_PROBE", report.to_str().unwrap())]);
    r.expect("compositor ready");
    r.term();
    r.expect("refuses new clients");
    r.expect("is back to its");
    assert_eq!(r.wait(), 0);
    assert_eq!(probe_found(&report), "refused");
}

/// The same where the session gives up on its compositor: one that closed
/// its readiness pipe without accepting clients gets SIGTERM only after
/// the socket refuses (every give-up goes through `finish`). And after a
/// crash while locked, which ends the session with no compositor left, the
/// lock screen's probe at its SIGTERM never gets into a backlog: refused,
/// or the socket already gone with the session.
#[test]
fn a_client_after_giving_up_is_refused() {
    let report = caelum_config_dir().join(format!("probe-silent-{}", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let mut r = Run::start(&[
        ("CAELUM_FAKE_PROBE", report.to_str().unwrap()),
        ("CAELUM_FAKE_COMP_SILENT", "1"),
    ]);
    r.expect("closed its readiness pipe without accepting clients");
    r.expect("refuses new clients");
    // The units it started beside that compositor go with it.
    r.expect("[fake] StopUnit caelum-session.target replace");
    r.expect("is back to its");
    assert_eq!(r.wait(), 1);
    assert_eq!(probe_found(&report), "refused");
    drop(r);

    let report = caelum_config_dir().join(format!("probe-locked-{}", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let mut r = Run::start(&[("CAELUM_FAKE_PROBE", report.to_str().unwrap())]);
    r.expect("compositor ready");
    let pid = r.comp_pid(1);
    r.call("EmitLock", &[]);
    r.expect("screen locked");
    // SAFETY: killing the stand-in compositor this test started; SIGKILL,
    // so its own probe stays out of it.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    r.expect("crashed while the screen was locked");
    r.expect("refuses new clients");
    assert_eq!(r.wait(), 1);
    let found = probe_found(&report);
    eprintln!("the lock screen's probe: {found}");
    assert!(found == "refused" || found == "gone", "{found}");
}

#[test]
fn refused_lock_is_neither_retried_nor_an_unlock() {
    let mut r = Run::start(&[("CAELUM_FAKE_LOCK_REFUSED", "1")]);
    r.expect("compositor ready");
    r.call("EmitLock", &[]);
    r.expect("the compositor refused the lock");
    r.term();
    assert_eq!(r.wait(), 0);
    let starts = r
        .seen
        .iter()
        .filter(|l| l.contains("started the lock screen"))
        .count();
    assert_eq!(starts, 1, "a refused locker is not started again");
    assert!(
        !r.seen
            .iter()
            .any(|l| l.contains("SetLockedHint false") || l.contains("] unlocked")),
        "a refusal is no unlock"
    );
}

/// The shell restarts: while it is away Plasma's session names stay with
/// the session, so the bus has an owner to call and starts nothing (in a
/// real session, Plasma's `ksmserver-logout-greeter`), and a `promptLogout`
/// made in that window reaches the shell, once, when it is back.
#[test]
fn plasma_names_wait_for_the_shell() {
    let mut r = Run::start(&[]);
    r.expect("compositor ready");
    // Autostart runs inside the session's event loop: calls made meanwhile
    // wait in its queue. Under load (~450 ms of autostart) the session took
    // them up only after the new shell was back, so the second press was
    // no longer folded into the held first one and the shell got both.
    r.expect("autostart: ");
    r.expect("org.kde.LogoutPrompt: PrimaryOwner, org.kde.Shutdown: PrimaryOwner");
    let bus = r.bus.clone().unwrap();
    let mut shell = Shell::start(&bus);
    for name in ["org.kde.LogoutPrompt", "org.kde.Shutdown"] {
        assert_eq!(owner(&bus, name), Some(shell.unique.clone()), "{name}");
    }
    let first = shell.unique.clone();
    shell.kill();
    // The restart window: the names go back to the session.
    let end = Instant::now() + Duration::from_secs(5);
    let session = loop {
        match owner(&bus, "org.kde.LogoutPrompt") {
            Some(o) if o != first => break o,
            _ => {}
        }
        assert!(
            Instant::now() < end,
            "the names did not go back to the session"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(owner(&bus, "org.kde.Shutdown"), Some(session.clone()));
    // The call is answered there, twice (the power button pressed again).
    for _ in 0..2 {
        plasma_call(&bus, "promptLogout").expect("promptLogout while the shell is away");
    }
    r.expect("promptLogout reached the session: the shell is away");
    let mut shell = Shell::start(&bus);
    assert_ne!(shell.unique, session);
    shell.expect("CALL promptLogout");
    r.expect("passed promptLogout to the shell");
    assert_eq!(shell.count("CALL ", Duration::from_millis(500)), 1);
    // The shell's own calls go straight to it.
    plasma_call(&bus, "promptAll").unwrap();
    shell.expect("CALL promptAll");
    r.term();
    assert_eq!(r.wait(), 0);
    let passed = r.seen.iter().filter(|l| l.contains("passed ")).count();
    assert_eq!(passed, 1, "held once, passed once");
}

/// The shell does not come back: `logout`, `logoutAndReboot` and
/// `logoutAndShutdown` still happen (logind's Reboot and PowerOff, as
/// Plasma's session backend calls them), while a prompt is dropped, never
/// acted on unseen.
#[test]
fn leaving_without_the_shell() {
    let mut r = Run::start_with(&[], &["--shell-wait", "300"]);
    r.expect("compositor ready");
    r.expect("org.kde.Shutdown: PrimaryOwner");
    let bus = r.bus.clone().unwrap();
    // Every method Plasma has, under Plasma's name for it.
    let dropped = [
        "promptShutDown",
        "promptReboot",
        "promptLogout",
        "promptAll",
        "saveSession",
    ];
    for m in dropped {
        plasma_call(&bus, m).unwrap_or_else(|e| panic!("{m}: {e}"));
    }
    for m in dropped {
        r.expect(&format!("dropped {m}"));
    }
    assert!(
        !r.seen
            .iter()
            .any(|l| l.contains("[fake] PowerOff") || l.contains("[fake] Reboot")),
        "a prompt acted"
    );
    plasma_call(&bus, "logoutAndReboot").unwrap();
    r.expect("[fake] Reboot true");
    plasma_call(&bus, "logoutAndShutdown").unwrap();
    r.expect("[fake] PowerOff true");
    plasma_call(&bus, "logout").unwrap();
    r.expect("logout: ending the session");
    assert_eq!(r.wait(), 0);
    r.expect("stopped caelum-session.target");
}
