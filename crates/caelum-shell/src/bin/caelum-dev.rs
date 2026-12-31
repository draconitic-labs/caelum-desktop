//! `caelum-dev`: tools for testing the shell in a nested or headless
//! compositor. Not installed (install.sh copies named binaries only).
//!
//! ```text
//! caelum-dev input [FIFO]       virtual pointer and keyboard; commands from
//!                               FIFO (reopened after each writer) or stdin
//! caelum-dev fake-comp SOCKET   a stand-in compositor IPC socket: each stdin
//!                               line is sent to the shell as an event, each
//!                               request the shell sends is printed
//! ```
//!
//! `input` needs a wlroots compositor (headless sway): it binds
//! `zwlr_virtual_pointer_manager_v1` and `zwp_virtual_keyboard_manager_v1`.
//! It refuses to run in the real session's runtime directory, so it cannot
//! reach the desktop. Commands, one per line:
//!
//! ```text
//! move X Y | down | up | click X Y | dclick X Y | scroll DY
//! key NAME | keydown NAME | keyup NAME | type TEXT | combo ctrl+shift+t
//! sleep MS | quit
//! ```
//!
//! Positions are in the output's logical pixels; `INJECT_W` and `INJECT_H`
//! give its size (default 1920×1080).
//!
//! `fake-comp` sends a line starting with `{` as it is (one JSON event),
//! and builds these from `caelum-ipc`'s types:
//!
//! ```text
//! snapshot                   one 1920×1080 output, two desktops, three windows
//! switcher 2,1,3 SELECTED    Event::Switcher      | switcher-closed
//! menu ID X Y                Event::WindowMenu    | logout (the prompt action)
//! desktop N | active ID | show-desktop on|off | remove ID
//! ```

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("input") => input(args.get(1).map(String::as_str)),
        Some("fake-comp") if args.len() == 2 => fake_comp(&args[1]),
        _ => {
            eprintln!("usage: caelum-dev input [FIFO] | caelum-dev fake-comp SOCKET");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("caelum-dev: {e}");
        std::process::exit(1);
    }
}

// ---- A minimal Wayland client: enough to bind globals and send requests.

struct Wl {
    sock: UnixStream,
    next: u32,
    buf: Vec<u8>,
}

fn arg_u(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_ne_bytes());
}

fn arg_str(out: &mut Vec<u8>, s: &str) {
    let len = s.len() + 1;
    arg_u(out, len as u32);
    out.extend_from_slice(s.as_bytes());
    out.resize(out.len() + 1 + (4 - len % 4) % 4, 0);
}

unsafe extern "C" {
    fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
}

#[repr(C)]
struct IoVec {
    base: *const u8,
    len: usize,
}

#[repr(C)]
struct MsgHdr {
    name: *mut u8,
    namelen: u32,
    iov: *const IoVec,
    iovlen: usize,
    control: *mut u8,
    controllen: usize,
    flags: i32,
}

impl Wl {
    fn connect() -> io::Result<Wl> {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .map_err(|_| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
        let uid =
            std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m))?;
        if dir.trim_end_matches('/') == format!("/run/user/{uid}") {
            return Err(io::Error::other(
                "refusing the real session's runtime directory; point XDG_RUNTIME_DIR at the test compositor's",
            ));
        }
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let path = if display.starts_with('/') {
            display
        } else {
            format!("{dir}/{display}")
        };
        Ok(Wl {
            sock: UnixStream::connect(path)?,
            next: 2,
            buf: Vec::new(),
        })
    }

    fn new_id(&mut self) -> u32 {
        self.next += 1;
        self.next - 1
    }

    fn message(obj: u32, op: u16, args: &[u8]) -> Vec<u8> {
        let mut m = Vec::with_capacity(8 + args.len());
        arg_u(&mut m, obj);
        arg_u(&mut m, (((8 + args.len()) as u32) << 16) | u32::from(op));
        m.extend_from_slice(args);
        m
    }

    fn send(&mut self, obj: u32, op: u16, args: &[u8]) -> io::Result<()> {
        self.sock.write_all(&Self::message(obj, op, args))
    }

    /// Sends a request with one file descriptor attached (SCM_RIGHTS).
    fn send_fd(&mut self, obj: u32, op: u16, args: &[u8], fd: RawFd) -> io::Result<()> {
        let msg = Self::message(obj, op, args);
        // cmsghdr { len: usize, level: i32, type: i32 } then the fd, padded.
        let mut control = [0u8; 24];
        control[..8].copy_from_slice(&(16usize + 4).to_ne_bytes());
        control[8..12].copy_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
        control[12..16].copy_from_slice(&1i32.to_ne_bytes()); // SCM_RIGHTS
        control[16..20].copy_from_slice(&fd.to_ne_bytes());
        let iov = IoVec {
            base: msg.as_ptr(),
            len: msg.len(),
        };
        let hdr = MsgHdr {
            name: std::ptr::null_mut(),
            namelen: 0,
            iov: &iov,
            iovlen: 1,
            control: control.as_mut_ptr(),
            controllen: control.len(),
            flags: 0,
        };
        // SAFETY: `hdr` points at live buffers (`msg`, `control`, `iov`) for
        // the duration of the call; the control block is a well-formed
        // single cmsghdr carrying one descriptor this process owns.
        let n = unsafe { sendmsg(self.sock.as_raw_fd(), &hdr, 0) };
        if n == msg.len() as isize {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Reads at least one event and returns the complete ones.
    fn events(&mut self) -> io::Result<Vec<(u32, u16, Vec<u8>)>> {
        let mut chunk = [0u8; 4096];
        let n = self.sock.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::other("the compositor closed the connection"));
        }
        self.buf.extend_from_slice(&chunk[..n]);
        let mut out = Vec::new();
        while self.buf.len() >= 8 {
            let obj = u32::from_ne_bytes(self.buf[0..4].try_into().unwrap());
            let word = u32::from_ne_bytes(self.buf[4..8].try_into().unwrap());
            let size = (word >> 16) as usize;
            if size < 8 || self.buf.len() < size {
                break;
            }
            out.push((obj, (word & 0xffff) as u16, self.buf[8..size].to_vec()));
            self.buf.drain(..size);
        }
        Ok(out)
    }

    /// wl_display.sync, handing every event before the reply to `f`.
    fn roundtrip(&mut self, mut f: impl FnMut(u32, u16, &[u8])) -> io::Result<()> {
        let cb = self.new_id();
        let mut a = Vec::new();
        arg_u(&mut a, cb);
        self.send(1, 0, &a)?;
        loop {
            for (obj, op, p) in self.events()? {
                if obj == cb {
                    return Ok(());
                }
                if obj == 1 && op == 0 {
                    return Err(io::Error::other(format!(
                        "protocol error: {}",
                        String::from_utf8_lossy(&p[12..]).trim_end_matches('\0')
                    )));
                }
                f(obj, op, &p);
            }
        }
    }
}

/// The keymap the virtual keyboard announces: the compositor's
/// libxkbcommon resolves the includes from the system's xkb data.
const KEYMAP: &str = "xkb_keymap {\n  xkb_keycodes { include \"evdev+aliases(qwerty)\" };\n  xkb_types { include \"complete\" };\n  xkb_compat { include \"complete\" };\n  xkb_symbols { include \"pc+us+inet(evdev)\" };\n};\n";

struct Input {
    wl: Wl,
    pointer: u32,
    keyboard: u32,
    start: Instant,
    size: (u32, u32),
    mods: u32,
}

/// Evdev codes for named keys and the modifier bit each sets.
fn named(name: &str) -> Option<(u32, u32)> {
    Some(match name {
        "enter" => (28, 0),
        "tab" => (15, 0),
        "backspace" => (14, 0),
        "escape" | "esc" => (1, 0),
        "left" => (105, 0),
        "right" => (106, 0),
        "up" => (103, 0),
        "down" => (108, 0),
        "home" => (102, 0),
        "end" => (107, 0),
        "delete" => (111, 0),
        "space" => (57, 0),
        "f3" => (61, 0),
        "f4" => (62, 0),
        "shift" => (42, 1),
        "ctrl" => (29, 4),
        "alt" => (56, 8),
        "super" | "meta" => (125, 64),
        _ => return None,
    })
}

/// Evdev code for a character on a US layout, and whether it needs Shift.
fn char_key(c: char) -> Option<(u32, bool)> {
    let rows: [(&str, u32); 4] = [
        ("1234567890", 2),
        ("qwertyuiop", 16),
        ("asdfghjkl", 30),
        ("zxcvbnm", 44),
    ];
    for (row, first) in rows {
        if let Some(i) = row.find(c.to_ascii_lowercase()) {
            return Some((first + i as u32, c.is_ascii_uppercase()));
        }
    }
    let table: HashMap<char, (u32, bool)> = [
        (' ', (57, false)),
        ('-', (12, false)),
        ('=', (13, false)),
        (',', (51, false)),
        ('.', (52, false)),
        ('/', (53, false)),
        ('!', (2, true)),
        ('?', (53, true)),
        ('\'', (40, false)),
        (';', (39, false)),
        (':', (39, true)),
        ('\n', (28, false)),
        ('~', (41, true)),
        ('_', (12, true)),
    ]
    .into_iter()
    .collect();
    table.get(&c).copied()
}

impl Input {
    fn new() -> io::Result<Input> {
        let mut wl = Wl::connect()?;
        let registry = wl.new_id();
        let mut a = Vec::new();
        arg_u(&mut a, registry);
        wl.send(1, 1, &a)?;
        let mut globals: HashMap<String, u32> = HashMap::new();
        wl.roundtrip(|obj, op, p| {
            if obj == registry && op == 0 && p.len() >= 8 {
                let name = u32::from_ne_bytes(p[0..4].try_into().unwrap());
                let len = u32::from_ne_bytes(p[4..8].try_into().unwrap()) as usize;
                if let Some(iface) = p.get(8..8 + len.saturating_sub(1)) {
                    globals.insert(String::from_utf8_lossy(iface).into_owned(), name);
                }
            }
        })?;
        let bind = |wl: &mut Wl, iface: &str, version: u32| -> io::Result<u32> {
            let name = *globals
                .get(iface)
                .ok_or_else(|| io::Error::other(format!("the compositor has no {iface}")))?;
            let id = wl.new_id();
            let mut a = Vec::new();
            arg_u(&mut a, name);
            arg_str(&mut a, iface);
            arg_u(&mut a, version);
            arg_u(&mut a, id);
            wl.send(registry, 0, &a)?;
            Ok(id)
        };
        let seat = bind(&mut wl, "wl_seat", 5)?;
        let vpm = bind(&mut wl, "zwlr_virtual_pointer_manager_v1", 1)?;
        let vkm = bind(&mut wl, "zwp_virtual_keyboard_manager_v1", 1)?;
        let (pointer, keyboard) = (wl.new_id(), wl.new_id());
        for (manager, id) in [(vpm, pointer), (vkm, keyboard)] {
            let mut a = Vec::new();
            arg_u(&mut a, seat);
            arg_u(&mut a, id);
            wl.send(manager, 0, &a)?;
        }
        // The keymap, NUL-terminated, in a memfd.
        // SAFETY: the name is NUL-terminated; the returned descriptor is
        // checked and then owned by `fd`.
        let raw = unsafe { memfd_create(c"caelum-dev-keymap".as_ptr().cast(), 1) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh descriptor nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut file = std::fs::File::from(fd);
        file.write_all(KEYMAP.as_bytes())?;
        file.write_all(&[0])?;
        let mut a = Vec::new();
        arg_u(&mut a, 1); // xkb_v1
        arg_u(&mut a, KEYMAP.len() as u32 + 1);
        wl.send_fd(keyboard, 0, &a, file.as_raw_fd())?;
        wl.roundtrip(|_, _, _| {})?;
        let dim = |v: &str, d: u32| {
            std::env::var(v)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(d)
        };
        Ok(Input {
            wl,
            pointer,
            keyboard,
            start: Instant::now(),
            size: (dim("INJECT_W", 1920), dim("INJECT_H", 1080)),
            mods: 0,
        })
    }

    fn now(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn pointer(&mut self, op: u16, words: &[u32]) -> io::Result<()> {
        let mut a = Vec::new();
        for w in words {
            arg_u(&mut a, *w);
        }
        self.wl.send(self.pointer, op, &a)?;
        self.wl.send(self.pointer, 4, &[]) // frame
    }

    fn move_to(&mut self, x: f32, y: f32) -> io::Result<()> {
        let (w, h) = self.size;
        let t = self.now();
        self.pointer(1, &[t, x.max(0.0) as u32, y.max(0.0) as u32, w, h])
    }

    fn button(&mut self, pressed: bool) -> io::Result<()> {
        let t = self.now();
        self.pointer(2, &[t, 0x110, u32::from(pressed)])
    }

    fn scroll(&mut self, dy: f32) -> io::Result<()> {
        let t = self.now();
        let mut a = Vec::new();
        arg_u(&mut a, 0); // wheel
        self.wl.send(self.pointer, 5, &a)?;
        let mut a = Vec::new();
        arg_u(&mut a, t);
        arg_u(&mut a, 0); // vertical
        arg_u(&mut a, ((dy * 15.0 * 256.0).round() as i32) as u32);
        arg_u(&mut a, (dy.round() as i32) as u32);
        self.wl.send(self.pointer, 7, &a)?;
        self.wl.send(self.pointer, 4, &[])
    }

    fn key(&mut self, code: u32, pressed: bool, mask: u32) -> io::Result<()> {
        let t = self.now();
        let mut a = Vec::new();
        for w in [t, code, u32::from(pressed)] {
            arg_u(&mut a, w);
        }
        self.wl.send(self.keyboard, 1, &a)?;
        if mask != 0 {
            self.mods = if pressed {
                self.mods | mask
            } else {
                self.mods & !mask
            };
            let mut a = Vec::new();
            for w in [self.mods, 0, 0, 0] {
                arg_u(&mut a, w);
            }
            self.wl.send(self.keyboard, 2, &a)?;
        }
        Ok(())
    }

    fn tap(&mut self, code: u32, mods: &[(u32, u32)]) -> io::Result<()> {
        for &(c, m) in mods {
            self.key(c, true, m)?;
        }
        self.key(code, true, 0)?;
        self.key(code, false, 0)?;
        for &(c, m) in mods.iter().rev() {
            self.key(c, false, m)?;
        }
        Ok(())
    }

    fn run(&mut self, line: &str) -> io::Result<bool> {
        let (cmd, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let nums: Vec<f32> = rest
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        let bad = || io::Error::other(format!("bad command: {line}"));
        match cmd {
            "" => {}
            "move" if nums.len() == 2 => self.move_to(nums[0], nums[1])?,
            "down" => self.button(true)?,
            "up" => self.button(false)?,
            "click" | "dclick" if nums.len() == 2 => {
                self.move_to(nums[0], nums[1])?;
                for _ in 0..if cmd == "dclick" { 2 } else { 1 } {
                    self.button(true)?;
                    self.button(false)?;
                }
            }
            "scroll" if nums.len() == 1 => self.scroll(nums[0])?,
            "key" | "keydown" | "keyup" => {
                let (code, mask) = named(rest).ok_or_else(bad)?;
                match cmd {
                    "key" => self.tap(code, &[])?,
                    _ => self.key(code, cmd == "keydown", mask)?,
                }
            }
            "type" => {
                for c in rest.replace("\\n", "\n").chars() {
                    let (code, shift) = char_key(c).ok_or_else(bad)?;
                    self.tap(code, if shift { &[(42, 1)] } else { &[] })?;
                }
            }
            "combo" => {
                let parts: Vec<&str> = rest.split('+').collect();
                let (last, mods) = parts.split_last().ok_or_else(bad)?;
                let mods: Vec<(u32, u32)> = mods
                    .iter()
                    .map(|m| named(m).ok_or_else(bad))
                    .collect::<io::Result<_>>()?;
                let code = named(last)
                    .map(|k| k.0)
                    .or_else(|| last.chars().next().and_then(char_key).map(|k| k.0))
                    .ok_or_else(bad)?;
                self.tap(code, &mods)?;
            }
            "sleep" if nums.len() == 1 => std::thread::sleep(Duration::from_millis(nums[0] as u64)),
            "quit" => return Ok(false),
            _ => return Err(bad()),
        }
        std::thread::sleep(Duration::from_millis(30));
        Ok(true)
    }
}

fn input(fifo: Option<&str>) -> io::Result<()> {
    let mut inp = Input::new()?;
    loop {
        let reader: Box<dyn BufRead> = match fifo {
            Some(path) => Box::new(BufReader::new(std::fs::File::open(path)?)),
            None => Box::new(BufReader::new(io::stdin())),
        };
        for line in reader.lines() {
            if !inp.run(&line?)? {
                return Ok(());
            }
        }
        if fifo.is_none() {
            return Ok(());
        }
    }
}

// ---- A stand-in compositor IPC socket.

fn fake_comp(path: &str) -> io::Result<()> {
    if std::path::Path::new(path).exists() {
        return Err(io::Error::other(format!(
            "{path} exists; pick a fresh path"
        )));
    }
    let listener = UnixListener::bind(path)?;
    eprintln!("caelum-dev: listening on {path}; stdin lines go to the shell as events");
    let client: Arc<Mutex<Option<UnixStream>>> = Arc::default();
    let accepted = client.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            eprintln!("caelum-dev: the shell connected");
            if let Ok(reader) = stream.try_clone() {
                std::thread::spawn(move || {
                    for line in BufReader::new(reader).lines().map_while(Result::ok) {
                        println!("<- {line}");
                    }
                    eprintln!("caelum-dev: the shell disconnected");
                });
            }
            *accepted.lock().unwrap() = Some(stream);
        }
    });
    for line in io::stdin().lock().lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "quit" {
            break;
        }
        let event = if line.starts_with('{') {
            line.to_owned()
        } else {
            match shorthand(line) {
                Some(ev) => String::from_utf8_lossy(&caelum_ipc::encode(&ev))
                    .trim_end()
                    .to_owned(),
                None => {
                    eprintln!("caelum-dev: unknown command: {line}");
                    continue;
                }
            }
        };
        match client.lock().unwrap().as_mut() {
            Some(s) => writeln!(s, "{event}")?,
            None => eprintln!("caelum-dev: no shell connected yet; dropped"),
        }
    }
    std::fs::remove_file(path)
}

/// The fake compositor's shorthand commands as events.
fn shorthand(line: &str) -> Option<caelum_ipc::Event> {
    use caelum_ipc::{DesktopInfo, Event, OutputInfo, Rect, WindowInfo};
    let words: Vec<&str> = line.split_whitespace().collect();
    let num = |i: usize| words.get(i).and_then(|w| w.parse::<i64>().ok());
    Some(match words.as_slice() {
        ["snapshot"] => {
            let full = Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            };
            let output = OutputInfo {
                name: "HEADLESS-1".into(),
                enabled: true,
                logical: full,
                work_area: Rect { h: 1034, ..full },
                scale: 1.0,
                ..Default::default()
            };
            let win = |id, app_id: &str, title: &str, desktop, x| WindowInfo {
                id,
                app_id: app_id.into(),
                title: title.into(),
                desktop: Some(desktop),
                output: Some("HEADLESS-1".into()),
                geometry: Rect {
                    x,
                    y: 80,
                    w: 900,
                    h: 700,
                },
                ..Default::default()
            };
            Event::Snapshot {
                version: 1,
                windows: vec![
                    win(1, "org.kde.dolphin", "Home — Dolphin", 0, 60),
                    win(2, "org.mozilla.firefox", "Caelum — Mozilla Firefox", 0, 700),
                    win(3, "org.kde.konsole", "~ : bash — Konsole", 1, 300),
                ],
                desktops: vec![
                    DesktopInfo {
                        index: 0,
                        name: "Desktop 1".into(),
                    },
                    DesktopInfo {
                        index: 1,
                        name: "Desktop 2".into(),
                    },
                ],
                current_desktop: 0,
                active_window: Some(2),
                outputs: vec![output],
                show_desktop: false,
                locked: false,
            }
        }
        ["switcher", ids, _] => Event::Switcher {
            windows: ids.split(',').filter_map(|i| i.parse().ok()).collect(),
            selected: num(2)? as u32,
        },
        ["switcher-closed"] => Event::SwitcherClosed,
        ["menu", _, _, _] => Event::WindowMenu {
            id: num(1)? as u64,
            x: num(2)? as i32,
            y: num(3)? as i32,
            fixed_size: false,
            no_border_fixed: false,
            shortcut_fixed: false,
        },
        ["logout"] => Event::Action {
            action: caelum_config::Action::LogoutPrompt,
        },
        ["desktop", _] => Event::DesktopsChanged {
            desktops: vec![
                DesktopInfo {
                    index: 0,
                    name: "Desktop 1".into(),
                },
                DesktopInfo {
                    index: 1,
                    name: "Desktop 2".into(),
                },
            ],
            current: num(1)? as u32,
        },
        ["active", _] => Event::ActiveWindow {
            id: Some(num(1)? as u64),
        },
        ["show-desktop", on] => Event::ShowDesktopChanged { shown: *on == "on" },
        ["remove", _] => Event::WindowRemoved { id: num(1)? as u64 },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_nul_terminated_and_padded() {
        let mut a = Vec::new();
        arg_str(&mut a, "wl_seat");
        assert_eq!(a.len(), 4 + 8);
        assert_eq!(&a[4..12], b"wl_seat\0");
        let mut b = Vec::new();
        arg_str(&mut b, "abcd");
        assert_eq!(b.len(), 4 + 8, "five bytes with the NUL, padded to eight");
    }

    #[test]
    fn shorthand_builds_the_contracts_events() {
        assert_eq!(
            shorthand("switcher 2,1,3 1"),
            Some(caelum_ipc::Event::Switcher {
                windows: vec![2, 1, 3],
                selected: 1
            })
        );
        assert_eq!(
            shorthand("menu 1 10 20"),
            Some(caelum_ipc::Event::WindowMenu {
                id: 1,
                x: 10,
                y: 20,
                fixed_size: false,
                no_border_fixed: false,
                shortcut_fixed: false
            })
        );
        assert!(matches!(
            shorthand("snapshot"),
            Some(caelum_ipc::Event::Snapshot { .. })
        ));
        assert_eq!(shorthand("nonsense"), None);
    }

    #[test]
    fn keys_map_to_evdev_codes() {
        assert_eq!(char_key('a'), Some((30, false)));
        assert_eq!(char_key('Q'), Some((16, true)));
        assert_eq!(char_key('0'), Some((11, false)));
        assert_eq!(named("super"), Some((125, 64)));
    }
}
