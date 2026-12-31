//! A private headless compositor for the integration tests.

// Each test file uses its own part of this.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

/// The compositor under test: another build's with `CAELUM_TEST_COMP`, to
/// see a test fail before its fix.
fn comp() -> PathBuf {
    std::env::var_os("CAELUM_TEST_COMP")
        .map_or_else(|| env!("CARGO_BIN_EXE_caelum-comp").into(), PathBuf::from)
}

/// A private headless compositor, in a scratch runtime dir.
pub struct Session {
    child: Child,
    pub dir: PathBuf,
    display: String,
}

impl Session {
    /// With Xwayland up; `None` when it is not installed.
    pub fn start(name: &str) -> Option<Session> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        if !std::env::split_paths(&path).any(|d| d.join("Xwayland").is_file()) {
            eprintln!("skipped: no Xwayland on PATH");
            return None;
        }
        let mut session = Session::start_wayland(name);
        let ready = "Xwayland ready on DISPLAY=";
        let log = session.wait_log(ready);
        session.display = log[log.find(ready).unwrap() + ready.len()..]
            .chars()
            .take_while(|c| *c == ':' || c.is_ascii_digit())
            .collect();
        Some(session)
    }

    /// With its Wayland and IPC sockets up.
    pub fn start_wayland(name: &str) -> Session {
        Session::start_with(name, "", &[])
    }

    /// [`Session::start_wayland`] with a `caelum.toml` and more environment.
    pub fn start_with(name: &str, config: &str, env: &[(&str, &Path)]) -> Session {
        let (dir, mut comp) = Session::command(name, config, env);
        let child = comp.args(["--socket", "cxr"]).spawn().unwrap();
        let mut session = Session {
            child,
            dir,
            display: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !(session.socket().exists() && session.ipc().exists()) {
            session.check(deadline, "no sockets");
        }
        session
    }

    /// As `caelum-session` starts it: its Wayland socket is bound already,
    /// and it writes its start-up lines to the pipe returned.
    pub fn start_handed(name: &str, env: &[(&str, &Path)]) -> (Session, impl BufRead + use<>) {
        let (dir, mut comp) = Session::command(name, "", env);
        let socket = UnixListener::bind(dir.join("run/cxr")).unwrap();
        let (lines, ready) = std::io::pipe().unwrap();
        let fds = [socket.as_raw_fd(), ready.as_raw_fd()];
        comp.env("CAELUM_WAYLAND_DISPLAY", "cxr")
            .env("CAELUM_WAYLAND_FD", fds[0].to_string())
            .env("CAELUM_READY_FD", fds[1].to_string());
        // SAFETY: fcntl is async-signal-safe; the fds are open until the spawn.
        unsafe {
            comp.pre_exec(move || {
                fds.iter().for_each(|fd| {
                    libc::fcntl(*fd, libc::F_SETFD, 0);
                });
                Ok(())
            });
        }
        let session = Session {
            child: comp.spawn().unwrap(),
            dir,
            display: String::new(),
        };
        (session, BufReader::new(lines))
    }

    /// The compositor's command with a scratch directory of its own.
    fn command(name: &str, config: &str, env: &[(&str, &Path)]) -> (PathBuf, Command) {
        // A short path: the sockets in it must fit sun_path.
        let dir = PathBuf::from(format!("/tmp/cxr-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for sub in ["run", "config", "state", "data", "cache"] {
            std::fs::create_dir(dir.join(sub)).unwrap();
        }
        std::fs::set_permissions(
            dir.join("run"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        std::fs::write(dir.join("caelum.toml"), config).unwrap();
        let log = std::fs::File::create(dir.join("comp.log")).unwrap();
        let mut comp = Command::new(comp());
        comp.args(["--backend", "headless", "--config"])
            .arg(dir.join("caelum.toml"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("RUST_LOG", "info")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        (dir, comp)
    }

    /// Waits up to 30 s until the compositor's log has `text`; the log then.
    pub fn wait_log(&mut self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let log = self.log();
            if log.contains(text) {
                return log;
            }
            self.check(deadline, text);
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("comp.log")).unwrap_or_default()
    }

    /// One step of a wait: fails after `deadline` or if the compositor ended.
    fn check(&mut self, deadline: Instant, missing: &str) {
        if let Ok(Some(status)) = self.child.try_wait() {
            panic!("caelum-comp exited ({status}):\n{}", self.log());
        }
        assert!(Instant::now() < deadline, "{missing}:\n{}", self.log());
        std::thread::sleep(Duration::from_millis(50));
    }

    /// The Wayland socket.
    pub fn socket(&self) -> PathBuf {
        self.dir.join("run/cxr")
    }

    pub fn ipc(&self) -> PathBuf {
        self.dir.join("run/caelum-cxr.sock")
    }

    /// The snapshot a subscriber gets first.
    pub fn snapshot(&self) -> serde_json::Value {
        let mut line = String::new();
        BufReader::new(self.subscribe())
            .read_line(&mut line)
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// A subscriber, as the shell is.
    pub fn subscribe(&self) -> UnixStream {
        let mut s = UnixStream::connect(self.ipc()).unwrap();
        s.write_all(b"{\"request\":\"subscribe\",\"client\":\"tests\",\"version\":1}\n")
            .unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    /// The compositor's X11 windows: (app id, title).
    pub fn x11_windows(&self) -> Vec<(String, String)> {
        let snap = self.snapshot();
        snap["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|w| w["xwayland"] == true)
            .map(|w| {
                (
                    w["app_id"].as_str().unwrap_or("").to_owned(),
                    w["title"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect()
    }

    /// The snapshot: (title, minimized) of each X11 window, and the
    /// active window's title.
    pub fn states(&self) -> (Vec<(String, bool)>, Option<String>) {
        let snap = self.snapshot();
        let wins: Vec<&serde_json::Value> =
            snap["windows"].as_array().into_iter().flatten().collect();
        let title = |w: &serde_json::Value| w["title"].as_str().unwrap_or("").to_owned();
        let active = wins
            .iter()
            .find(|w| w["id"] == snap["active_window"])
            .map(|w| title(w));
        let mut list: Vec<(String, bool)> = wins
            .iter()
            .map(|w| (title(w), w["minimized"] == true))
            .collect();
        list.sort();
        (list, active)
    }

    /// Waits up to 10 s for `done` to hold for [`Session::states`]; those then.
    pub fn wait_states(
        &self,
        done: impl Fn(&(Vec<(String, bool)>, Option<String>)) -> bool,
    ) -> (Vec<(String, bool)>, Option<String>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let s = self.states();
            if done(&s) || Instant::now() > deadline {
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The frame geometry (x, y, width, height) of the window titled `title`.
    pub fn geometry(&self, title: &str) -> (f64, f64, f64, f64) {
        let snap = self.snapshot();
        let w = snap["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|w| w["title"] == title);
        let g = &w.expect("window")["geometry"];
        let n = |k: &str| g[k].as_f64().unwrap();
        (n("x"), n("y"), n("w"), n("h"))
    }

    /// A remote-desktop input session: pointer input as from a device.
    pub fn pointer(&self) -> UnixStream {
        let mut s = UnixStream::connect(self.ipc()).unwrap();
        s.write_all(b"{\"request\":\"remote_desktop\",\"devices\":3}\n")
            .unwrap();
        s
    }

    /// Waits up to 10 s for an X11 window; the windows then.
    pub fn wait_x11_window(&self) -> Vec<(String, String)> {
        self.wait_x11_windows(1)
    }

    /// Waits up to 10 s for `n` X11 windows; the windows then.
    pub fn wait_x11_windows(&self, n: usize) -> Vec<(String, String)> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let wins = self.x11_windows();
            if wins.len() >= n || Instant::now() > deadline {
                return wins;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn connect(&self) -> (RustConnection, Window) {
        let (conn, screen) = x11rb::connect(Some(&self.display)).unwrap();
        let root = conn.setup().roots[screen].root;
        (conn, root)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: signals our own child process.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_scratch(&self.dir);
    }
}

/// Removes this test's own scratch dir (its files, then the dirs).
fn remove_scratch(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// Sends one remote-desktop input event.
pub fn input(s: &mut UnixStream, event: serde_json::Value) {
    let line = serde_json::json!({ "request": "remote_input", "input": event });
    s.write_all(format!("{line}\n").as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(50));
}
