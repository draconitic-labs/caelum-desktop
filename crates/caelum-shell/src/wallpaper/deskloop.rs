//! Talking to Deskloop's controller without changing it (D6, D7).
//!
//! It publishes `$XDG_RUNTIME_DIR/deskloop/status.json` (written to a
//! temporary file and renamed into place) and serves
//! `local.deskloop.Controller` on the session bus. Plasma's side learns
//! focus from a KWin script that calls `DesktopFocused(b)`; Caelum calls
//! the same method from its own IPC model.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const SERVICE: &str = "local.deskloop.Controller";
const PATH: &str = "/Controller";
const STATUS: &str = "status.json";

/// One output's renderer, as `status.json` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub frame: PathBuf,
    /// The renderer process, to notice one that died without a new status.
    pub pid: Option<i32>,
    /// The renderer's frame socket (Deskloop's opt-in transport: dmabuf
    /// frames, visibility, a notice per frame), when it has one.
    pub socket: Option<PathBuf>,
}

/// What Caelum uses of `status.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// Per output name (Qt's screen name, the Wayland output name).
    pub frames: HashMap<String, Output>,
    /// The renderer's fps setting.
    pub fps: u32,
    /// Deskloop's own hold: `!desktop_focused || locked` as it last heard.
    pub auto_paused: bool,
    /// `starting`, `loading`, `playing`, `paused` or `error`.
    pub phase: String,
    pub message: String,
}

impl Status {
    pub fn parse(text: &str) -> Option<Status> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let frames = v
            .get("outputs")
            .and_then(|o| o.as_object())
            .map(|o| {
                o.iter()
                    .filter_map(|(name, out)| {
                        let frame = PathBuf::from(out.get("frame_path")?.as_str()?);
                        let pid = out
                            .get("pid")
                            .and_then(|p| p.as_i64())
                            .and_then(|p| i32::try_from(p).ok())
                            .filter(|&p| p > 0);
                        let socket = out
                            .get("socket")
                            .and_then(|s| s.as_str())
                            .map(PathBuf::from);
                        Some((name.clone(), Output { frame, pid, socket }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        Some(Status {
            frames,
            fps: v
                .pointer("/settings/fps")
                .and_then(|f| f.as_u64())
                .map_or(60, |f| f.clamp(1, 1000) as u32),
            auto_paused: v
                .get("auto_paused")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            phase: s("phase"),
            message: s("message"),
        })
    }

    /// The mailbox for `output`: its own, or the only one there is when
    /// names do not match (as the Plasma plugin falls back to the first).
    pub fn frame_for(&self, output: Option<&str>) -> Option<&Output> {
        output.and_then(|o| self.frames.get(o)).or_else(|| {
            if self.frames.len() == 1 {
                self.frames.values().next()
            } else {
                None
            }
        })
    }

    /// The message the Plasma plugin shows over the wallpaper, if any.
    pub fn banner(&self) -> Option<&str> {
        matches!(self.phase.as_str(), "error" | "loading" | "starting")
            .then_some(self.message.as_str())
            .filter(|m| !m.is_empty())
    }
}

/// `$XDG_RUNTIME_DIR/deskloop`.
pub fn dir() -> PathBuf {
    caelum_config::paths::runtime_dir().join("deskloop")
}

/// Reads the status file, if there is one.
pub fn read_status(dir: &Path) -> Option<Status> {
    Status::parse(&std::fs::read_to_string(dir.join(STATUS)).ok()?)
}

/// Whether process `pid` still exists.
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence and permission.
    unsafe { libc::kill(pid, 0) == 0 || *libc::__errno_location() == libc::EPERM }
}

/// An inotify watch on Deskloop's runtime directory, armed only while the
/// wallpaper plays (Deskloop rewrites its status every 2 s, so a permanent
/// watch would wake the shell every 2 s). When the directory does not exist
/// yet, it watches the runtime directory for it to appear.
pub struct Watch {
    fd: OwnedFd,
    wd: Option<i32>,
    on_parent: bool,
}

impl Watch {
    pub fn new() -> io::Result<Watch> {
        // SAFETY: plain syscall; the result is checked.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor we own.
        Ok(Watch {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            wd: None,
            on_parent: false,
        })
    }

    pub fn fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    pub fn armed(&self) -> bool {
        self.wd.is_some()
    }

    /// Starts watching `dir` (or its parent until it exists).
    pub fn arm(&mut self, dir: &Path) {
        if self.wd.is_some() {
            return;
        }
        let (path, mask, parent) = if dir.is_dir() {
            (
                dir,
                libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_DELETE,
                false,
            )
        } else {
            (
                dir.parent().unwrap_or(dir),
                libc::IN_CREATE | libc::IN_MOVED_TO,
                true,
            )
        };
        let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: valid descriptor and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) };
        if wd >= 0 {
            self.wd = Some(wd);
            self.on_parent = parent;
        }
    }

    pub fn disarm(&mut self) {
        if let Some(wd) = self.wd.take() {
            // SAFETY: a watch descriptor this instance added.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        }
    }

    /// Drains the queued events. Returns true if the status may have
    /// changed (it was replaced, or Deskloop's directory appeared, in which
    /// case the watch moves onto that directory).
    pub fn drain(&mut self, dir: &Path) -> bool {
        let mut buf = [0u8; 4096];
        let mut relevant = false;
        loop {
            // SAFETY: reading into a local buffer of the given length.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            let header = std::mem::size_of::<libc::inotify_event>();
            while off + header <= n as usize {
                // SAFETY: the kernel wrote whole events; read unaligned.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast()) };
                let name_bytes = &buf[off + header..off + header + ev.len as usize];
                let name = name_bytes.split(|&b| b == 0).next().unwrap_or_default();
                let want: &[u8] = if self.on_parent {
                    b"deskloop"
                } else {
                    STATUS.as_bytes()
                };
                relevant |= name == want;
                off += header + ev.len as usize;
            }
        }
        if relevant && self.on_parent {
            self.disarm();
            self.arm(dir);
        }
        relevant
    }
}

/// What a renderer says first on its frame socket (Deskloop's
/// `src/FrameSocket.hpp`).
#[derive(Debug)]
pub struct Hello {
    pub width: u32,
    pub height: u32,
    /// The three slots as dmabufs, when the renderer could export them.
    pub dmabuf: Option<Slots>,
}

/// The renderer's slots exported as dmabufs: one layout for all three.
#[derive(Debug)]
pub struct Slots {
    pub fourcc: u32,
    pub modifier: u64,
    /// `st_rdev` of the render node the renderer draws with (0: unknown).
    pub device: u64,
    /// Per slot, per plane: offset and stride.
    pub planes: [Vec<(u32, u32)>; 3],
    /// Per slot, per plane, in that order.
    pub fds: Vec<OwnedFd>,
}

const HELLO_MAGIC: u32 = 0x3153_4c44; // "DLS1"
/// A frame published in the mailbox's pixels.
const NOTICE_PIXELS: u32 = 0x46; // 'F'
/// A frame published in the slot's dmabuf.
const NOTICE_GPU: u32 = 0x47; // 'G'

impl Hello {
    /// Parses a hello and takes its descriptors; `None` (and the descriptors
    /// closed) unless both agree.
    pub fn parse(bytes: &[u8], mut fds: Vec<OwnedFd>) -> Option<Hello> {
        let u32_at = |o: usize| {
            bytes
                .get(o..o + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let u64_at = |o: usize| {
            bytes
                .get(o..o + 8)
                .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        };
        if u32_at(0)? != HELLO_MAGIC || u32_at(4)? != 1 {
            return None;
        }
        let (width, height, fourcc, planes) = (u32_at(8)?, u32_at(12)?, u32_at(16)?, u32_at(20)?);
        if width == 0 || height == 0 || width > 8192 || height > 8192 || planes > 4 {
            return None;
        }
        let (modifier, device) = (u64_at(24)?, u64_at(32)?);
        let n = planes as usize;
        if fourcc == 0 || n == 0 {
            return (fds.is_empty() && bytes.len() == 40).then_some(Hello {
                width,
                height,
                dmabuf: None,
            });
        }
        if bytes.len() != 40 + 3 * n * 8 || fds.len() != 3 * n {
            return None;
        }
        let mut slot_planes: [Vec<(u32, u32)>; 3] = Default::default();
        for (i, p) in slot_planes.iter_mut().enumerate() {
            for k in 0..n {
                let o = 40 + (i * n + k) * 8;
                p.push((u32_at(o)?, u32_at(o + 4)?));
            }
        }
        Some(Hello {
            width,
            height,
            dmabuf: Some(Slots {
                fourcc,
                modifier,
                device,
                planes: slot_planes,
                fds: std::mem::take(&mut fds),
            }),
        })
    }
}

/// The consumer's end of a renderer's frame socket.
pub struct FeedSocket {
    fd: OwnedFd,
    greeted: bool,
}

/// What reading the socket found.
#[derive(Debug, Default)]
pub struct Read {
    /// The renderer's hello, the first time.
    pub hello: Option<Hello>,
    /// The newest frame published since the last read: slot, number, and
    /// whether it is in the dmabufs (else in the mailbox's pixels).
    pub newest: Option<(usize, u64, bool)>,
    /// The renderer went away (or spoke something else).
    pub closed: bool,
}

impl FeedSocket {
    /// Connects without waiting; the hello comes with the first [`read`].
    ///
    /// [`read`]: FeedSocket::read
    pub fn connect(path: &Path) -> io::Result<FeedSocket> {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: plain socket syscalls on a descriptor we own; `addr` is
        // a zeroed sockaddr_un filled within its bounds.
        unsafe {
            let fd = libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            if bytes.len() >= addr.sun_path.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "socket path too long",
                ));
            }
            for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
                *d = *s as libc::c_char;
            }
            let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            if libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(FeedSocket { fd, greeted: false })
        }
    }

    pub fn fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    /// The hello has come: commands reach a renderer that listens.
    pub fn greeted(&self) -> bool {
        self.greeted
    }

    /// Sends one command byte: `D` dmabufs, `M` mailbox, `H` hidden, `S`
    /// shown. False if the renderer is gone.
    pub fn send(&self, command: u8) -> bool {
        // SAFETY: one byte from a local, on our descriptor.
        let n = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                (&raw const command).cast(),
                1,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        n == 1 || io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    }

    /// Reads the hello (once) and every queued notice.
    pub fn read(&mut self) -> Read {
        let mut out = Read::default();
        if !self.greeted {
            match recv_with_fds(self.fd.as_raw_fd()) {
                Ok((bytes, _)) if bytes.is_empty() => {
                    out.closed = true;
                    return out;
                }
                Ok((bytes, fds)) => match Hello::parse(&bytes, fds) {
                    Some(h) => {
                        self.greeted = true;
                        out.hello = Some(h);
                    }
                    None => {
                        out.closed = true;
                        return out;
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return out,
                Err(_) => {
                    out.closed = true;
                    return out;
                }
            }
        }
        let mut buf = [0u8; 16];
        loop {
            // SAFETY: reading into a local buffer of its length.
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n == 16 {
                let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                let slot = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
                let frame = u64::from_le_bytes(buf[8..16].try_into().unwrap());
                if (tag == NOTICE_PIXELS || tag == NOTICE_GPU) && slot < 3 {
                    out.newest = Some((slot, frame, tag == NOTICE_GPU));
                }
                continue;
            }
            let err = io::Error::last_os_error().kind();
            if n < 0 && err == io::ErrorKind::Interrupted {
                continue;
            }
            // 0: the renderer closed it; another size: not Deskloop.
            out.closed = !(n < 0 && err == io::ErrorKind::WouldBlock);
            return out;
        }
    }
}

/// One message and the descriptors that came with it.
fn recv_with_fds(fd: i32) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut buf = vec![0u8; 512];
    // Room for 12 descriptors (three slots of up to four planes).
    let mut control = [0u8; 128];
    // SAFETY: `msg` points at live local buffers of the given lengths; the
    // control messages are walked with the CMSG macros within `controllen`,
    // and every descriptor the kernel gave us is wrapped exactly once.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len();
        let n = libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fds = Vec::new();
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c).cast::<i32>();
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                for k in 0..count {
                    fds.push(OwnedFd::from_raw_fd(data.add(k).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        if msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hello truncated",
            ));
        }
        buf.truncate(n as usize);
        Ok((buf, fds))
    }
}

/// Calls on Deskloop's controller over a private session-bus connection
/// (wisp's small D-Bus client). A stand-in for the shell's shared bus
/// (`bus.rs`, the tray agent's); switching is this one type.
#[derive(Default)]
pub struct Controller {
    bus: Option<wisp::dbus::Connection>,
}

impl Controller {
    fn call(&mut self, member: &str, body: Vec<wisp::dbus::Value>) {
        use wisp::dbus::{Connection, Message};
        if self.bus.is_none() {
            self.bus = Connection::session().ok();
        }
        let Some(bus) = self.bus.as_mut() else { return };
        // Replies are not needed; drain them so they never pile up.
        let drained = bus.read_available();
        let sent =
            drained.and_then(|_| bus.send(&Message::call(SERVICE, PATH, SERVICE, member, body)));
        if sent.is_err() {
            self.bus = None;
        }
    }

    /// `DesktopFocused(b)`: whether any of the wallpaper is on screen. The
    /// name on the bus is older than that meaning.
    pub fn desktop_focused(&mut self, active: bool) {
        self.call("DesktopFocused", vec![wisp::dbus::Value::Bool(active)]);
    }

    pub fn screen_locked(&mut self, locked: bool) {
        self.call("ScreenLocked", vec![wisp::dbus::Value::Bool(locked)]);
    }

    /// `Pointer(screen, x, y, click)` with `x`, `y` in 0..1 of the output.
    pub fn pointer(&mut self, screen: &str, x: f64, y: f64, click: bool) {
        use wisp::dbus::Value;
        self.call(
            "Pointer",
            vec![
                Value::str(screen),
                Value::F64(x),
                Value::F64(y),
                Value::Bool(click),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = r#"{
      "phase": "playing", "message": "", "selection": "1423338576", "pending": "",
      "title": "Bloodborne Great One",
      "settings": {"fps": 60, "mute": true, "volume": 11, "fillMode": 2},
      "paused": false, "warning": "", "auto_paused": true,
      "outputs": {"DP-3": {"frame_path": "/run/user/1000/deskloop/ebeac7a0.rgba", "fps": 0.0,
                           "frames": 12805, "pid": 4520, "log": "/x.log"}}
    }"#;

    #[test]
    fn parses_the_live_status_shape() {
        let s = Status::parse(LIVE).unwrap();
        assert_eq!(s.fps, 60);
        assert!(s.auto_paused);
        let out = s.frame_for(Some("DP-3")).unwrap();
        assert_eq!(
            (out.frame.as_path(), out.pid),
            (
                Path::new("/run/user/1000/deskloop/ebeac7a0.rgba"),
                Some(4520)
            )
        );
        assert_eq!(
            s.frame_for(Some("HDMI-1")),
            s.frame_for(Some("DP-3")),
            "one mailbox: used for any output"
        );
        assert_eq!(s.frame_for(None), s.frame_for(Some("DP-3")));
        assert_eq!(s.banner(), None);
        let s =
            Status::parse(r#"{"phase":"error","message":"Renderer failed","outputs":{}}"#).unwrap();
        assert_eq!(s.banner(), Some("Renderer failed"));
        assert_eq!(s.frame_for(Some("DP-3")), None);
        assert!(Status::parse("not json").is_none());
        assert!(alive(std::process::id() as i32));
    }

    #[test]
    fn reads_the_frame_socket_from_the_status() {
        let s = Status::parse(
            r#"{"phase":"playing","outputs":{"DP-3":{"frame_path":"/r/a.rgba","pid":7,"socket":"/r/a.sock"}}}"#,
        )
        .unwrap();
        let out = s.frame_for(Some("DP-3")).unwrap();
        assert_eq!(out.socket.as_deref(), Some(Path::new("/r/a.sock")));
        let s = Status::parse(LIVE).unwrap();
        assert_eq!(
            s.frame_for(Some("DP-3")).unwrap().socket,
            None,
            "a renderer without one"
        );
    }

    /// A hello as `FrameSocket::hello` writes it.
    fn hello_bytes(fourcc: u32, planes: u32, modifier: u64, device: u64) -> Vec<u8> {
        let mut m = Vec::new();
        for v in [HELLO_MAGIC, 1, 1920, 1080, fourcc, planes] {
            m.extend_from_slice(&v.to_le_bytes());
        }
        m.extend_from_slice(&modifier.to_le_bytes());
        m.extend_from_slice(&device.to_le_bytes());
        for slot in 0..3u32 {
            for p in 0..planes {
                m.extend_from_slice(&(p * 4096).to_le_bytes());
                m.extend_from_slice(&(7680 + slot).to_le_bytes());
            }
        }
        m
    }

    fn fds(n: usize) -> Vec<OwnedFd> {
        (0..n)
            .map(|_| std::fs::File::open("/dev/null").unwrap().into())
            .collect()
    }

    #[test]
    fn parses_hellos_and_refuses_disagreements() {
        let h = Hello::parse(&hello_bytes(0, 0, 0, 0), Vec::new()).unwrap();
        assert_eq!((h.width, h.height), (1920, 1080));
        assert!(h.dmabuf.is_none(), "no dmabufs: the mailbox only");
        let h = Hello::parse(
            &hello_bytes(0x3432_4241, 1, 0x0300_0000_0060_6015, 0xe282),
            fds(3),
        )
        .unwrap();
        let d = h.dmabuf.unwrap();
        assert_eq!(
            (d.fourcc, d.modifier, d.device, d.fds.len()),
            (0x3432_4241, 0x0300_0000_0060_6015, 0xe282, 3)
        );
        assert_eq!(d.planes[2], vec![(0, 7682)]);
        assert!(
            Hello::parse(&hello_bytes(0x3432_4241, 1, 0, 0), fds(2)).is_none(),
            "descriptors missing"
        );
        assert!(
            Hello::parse(&hello_bytes(0, 0, 0, 0), fds(1)).is_none(),
            "descriptors without dmabufs"
        );
        let mut bad = hello_bytes(0, 0, 0, 0);
        bad[0] ^= 1;
        assert!(Hello::parse(&bad, Vec::new()).is_none(), "not the magic");
        assert!(
            Hello::parse(&hello_bytes(0, 0, 0, 0)[..39], Vec::new()).is_none(),
            "short"
        );
    }

    /// The renderer's end, as `FrameSocket` behaves: listen, send the hello
    /// with descriptors, then notices.
    #[test]
    fn the_feed_socket_reads_a_hello_notices_and_the_end() {
        let root = crate::wallpaper::mailbox::tests::scratch("socket");
        let path = root.join("r.sock");
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: socket syscalls on descriptors owned by this test; every
        // buffer passed is live and of the length given.
        unsafe {
            let listener =
                libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
                *d = *s as libc::c_char;
            }
            let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            assert_eq!(libc::bind(listener, (&raw const addr).cast(), len), 0);
            assert_eq!(libc::listen(listener, 2), 0);
            let mut feed = FeedSocket::connect(&path).unwrap();
            let peer = libc::accept(listener, std::ptr::null_mut(), std::ptr::null_mut());
            assert!(peer >= 0);
            let r = feed.read();
            assert!(r.hello.is_none() && !r.closed, "nothing yet: no waiting");
            // The hello, with three descriptors.
            let hello = hello_bytes(0x3432_4241, 1, 0, 0xe282);
            let sent: Vec<OwnedFd> = fds(3);
            let raw: Vec<i32> = sent.iter().map(|f| f.as_raw_fd()).collect();
            let mut control = [0u8; 64];
            let mut iov = libc::iovec {
                iov_base: hello.as_ptr() as *mut _,
                iov_len: hello.len(),
            };
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(12) as usize;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(12) as usize;
            std::ptr::copy_nonoverlapping(raw.as_ptr(), libc::CMSG_DATA(c).cast::<i32>(), 3);
            assert_eq!(libc::sendmsg(peer, &msg, 0), hello.len() as isize);
            let notice = |tag: u32, slot: u32, frame: u64| {
                let mut m = Vec::new();
                m.extend_from_slice(&tag.to_le_bytes());
                m.extend_from_slice(&slot.to_le_bytes());
                m.extend_from_slice(&frame.to_le_bytes());
                assert_eq!(libc::send(peer, m.as_ptr().cast(), 16, 0), 16);
            };
            notice(NOTICE_PIXELS, 0, 1);
            notice(NOTICE_GPU, 2, 2);
            let r = feed.read();
            let h = r.hello.expect("the hello");
            assert_eq!(h.dmabuf.unwrap().fds.len(), 3);
            assert!(feed.greeted());
            assert_eq!(
                r.newest,
                Some((2, 2, true)),
                "only the newest notice counts"
            );
            assert!(!r.closed);
            assert!(feed.send(b'H'));
            let mut got = 0u8;
            assert_eq!(libc::recv(peer, (&raw mut got).cast(), 1, 0), 1);
            assert_eq!(got, b'H');
            libc::close(peer);
            let r = feed.read();
            assert!(r.closed, "the renderer went away");
            libc::close(listener);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_watch_sees_a_status_rename_and_a_directory_appearing() {
        let root = crate::wallpaper::mailbox::tests::scratch("watch");
        let dir = root.join("deskloop");
        let mut w = Watch::new().unwrap();
        w.arm(&dir);
        assert!(w.armed());
        std::fs::create_dir(&dir).unwrap();
        assert!(
            w.drain(&dir),
            "the directory appeared; the watch moves onto it"
        );
        std::fs::write(dir.join("status.json.tmp"), "{}").unwrap();
        assert!(!w.drain(&dir), "a temporary file is not the status");
        std::fs::rename(dir.join("status.json.tmp"), dir.join("status.json")).unwrap();
        assert!(w.drain(&dir));
        w.disarm();
        std::fs::write(dir.join("status.json.tmp"), "{}").unwrap();
        std::fs::rename(dir.join("status.json.tmp"), dir.join("status.json")).unwrap();
        assert!(!w.drain(&dir), "disarmed: no events");
        std::fs::remove_dir_all(root).unwrap();
    }
}
