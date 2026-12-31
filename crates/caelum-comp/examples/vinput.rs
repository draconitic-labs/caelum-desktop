//! Virtual keyboard and pointer for nested tests: drives a compositor that
//! offers `zwp_virtual_keyboard_manager_v1` and
//! `zwlr_virtual_pointer_manager_v1` (e.g. a headless sway hosting
//! `caelum-comp --backend winit`). Speaks the wire protocol directly, so it
//! needs nothing beyond `libc`.
//!
//! ```text
//! WAYLAND_DISPLAY=wayland-N vinput KEYMAP_FILE STEP...
//!   key:18,46       press and release evdev key codes
//!   down:125 | up:125  press or release keys only (hold a modifier)
//!   abs:X,Y,W,H     pointer to X,Y of a W x H extent (the host output)
//!   move:DX,DY      relative pointer motion
//!   glide:DX,DY,N[,US]  N relative motions of DX,DY hundredths of a pixel,
//!                   one every US microseconds (1000: a 1 kHz mouse)
//!   wheel:V120,N[,US]  N vertical wheel events of V120, one every US
//!                   microseconds (default 8000)
//!   press | release left button; press:273 | release:273 any button code
//!   sleep:MS
//! ```
//!
//! `KEYMAP_FILE` is an XKB keymap in text form (`xkbcomp -xkb`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

const BTN_LEFT: u32 = 0x110;

struct Conn {
    sock: UnixStream,
    next_id: u32,
    buf: Vec<u8>,
}

impl Conn {
    fn connect() -> Result<Conn, String> {
        let dir = std::env::var("XDG_RUNTIME_DIR").map_err(|_| "XDG_RUNTIME_DIR is not set")?;
        let display = std::env::var("WAYLAND_DISPLAY").map_err(|_| "WAYLAND_DISPLAY is not set")?;
        let path = std::path::Path::new(&dir).join(&display);
        let sock = UnixStream::connect(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Conn {
            sock,
            next_id: 2,
            buf: Vec::new(),
        })
    }

    fn new_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Sends a request; `fd` rides along as SCM_RIGHTS.
    fn send(
        &mut self,
        object: u32,
        opcode: u16,
        args: &[u8],
        fd: Option<&OwnedFd>,
    ) -> Result<(), String> {
        let size = 8 + args.len();
        let mut msg = Vec::with_capacity(size);
        msg.extend_from_slice(&object.to_ne_bytes());
        msg.extend_from_slice(&(((size as u32) << 16) | opcode as u32).to_ne_bytes());
        msg.extend_from_slice(args);
        let Some(fd) = fd else {
            return self.sock.write_all(&msg).map_err(|e| format!("send: {e}"));
        };
        let raw = fd.as_raw_fd();
        // SAFETY: the buffers below outlive the sendmsg call; CMSG macros
        // address inside `control`, which is sized by CMSG_SPACE.
        unsafe {
            let mut iov = libc::iovec {
                iov_base: msg.as_ptr() as *mut _,
                iov_len: msg.len(),
            };
            let space = libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize;
            let mut control = vec![0u8; space];
            let mut hdr: libc::msghdr = std::mem::zeroed();
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1;
            hdr.msg_control = control.as_mut_ptr().cast();
            hdr.msg_controllen = space;
            let cmsg = libc::CMSG_FIRSTHDR(&hdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as usize;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<i32>(), raw);
            if libc::sendmsg(self.sock.as_raw_fd(), &hdr, 0) != msg.len() as isize {
                return Err(format!("sendmsg: {}", std::io::Error::last_os_error()));
            }
        }
        Ok(())
    }

    /// The next event: (object, opcode, body).
    fn event(&mut self) -> Result<(u32, u16, Vec<u8>), String> {
        loop {
            if self.buf.len() >= 8 {
                let object = u32::from_ne_bytes(self.buf[0..4].try_into().unwrap_or_default());
                let word = u32::from_ne_bytes(self.buf[4..8].try_into().unwrap_or_default());
                let size = (word >> 16) as usize;
                if size >= 8 && self.buf.len() >= size {
                    let body = self.buf[8..size].to_vec();
                    self.buf.drain(..size);
                    return Ok((object, (word & 0xffff) as u16, body));
                }
            }
            let mut chunk = [0u8; 65536];
            let n = self
                .sock
                .read(&mut chunk)
                .map_err(|e| format!("recv: {e}"))?;
            if n == 0 {
                return Err("the compositor closed the connection".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// `wl_display.sync`, handing every event before the reply to `each`.
    fn roundtrip(
        &mut self,
        mut each: impl FnMut(u32, u16, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let callback = self.new_id();
        self.send(1, 0, &callback.to_ne_bytes(), None)?;
        loop {
            let (object, opcode, body) = self.event()?;
            if object == callback {
                return Ok(());
            }
            if object == 1 && opcode == 0 {
                return Err(format!("protocol error: {body:?}"));
            }
            each(object, opcode, &body)?;
        }
    }
}

fn wl_string(s: &str) -> Vec<u8> {
    let mut out = ((s.len() + 1) as u32).to_ne_bytes().to_vec();
    out.extend_from_slice(s.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn run(keymap_path: &str, steps: &[String]) -> Result<(), String> {
    let mut c = Conn::connect()?;
    let registry = c.new_id();
    c.send(1, 1, &registry.to_ne_bytes(), None)?;
    let mut globals: HashMap<String, u32> = HashMap::new();
    c.roundtrip(|object, opcode, body| {
        if object == registry && opcode == 0 && body.len() >= 8 {
            let name = u32::from_ne_bytes(body[0..4].try_into().unwrap_or_default());
            let len = u32::from_ne_bytes(body[4..8].try_into().unwrap_or_default()) as usize;
            let iface = String::from_utf8_lossy(&body[8..8 + len.saturating_sub(1)]).into_owned();
            globals.insert(iface, name);
        }
        Ok(())
    })?;
    let bind = |c: &mut Conn, iface: &str| -> Result<u32, String> {
        let name = *globals
            .get(iface)
            .ok_or_else(|| format!("the compositor lacks {iface}"))?;
        let id = c.new_id();
        let mut args = name.to_ne_bytes().to_vec();
        args.extend(wl_string(iface));
        args.extend(words(&[1, id]));
        c.send(registry, 0, &args, None)?;
        Ok(id)
    };
    let seat = bind(&mut c, "wl_seat")?;
    let kbd_manager = bind(&mut c, "zwp_virtual_keyboard_manager_v1")?;
    let ptr_manager = bind(&mut c, "zwlr_virtual_pointer_manager_v1")?;

    let kbd = c.new_id();
    c.send(kbd_manager, 0, &words(&[seat, kbd]), None)?;
    let mut keymap = std::fs::read(keymap_path).map_err(|e| format!("{keymap_path}: {e}"))?;
    keymap.push(0);
    // SAFETY: memfd_create with a NUL-terminated name; the result is checked.
    let raw = unsafe { libc::memfd_create(c"keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `raw` is a fresh fd owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    std::fs::File::from(fd.try_clone().map_err(|e| e.to_string())?)
        .write_all(&keymap)
        .map_err(|e| e.to_string())?;
    c.send(kbd, 0, &words(&[1, keymap.len() as u32]), Some(&fd))?; // format xkb_v1
    let ptr = c.new_id();
    c.send(ptr_manager, 0, &words(&[seat, ptr]), None)?;
    c.roundtrip(|_, _, _| Ok(()))?;

    let start = Instant::now();
    let ms = || start.elapsed().as_millis() as u32;
    let fixed = |v: i32| (v * 256) as u32;
    for step in steps {
        let (op, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        let nums: Vec<i32> = arg
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().map_err(|_| format!("bad number in {step}")))
            .collect::<Result<_, _>>()?;
        match (op, nums.as_slice()) {
            ("key", keys) => {
                for &k in keys {
                    for pressed in [1, 0] {
                        c.send(kbd, 1, &words(&[ms(), k as u32, pressed]), None)?;
                        c.roundtrip(|_, _, _| Ok(()))?;
                        sleep(Duration::from_millis(30));
                    }
                }
            }
            ("abs", &[x, y, w, h]) => {
                c.send(
                    ptr,
                    1,
                    &words(&[ms(), x as u32, y as u32, w as u32, h as u32]),
                    None,
                )?;
                c.send(ptr, 4, &words(&[ms()]), None)?;
                c.roundtrip(|_, _, _| Ok(()))?;
            }
            ("move", &[dx, dy]) => {
                c.send(ptr, 0, &words(&[ms(), fixed(dx), fixed(dy)]), None)?;
                c.send(ptr, 4, &words(&[ms()]), None)?;
                c.roundtrip(|_, _, _| Ok(()))?;
            }
            ("glide", &[dx, dy, n, ref rest @ ..]) => {
                let period = Duration::from_micros(rest.first().map_or(1000, |&us| us as u64));
                let mut due = Instant::now();
                let hundredths = |v: i32| (v * 256 / 100) as u32;
                for _ in 0..n {
                    c.send(
                        ptr,
                        0,
                        &words(&[ms(), hundredths(dx), hundredths(dy)]),
                        None,
                    )?;
                    c.send(ptr, 4, &words(&[ms()]), None)?;
                    due += period;
                    sleep(due.saturating_duration_since(Instant::now()));
                }
                c.roundtrip(|_, _, _| Ok(()))?;
            }
            ("wheel", &[v120, n, ref rest @ ..]) => {
                let period = Duration::from_micros(rest.first().map_or(8000, |&us| us as u64));
                let mut due = Instant::now();
                for _ in 0..n {
                    // axis_source wheel, axis_discrete (vertical), frame.
                    c.send(ptr, 5, &words(&[0]), None)?;
                    let value = fixed(v120) / 8;
                    c.send(ptr, 7, &words(&[ms(), 0, value, (v120 / 120) as u32]), None)?;
                    c.send(ptr, 4, &words(&[ms()]), None)?;
                    due += period;
                    sleep(due.saturating_duration_since(Instant::now()));
                }
                c.roundtrip(|_, _, _| Ok(()))?;
            }
            ("down" | "up", keys) => {
                for &k in keys {
                    c.send(
                        kbd,
                        1,
                        &words(&[ms(), k as u32, u32::from(op == "down")]),
                        None,
                    )?;
                    c.roundtrip(|_, _, _| Ok(()))?;
                    sleep(Duration::from_millis(30));
                }
            }
            ("press" | "release", button @ ([] | [_])) => {
                let button = button.first().map_or(BTN_LEFT, |&b| b as u32);
                c.send(
                    ptr,
                    2,
                    &words(&[ms(), button, u32::from(op == "press")]),
                    None,
                )?;
                c.send(ptr, 4, &words(&[ms()]), None)?;
                c.roundtrip(|_, _, _| Ok(()))?;
            }
            ("sleep", &[ms]) => sleep(Duration::from_millis(ms.max(0) as u64)),
            _ => return Err(format!("unknown step {step}")),
        }
        sleep(Duration::from_millis(50));
    }
    println!("ran {} steps", steps.len());
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((keymap, steps)) = args.split_first() else {
        eprintln!(
            "usage: vinput KEYMAP_FILE STEP...  (key:A,B down:A up:A abs:X,Y,W,H move:DX,DY glide:DX,DY,N,US wheel:V120,N,US press[:BTN] release[:BTN] sleep:MS)"
        );
        return ExitCode::from(2);
    };
    match run(keymap, steps) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vinput: {e}");
            ExitCode::FAILURE
        }
    }
}
