//! `kind = "shader"`: runs `caelum-wallpaper run` beside the shell's own
//! wallpaper (which shows the fallback image or colour underneath) and
//! keeps it fed with what only the shell knows: the pointer over the
//! desktop, the virtual desktop, the lock, the weather and its location.
//!
//! The engine maps its own background surfaces after the shell's, so the
//! compositor draws it above them; when it exits, for whatever reason, the
//! fallback is what shows. A package that faulted the GPU (exit 3) or does
//! not compile (exit 1) is not restarted until the config changes; any
//! other exit restarts it after 1, 2, 4 … 60 s.

use crate::desktop::Desktop;
use crate::wallpaper::client::Note;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wisp::ext::{LoopSource, PollFd};

/// What to run: the `[desktop.wallpaper]` fields the engine takes.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub package: String,
    pub fps: Option<f64>,
    pub scale: Option<f64>,
    pub params: Vec<(String, toml::Value)>,
}

impl Spec {
    pub fn from(w: &caelum_config::Wallpaper) -> Option<Spec> {
        match w {
            caelum_config::Wallpaper::Shader {
                package,
                fps,
                scale,
                params,
                ..
            } => Some(Spec {
                package: package.clone(),
                fps: *fps,
                scale: *scale,
                params: params.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            }),
            _ => None,
        }
    }
}

struct Inner {
    want: Option<Spec>,
    child: Option<Child>,
    stream: Option<UnixStream>,
    inbox: Vec<u8>,
    outbox: Vec<u8>,
    /// The spec that last stopped for good (fault or compile error).
    stopped: Option<Spec>,
    failures: u32,
    started: Option<Instant>,
    next_start: Option<Instant>,
    /// What the engine was last told, re-sent after a restart.
    desktop: Option<Value>,
    locked: Option<bool>,
    /// The compositor's `background_visible` per output.
    background: Option<Value>,
    weather: Option<Value>,
    location: Option<Value>,
    pointer: Option<Value>,
    /// From the weather thread.
    mailbox: Mailbox,
    notes: Box<dyn Fn(Note)>,
}

/// The latest weather and location from the weather thread.
type Mailbox = Arc<Mutex<Option<(Value, Option<Value>)>>>;

/// The shell's handle on the engine.
#[derive(Clone)]
pub struct Engine(Rc<RefCell<Inner>>);

impl Engine {
    /// Starts supervising on the current thread's wisp loop.
    pub fn new(config: &caelum_config::Config, notes: impl Fn(Note) + 'static) -> Engine {
        let mailbox: Mailbox = Arc::default();
        let m = mailbox.clone();
        crate::weather::subscribe(
            &crate::weather::Options::from_config(config),
            Box::new(move |u| {
                let w = &u.0;
                let Some(f) = &w.forecast else { return };
                let c = &f.current;
                let weather = json!({
                    "code": c.code, "temperature": c.temperature, "wind_kmh": c.wind_kmh,
                    "wind_dir": c.wind_dir, "precip_mm": c.precip_mm, "humidity": c.humidity,
                    "visibility_km": c.visibility_km,
                });
                let loc = w
                    .location
                    .is_set()
                    .then(|| json!({ "latitude": w.location.latitude, "longitude": w.location.longitude }));
                *m.lock().unwrap_or_else(|e| e.into_inner()) = Some((weather, loc));
            }),
        );
        let e = Engine(Rc::new(RefCell::new(Inner {
            want: None,
            child: None,
            stream: None,
            inbox: Vec::new(),
            outbox: Vec::new(),
            stopped: None,
            failures: 0,
            started: None,
            next_start: None,
            desktop: None,
            locked: None,
            background: None,
            weather: None,
            location: None,
            pointer: None,
            mailbox,
            notes: Box::new(notes),
        })));
        wisp::ext::add_loop_source(Source(e.clone()));
        e
    }

    /// Run `spec` (`None`: stop the engine).
    pub fn set(&self, spec: Option<Spec>) {
        let mut i = self.0.borrow_mut();
        if i.want == spec {
            return;
        }
        let same_package = i.want.as_ref().map(|s| &s.package) == spec.as_ref().map(|s| &s.package);
        i.want = spec.clone();
        i.stopped = None;
        i.failures = 0;
        match (&spec, i.stream.is_some() && same_package) {
            // Same package, new settings: the engine reloads in place.
            (Some(s), true) => {
                let params: serde_json::Map<String, Value> = s
                    .params
                    .iter()
                    .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|v| (k.clone(), v)))
                    .collect();
                let msg = json!({ "config": { "package": s.package, "fps": s.fps, "scale": s.scale, "params": params } });
                i.send(&msg);
            }
            _ => {
                i.stop();
                i.next_start = spec.map(|_| Instant::now());
            }
        }
    }

    pub fn sync(&self, d: &Desktop) {
        let mut i = self.0.borrow_mut();
        let index = d
            .desktops
            .iter()
            .position(|x| x.index == d.current_desktop)
            .unwrap_or(0);
        let desk = json!({ "index": index, "count": d.desktops.len().max(1), "active": d.desktop_active() });
        if i.desktop.as_ref() != Some(&desk) {
            i.send(&json!({ "desktop": desk }));
            i.desktop = Some(desk);
        }
        if i.locked != Some(d.locked) {
            i.send(&json!({ "locked": d.locked }));
            i.locked = Some(d.locked);
        }
        // Covered outputs: the engine draws nothing there.
        let background = json!(d.background);
        if i.background.as_ref() != Some(&background) {
            i.send(&json!({ "background": background }));
            i.background = Some(background);
        }
    }

    /// The pointer over the desktop of `output`, `x` and `y` in 0..1 from
    /// the top left. Sent once per loop turn, the latest only.
    pub fn pointer(&self, output: &str, x: f64, y: f64, pressed: bool) {
        self.0.borrow_mut().pointer =
            Some(json!({ "output": output, "x": x, "y": y, "over": true, "pressed": pressed }));
    }

    pub fn running(&self) -> bool {
        self.0.borrow().stream.is_some()
    }
}

/// `caelum-wallpaper` beside the shell's own binary, else on `PATH`.
fn binary() -> PathBuf {
    if let Some(p) = std::env::var_os("CAELUM_WALLPAPER_BIN") {
        return p.into();
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("caelum-wallpaper")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("caelum-wallpaper"))
}

impl Inner {
    fn send(&mut self, v: &Value) {
        if self.stream.is_none() {
            return;
        }
        self.outbox.extend_from_slice(v.to_string().as_bytes());
        self.outbox.push(b'\n');
    }

    fn stop(&mut self) {
        self.stream = None;
        self.inbox.clear();
        self.outbox.clear();
        if let Some(mut c) = self.child.take() {
            // SAFETY: signalling our own child.
            unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
            reap_later(c.id(), &mut c);
        }
    }

    fn spawn(&mut self) {
        let Some(spec) = self.want.clone() else {
            return;
        };
        let mut fds = [0; 2];
        // SAFETY: socketpair into a two-int array.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } != 0
        {
            eprintln!("caelum-shell: wallpaper engine: socketpair failed");
            return;
        }
        // SAFETY: fresh fds we own.
        let (ours, theirs) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let child_fd = theirs.as_raw_fd();
        let mut cmd = Command::new(binary());
        cmd.arg("run")
            .arg(&spec.package)
            .arg("--control-fd")
            .arg(child_fd.to_string());
        if let Some(f) = spec.fps {
            cmd.arg("--fps").arg(f.to_string());
        }
        if let Some(s) = spec.scale {
            cmd.arg("--scale").arg(s.to_string());
        }
        for (k, v) in &spec.params {
            cmd.arg("--param").arg(format!("{k}={v}"));
        }
        // SAFETY: async-signal-safe calls only: the child keeps its end
        // across exec.
        unsafe {
            cmd.pre_exec(move || {
                libc::fcntl(child_fd, libc::F_SETFD, 0);
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(c) => {
                drop(theirs);
                let s = UnixStream::from(ours);
                let _ = s.set_nonblocking(true);
                self.child = Some(c);
                self.stream = Some(s);
                self.started = Some(Instant::now());
                // What it needs to know from the start.
                let state: Vec<Value> = [
                    self.desktop.clone().map(|d| json!({ "desktop": d })),
                    self.locked.map(|l| json!({ "locked": l })),
                    self.background.clone().map(|b| json!({ "background": b })),
                    self.weather.clone().map(|w| json!({ "weather": w })),
                    self.location.clone().map(|l| json!({ "location": l })),
                ]
                .into_iter()
                .flatten()
                .collect();
                for v in state {
                    self.send(&v);
                }
            }
            Err(e) => {
                eprintln!("caelum-shell: wallpaper engine {}: {e}", binary().display());
                self.retry_later();
            }
        }
    }

    fn retry_later(&mut self) {
        self.failures += 1;
        let secs = (1u64 << self.failures.min(6).saturating_sub(1)).min(60);
        self.next_start = Some(Instant::now() + Duration::from_secs(secs));
    }

    /// The engine closed its end: it exited.
    fn exited(&mut self) {
        self.stream = None;
        let code = self
            .child
            .take()
            .and_then(|mut c| c.wait().ok())
            .and_then(|s| s.code());
        if self
            .started
            .is_some_and(|t| t.elapsed() > Duration::from_secs(60))
        {
            self.failures = 0;
        }
        match code {
            Some(1) | Some(3) => {
                eprintln!(
                    "caelum-shell: wallpaper engine stopped (exit {code:?}); the fallback stays until the config changes"
                );
                self.stopped = self.want.clone();
                self.next_start = None;
            }
            _ => {
                eprintln!("caelum-shell: wallpaper engine exited ({code:?}); restarting");
                self.retry_later();
            }
        }
    }

    fn line(&mut self, v: &Value) {
        match v.get("status").and_then(|s| s.as_str()) {
            Some("running") => (self.notes)(Note::Banner(None)),
            Some("error") | Some("fault") => {
                let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                eprintln!("caelum-shell: wallpaper: {msg}");
                (self.notes)(Note::Banner(Some(format!(
                    "Wallpaper: {}",
                    msg.lines().next().unwrap_or("")
                ))));
            }
            _ => {}
        }
    }
}

/// Reaps a stopped engine without blocking the shell: SIGKILL after 2 s.
fn reap_later(pid: u32, c: &mut Child) {
    if let Ok(Some(_)) = c.try_wait() {
        return;
    }
    let pid = pid as i32;
    std::thread::spawn(move || {
        for _ in 0..40 {
            let mut st = 0;
            // SAFETY: waiting on our own child.
            if unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) } != 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // SAFETY: as above.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    });
}

struct Source(Engine);

impl LoopSource for Source {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        let mut i = self.0.0.borrow_mut();
        let news = i.mailbox.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((w, loc)) = news {
            if i.weather.as_ref() != Some(&w) {
                i.send(&json!({ "weather": w }));
                i.weather = Some(w);
            }
            if loc.is_some() && i.location != loc {
                i.send(&json!({ "location": loc }));
                i.location = loc;
            }
        }
        if let Some(p) = i.pointer.take() {
            i.send(&json!({ "pointer": p }));
        }
        if i.stream.is_none()
            && i.want.is_some()
            && i.stopped.is_none()
            && i.next_start.is_some_and(|t| Instant::now() >= t)
        {
            i.next_start = None;
            i.spawn();
        }
        if !i.outbox.is_empty() {
            let Inner { stream, outbox, .. } = &mut *i;
            if let Some(s) = stream {
                match s.write(outbox) {
                    Ok(n) => {
                        outbox.drain(..n);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => outbox.clear(),
                }
            }
        }
        if let Some(s) = &i.stream {
            let out = if i.outbox.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
            fds.push(PollFd {
                fd: s.as_raw_fd(),
                events: libc::POLLIN | out,
                revents: 0,
            });
        }
        i.next_start
            .filter(|_| i.stream.is_none() && i.stopped.is_none())
            .map(|t| t.saturating_duration_since(Instant::now()))
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        let mut i = self.0.0.borrow_mut();
        let Some(fd) = fds.first() else { return };
        if fd.revents == 0 {
            return;
        }
        let mut gone = fd.revents & (libc::POLLHUP | libc::POLLERR) != 0;
        if let Some(s) = &mut i.stream {
            let mut buf = [0u8; 4096];
            let mut got = Vec::new();
            loop {
                match s.read(&mut buf) {
                    Ok(0) => {
                        gone = true;
                        break;
                    }
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        gone = true;
                        break;
                    }
                }
            }
            i.inbox.extend_from_slice(&got);
        }
        while let Some(nl) = i.inbox.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = i.inbox.drain(..=nl).collect();
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                i.line(&v);
            }
        }
        if gone {
            i.exited();
        }
    }
}
