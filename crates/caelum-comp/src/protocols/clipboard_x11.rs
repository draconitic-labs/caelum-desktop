//! Clipboard history for copies made in X11 apps.
//!
//! An X11 copy reaches Wayland clients through Smithay's X11 WM, which
//! makes it a compositor-side selection: `SelectionHandler::new_selection`
//! never runs and `request_data_device_client_selection` refuses it. The
//! WM's mime list has also lost two facts the history needs: whether a
//! password manager marked the copy secret (`x-kde-passwordManagerHint`
//! has no '/', so the WM drops it; X1) and `STRING`-only owners.
//!
//! So a reader thread with its own X11 connection asks the owner directly:
//! TARGETS first (a secret is never requested), then the text, with a
//! GetProperty bounded just past [`MAX_TEXT`] (X2) or bounded INCR chunks
//! (X3). The compositor thread does no X11 I/O for the history: it stores
//! the generation of each X11 selection, wakes the thread with one byte,
//! and accepts an answer only if its generation is still awaited (X4).
//! The thread blocks in `poll` on its X11 socket and its wake pipe (no
//! wakeups at idle) and exits when Xwayland's socket closes.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::channel::{self, Sender};
use smithay::reexports::x11rb;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply, Property,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::clipboard::{MAX_TEXT, STALL, pipe};
use crate::state::State;

/// `GetProperty` length in 32-bit words: `4·(⌊c/4⌋ + 1) > c` bytes, enough
/// to tell a text over the cap from one at it (X2, `words_exceed`).
const TEXT_WORDS: u32 = (MAX_TEXT / 4) as u32 + 1;
/// A TARGETS list is a few dozen atoms; this bound only guards the reply.
const TARGETS_WORDS: u32 = 1 << 16;

/// (generation, text): `None` when there is nothing to record.
type Answer = (u64, Option<String>);

/// The X11 side of the clipboard history (`Clipboard::x11`).
#[derive(Debug, Default)]
pub struct X11Clipboard {
    reader: Option<Reader>,
    /// The last generation issued.
    issued: u64,
    /// The generation whose answer would be accepted.
    awaiting: Option<u64>,
}

/// The compositor's handle on the reader thread.
#[derive(Debug)]
struct Reader {
    /// The newest generation, read by the thread when woken.
    newest: Arc<AtomicU64>,
    /// Write end of the wake pipe (nonblocking).
    wake: File,
    /// The answer channel's event source.
    answers: RegistrationToken,
}

impl X11Clipboard {
    /// Any selection change: an answer in flight no longer matters (X4).
    pub fn cancel(&mut self) {
        self.awaiting = None;
    }
}

impl State {
    /// Hook (xwayland.rs `XwmHandler::new_selection` / `cleared_selection`):
    /// an X11 client took the clipboard (`owned`), or the X11 clipboard was
    /// cleared. Its text is requested after the dispatch, if anyone listens.
    pub fn clipboard_x11_selection(&mut self, owned: bool) {
        self.clipboard_selection_changed(match owned {
            true => super::clipboard::Pending::X11,
            false => super::clipboard::Pending::Cleared,
        });
    }

    /// After dispatch: asks the reader thread for the X11 clipboard's text.
    pub(super) fn clipboard_x11_request(&mut self) {
        let Some(display) = self.wm.xwayland.display else {
            return;
        };
        if self.protocols.clipboard.x11.reader.is_none() {
            match self.clipboard_x11_spawn(display) {
                Ok(r) => self.protocols.clipboard.x11.reader = Some(r),
                Err(e) => {
                    tracing::warn!("X11 clipboard reader: {e}");
                    return;
                }
            }
        }
        let x = &mut self.protocols.clipboard.x11;
        x.issued += 1;
        let g = x.issued;
        let Some(r) = x.reader.as_mut() else {
            return;
        };
        r.newest.store(g, Ordering::Release);
        match r.wake.write(&[1]) {
            Ok(_) => x.awaiting = Some(g),
            // A full pipe already holds a wakeup.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => x.awaiting = Some(g),
            Err(e) => {
                tracing::debug!("X11 clipboard reader gone: {e}");
                self.clipboard_x11_closed();
            }
        }
    }

    fn clipboard_x11_spawn(&mut self, display: u32) -> Result<Reader, String> {
        let (rx, tx) = pipe().map_err(|e| format!("pipe: {e}"))?;
        let newest = Arc::new(AtomicU64::new(0));
        let (answer_tx, answer_rx) = channel::channel::<Answer>();
        let answers = self
            .loop_handle
            .insert_source(answer_rx, |event, _, state| match event {
                channel::Event::Msg((g, text)) => state.clipboard_x11_answer(g, text),
                channel::Event::Closed => state.clipboard_x11_closed(),
            })
            .map_err(|e| format!("answer channel: {e}"))?;
        let thread_newest = newest.clone();
        let spawned = std::thread::Builder::new()
            .name("x11-clipboard".into())
            .spawn(move || {
                if let Err(e) = run(display, rx, &thread_newest, &answer_tx) {
                    tracing::debug!("X11 clipboard reader stopped: {e}");
                }
            });
        if let Err(e) = spawned {
            self.loop_handle.remove(answers);
            return Err(format!("thread: {e}"));
        }
        Ok(Reader {
            newest,
            wake: File::from(tx),
            answers,
        })
    }

    fn clipboard_x11_answer(&mut self, g: u64, text: Option<String>) {
        let x = &mut self.protocols.clipboard.x11;
        if x.awaiting != Some(g) {
            return;
        }
        x.awaiting = None;
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            self.clipboard_hold_text(&text);
            self.ipc_broadcast(&caelum_ipc::Event::Clipboard { text });
        }
    }

    /// The thread ended (Xwayland went away) or cannot be woken: drop it;
    /// the next X11 copy starts a new one.
    fn clipboard_x11_closed(&mut self) {
        let x = &mut self.protocols.clipboard.x11;
        x.awaiting = None;
        if let Some(r) = x.reader.take() {
            self.loop_handle.remove(r.answers);
        }
    }
}

// ---- the reader thread ----

/// Why a read stopped early.
enum Stop {
    /// A newer generation was requested.
    Newer,
    /// The X11 connection or the wake pipe is gone: the thread ends.
    Gone(String),
}

impl From<x11rb::errors::ConnectionError> for Stop {
    fn from(e: x11rb::errors::ConnectionError) -> Stop {
        Stop::Gone(e.to_string())
    }
}

impl From<x11rb::errors::ReplyOrIdError> for Stop {
    fn from(e: x11rb::errors::ReplyOrIdError) -> Stop {
        Stop::Gone(e.to_string())
    }
}

#[derive(Clone, Copy)]
struct Atoms {
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    utf8_mime: Atom,
    incr: Atom,
    hint: Atom,
    prop: Atom,
}

impl Atoms {
    /// One round trip: every request is sent before the first reply is read.
    fn intern(conn: &RustConnection) -> Result<Atoms, String> {
        let names: [&[u8]; 7] = [
            b"CLIPBOARD",
            b"TARGETS",
            b"UTF8_STRING",
            b"text/plain;charset=utf-8",
            b"INCR",
            b"x-kde-passwordManagerHint",
            b"CAELUM_CLIPBOARD",
        ];
        let cookies = names
            .iter()
            .map(|n| conn.intern_atom(false, n))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let mut a = [0; 7];
        for (slot, c) in a.iter_mut().zip(cookies) {
            *slot = c.reply().map_err(|e| e.to_string())?.atom;
        }
        Ok(Atoms {
            clipboard: a[0],
            targets: a[1],
            utf8: a[2],
            utf8_mime: a[3],
            incr: a[4],
            hint: a[5],
            prop: a[6],
        })
    }
}

struct Thread<'a> {
    conn: RustConnection,
    atoms: Atoms,
    /// Hidden top-level window; each transfer gets a child of it, which the
    /// X11 WM never sees (a top-level window costs it 11 round trips).
    parent: Window,
    wake: File,
    newest: &'a AtomicU64,
    /// The generation being served.
    current: u64,
}

fn run(
    display: u32,
    wake: OwnedFd,
    newest: &AtomicU64,
    answers: &Sender<Answer>,
) -> Result<(), String> {
    let (conn, screen) =
        RustConnection::connect(Some(&format!(":{display}"))).map_err(|e| e.to_string())?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::intern(&conn)?;
    let parent = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_window(
        0,
        parent,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;
    let mut t = Thread {
        conn,
        atoms,
        parent,
        wake: File::from(wake),
        newest,
        current: 0,
    };
    loop {
        if t.current == t.newest.load(Ordering::Acquire) {
            match t.idle() {
                Ok(()) => {}
                Err(Stop::Newer) => {}
                Err(Stop::Gone(e)) => return Err(e),
            }
            continue;
        }
        t.current = t.newest.load(Ordering::Acquire);
        match t.read() {
            Ok(text) => {
                if answers.send((t.current, text)).is_err() {
                    return Ok(());
                }
            }
            // `current` is behind the counter: the loop serves the newer one.
            Err(Stop::Newer) => {}
            Err(Stop::Gone(e)) => return Err(e),
        }
    }
}

impl Thread<'_> {
    /// Waits for a wakeup, discarding stray X11 events (late notifications
    /// of aborted transfers) so they never pile up.
    fn idle(&mut self) -> Result<(), Stop> {
        loop {
            while self.conn.poll_for_event()?.is_some() {}
            if self.wait(None)? {
                return self.woken();
            }
        }
    }

    /// Polls the X11 socket and the wake pipe until either is readable or
    /// `deadline` passes. True: the wake pipe is readable.
    fn wait(&self, deadline: Option<Instant>) -> Result<bool, Stop> {
        let timeout = match deadline {
            None => -1,
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                // Rounded up, so a sub-millisecond rest does not spin.
                left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32
            }
        };
        let mut fds = [
            libc::pollfd {
                fd: self.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid array of two pollfds for the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(Stop::Gone(format!("poll: {e}")));
        }
        Ok(fds[1].revents != 0)
    }

    /// Drains the wake pipe; a generation other than the one being served
    /// stops the current read.
    fn woken(&mut self) -> Result<(), Stop> {
        let mut buf = [0u8; 64];
        loop {
            match (&self.wake).read(&mut buf) {
                Ok(0) => return Err(Stop::Gone("the compositor closed the wake pipe".into())),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Stop::Gone(format!("wake pipe: {e}"))),
            }
        }
        if self.newest.load(Ordering::Acquire) != self.current {
            return Err(Stop::Newer);
        }
        Ok(())
    }

    /// The next X11 event before `deadline`; `None` when it passes.
    fn next_event(&mut self, deadline: Instant) -> Result<Option<Event>, Stop> {
        loop {
            if let Some(ev) = self.conn.poll_for_event()? {
                return Ok(Some(ev));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if self.wait(Some(deadline))? {
                self.woken()?;
            }
        }
    }

    /// One transfer on a fresh child window, destroyed afterwards (which
    /// also aborts an INCR transfer the owner is still sending).
    fn read(&mut self) -> Result<Option<String>, Stop> {
        let win = self.conn.generate_id()?;
        self.conn.create_window(
            0,
            win,
            self.parent,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let text = self.read_on(win);
        self.conn.destroy_window(win)?;
        self.conn.flush()?;
        text
    }

    fn read_on(&mut self, win: Window) -> Result<Option<String>, Stop> {
        let a = self.atoms;
        let Some(targets) = self.convert(win, a.targets, TARGETS_WORDS)? else {
            return Ok(None);
        };
        let Some(targets) = targets.value32().map(|v| v.collect::<Vec<Atom>>()) else {
            return Ok(None);
        };
        // X1: decided on the raw list, before any text is asked for.
        if targets.contains(&a.hint) {
            return Ok(None);
        }
        let string: Atom = AtomEnum::STRING.into();
        let Some(&target) = [a.utf8, a.utf8_mime, string]
            .iter()
            .find(|t| targets.contains(t))
        else {
            return Ok(None);
        };
        let Some(reply) = self.convert(win, target, TEXT_WORDS)? else {
            return Ok(None);
        };
        if reply.type_ != a.incr {
            // X2: `value` holds at most TEXT_WORDS·4 > MAX_TEXT bytes.
            if reply.value.len() > MAX_TEXT {
                return Ok(None);
            }
            return Ok(Some(decode(reply.type_, reply.value)));
        }
        // X3: the header is a lower bound on the size.
        let size = reply.value32().and_then(|mut v| v.next()).unwrap_or(0);
        if size as usize > MAX_TEXT {
            return Ok(None);
        }
        self.read_incr(win)
    }

    /// Asks the owner to convert the clipboard to `target` into our property
    /// and reads it (without deleting it: an INCR header is deleted only if
    /// the transfer goes ahead). `None`: refused, failed or timed out.
    fn convert(
        &mut self,
        win: Window,
        target: Atom,
        words: u32,
    ) -> Result<Option<GetPropertyReply>, Stop> {
        let a = self.atoms;
        self.conn
            .convert_selection(win, a.clipboard, target, a.prop, x11rb::CURRENT_TIME)?;
        self.conn.flush()?;
        let deadline = Instant::now() + STALL;
        loop {
            match self.next_event(deadline)? {
                None => return Ok(None),
                Some(Event::SelectionNotify(n))
                    if n.requestor == win && n.selection == a.clipboard =>
                {
                    if n.property == x11rb::NONE || n.target != target {
                        return Ok(None);
                    }
                    let reply = self
                        .conn
                        .get_property(false, win, a.prop, AtomEnum::ANY, 0, words)?
                        .reply();
                    return Ok(reply.ok());
                }
                Some(_) => {}
            }
        }
    }

    /// The INCR protocol: deleting the header starts it; each new value is
    /// a chunk, read and deleted; an empty chunk ends it.
    fn read_incr(&mut self, win: Window) -> Result<Option<String>, Stop> {
        let a = self.atoms;
        self.conn.delete_property(win, a.prop)?;
        self.conn.flush()?;
        let mut text = Vec::new();
        let mut ty = AtomEnum::NONE.into();
        loop {
            let deadline = Instant::now() + STALL;
            let chunk = loop {
                match self.next_event(deadline)? {
                    None => return Ok(None),
                    Some(Event::PropertyNotify(p))
                        if p.window == win
                            && p.atom == a.prop
                            && p.state == Property::NEW_VALUE =>
                    {
                        break self
                            .conn
                            .get_property(true, win, a.prop, AtomEnum::ANY, 0, TEXT_WORDS)?
                            .reply();
                    }
                    Some(_) => {}
                }
            };
            let Ok(chunk) = chunk else {
                return Ok(None);
            };
            if chunk.value.is_empty() {
                return Ok(Some(decode(ty, text)));
            }
            // X3: abort at the first prefix over the cap.
            if text.len() + chunk.value.len() > MAX_TEXT {
                return Ok(None);
            }
            ty = chunk.type_;
            text.extend_from_slice(&chunk.value);
            // A chunk longer than TEXT_WORDS·4 bytes was not deleted, but it
            // is over the cap and returned above.
        }
    }
}

/// `STRING` is Latin-1; everything else asked for is UTF-8.
fn decode(ty: Atom, bytes: Vec<u8>) -> String {
    if ty == Atom::from(AtomEnum::STRING) {
        return bytes.iter().map(|&b| char::from(b)).collect();
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_words_exceed_the_cap() {
        assert!(TEXT_WORDS as usize * 4 > MAX_TEXT);
    }

    #[test]
    fn decodes_latin1_and_utf8() {
        let string = Atom::from(AtomEnum::STRING);
        assert_eq!(decode(string, vec![b'c', 0xe9]), "cé");
        assert_eq!(decode(0, "cé ✓".as_bytes().to_vec()), "cé ✓");
        assert_eq!(decode(0, vec![b'a', 0xff]), "a\u{fffd}");
    }
}
