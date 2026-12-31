//! systemd readiness: `READY=1` to `$NOTIFY_SOCKET` once the bus names the
//! shell claims have settled and the first panel has been drawn, so what
//! starts after `caelum-session.target` (autostart) finds the notification
//! server and the tray watcher already there.
//!
//! The protocol is one datagram (sd_notify(3)); no libsystemd. A name that
//! cannot be had (no bus, another owner, not a Caelum session) settles too:
//! readiness never waits on a missing bus. Should anything still be pending
//! after [`FALLBACK`], readiness is sent anyway, ahead of the unit's
//! `TimeoutStartSec`, so a slow output never fails the session.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use wisp::prelude::*;
use wisp::ui::{Constraints, LayoutCx, PaintCx, Widget};

/// Readiness is sent after this even if something is still pending
/// (`TimeoutStartSec` in `caelum-shell.service` is 30 s).
pub const FALLBACK: Duration = Duration::from_secs(15);

/// What readiness waits for.
#[derive(Debug, Default)]
pub struct State {
    /// Bus names whose claim has not settled yet.
    pub names: Vec<&'static str>,
    /// Whether a panel must be drawn first (the config has panels).
    pub want_panel: bool,
    pub painted: bool,
    /// Every claim has been registered (the shell's `init` is done).
    pub armed: bool,
    pub sent: bool,
}

impl State {
    /// Whether readiness should go out now; marks it sent.
    pub fn take_ready(&mut self) -> bool {
        let ready =
            self.armed && !self.sent && self.names.is_empty() && (!self.want_panel || self.painted);
        self.sent |= ready;
        ready
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    names: Vec::new(),
    want_panel: false,
    painted: false,
    armed: false,
    sent: false,
});
static SOCKET: OnceLock<Option<OsString>> = OnceLock::new();
static PAINTED: AtomicBool = AtomicBool::new(false);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes `NOTIFY_SOCKET` out of the environment for [`notify`], so the
/// processes the shell starts do not inherit it.
///
/// # Safety
/// No other thread may exist yet (it changes the environment).
pub unsafe fn take_env() {
    let socket = std::env::var_os("NOTIFY_SOCKET");
    // SAFETY: the caller guarantees a single thread.
    unsafe { std::env::remove_var("NOTIFY_SOCKET") };
    let _ = SOCKET.set(socket);
}

/// A bus name the shell is claiming: readiness waits until the gate is
/// dropped, which the claim does when it has settled either way (and
/// which an early return or a cancelled task does as well).
pub struct Gate(&'static str);

pub fn gate(name: &'static str) -> Gate {
    state().names.push(name);
    Gate(name)
}

impl Drop for Gate {
    fn drop(&mut self) {
        let mut s = state();
        if let Some(i) = s.names.iter().position(|n| *n == self.0) {
            s.names.remove(i);
        }
        settle(s);
    }
}

/// Every gate is registered: from here, readiness goes out as soon as the
/// gates are dropped and (if `want_panel`) a panel has been drawn.
pub fn arm(want_panel: bool) {
    let mut s = state();
    s.armed = true;
    s.want_panel = want_panel;
    let waiting = !s.sent;
    settle(s);
    if waiting && !state().sent && matches!(SOCKET.get(), Some(Some(_))) {
        crate::thread::Builder::new()
            .name("caelum-ready".into())
            .spawn(|| {
                crate::thread::sleep(FALLBACK);
                let mut s = state();
                if !s.sent {
                    s.sent = true;
                    eprintln!(
                        "caelum-shell: ready after {FALLBACK:?} still waiting for {:?}{}",
                        s.names,
                        if s.want_panel && !s.painted {
                            " and a panel"
                        } else {
                            ""
                        }
                    );
                    drop(s);
                    send_ready();
                }
            })
            .ok();
    }
}

fn settle(mut s: MutexGuard<'static, State>) {
    if s.take_ready() {
        drop(s);
        send_ready();
    }
}

fn send_ready() {
    if let Some(Some(addr)) = SOCKET.get()
        && let Err(e) = notify(addr, "READY=1")
    {
        eprintln!("caelum-shell: sd_notify to {}: {e}", addr.to_string_lossy());
    }
}

/// Sends one sd_notify message to `addr`: a socket path, or an abstract
/// socket name written with a leading `@`.
pub fn notify(addr: &OsString, msg: &str) -> std::io::Result<()> {
    let sock = UnixDatagram::unbound()?;
    match addr.as_bytes().strip_prefix(b"@") {
        Some(name) => {
            use std::os::linux::net::SocketAddrExt;
            let a = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sock.send_to_addr(msg.as_bytes(), &a)?;
        }
        None => {
            sock.send_to(msg.as_bytes(), Path::new(addr))?;
        }
    }
    Ok(())
}

/// Wraps a panel: its first paint (wisp paints a surface only once the
/// compositor has configured it) is the panel condition of readiness.
pub struct FirstPaint<M> {
    child: [Element<M>; 1],
}

impl<M: 'static> FirstPaint<M> {
    pub fn wrap(child: Element<M>) -> Element<M> {
        let (w, h) = (child.width, child.height);
        Element::new(FirstPaint { child: [child] })
            .width(w)
            .height(h)
    }
}

impl<M> Widget<M> for FirstPaint<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn paint(&self, _cx: &mut PaintCx, _size: Size) {
        if !PAINTED.swap(true, Ordering::Relaxed) {
            let mut s = state();
            s.painted = true;
            settle(s);
        }
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_waits_for_names_and_the_panel_and_goes_once() {
        let mut s = State {
            names: vec!["org.freedesktop.Notifications"],
            want_panel: true,
            ..State::default()
        };
        assert!(!s.take_ready(), "not armed");
        s.armed = true;
        s.painted = true;
        assert!(!s.take_ready(), "a name is pending");
        s.names.clear();
        assert!(s.take_ready());
        assert!(!s.take_ready(), "only once");
        // No names, no panels: ready as soon as it is armed.
        let mut s = State {
            armed: true,
            ..State::default()
        };
        assert!(s.take_ready());
    }

    #[test]
    fn notify_reaches_path_and_abstract_sockets() {
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(format!(
            ".cache/caelum-tray-test/notify-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = dir.join(format!("notify-{nanos}"));
        let rx = UnixDatagram::bind(&path).unwrap();
        notify(&path.clone().into_os_string(), "READY=1").unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");

        use std::os::linux::net::SocketAddrExt;
        let name = format!("caelum-test-notify-{}", std::process::id());
        let a = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let rx = UnixDatagram::bind_addr(&a).unwrap();
        notify(&OsString::from(format!("@{name}")), "READY=1").unwrap();
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }
}
