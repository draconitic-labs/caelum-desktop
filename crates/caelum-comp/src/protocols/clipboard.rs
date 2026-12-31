//! Clipboard control and the clipboard bridge to IPC: wlr and ext
//! data-control (clipboard managers, `wl-copy`/`wl-paste`),
//! `Event::Clipboard { text }` when the selection holds text, and
//! `Request::SetClipboard` as a compositor-owned selection.
//!
//! The clipboard outlives the app it came from: what was read of the last
//! selection ([`Held`]: its text, and a file manager's list of files) is
//! the compositor's own selection once its owner goes away or clears it,
//! as Klipper's "prevent empty clipboard" does in Plasma.
//!
//! The read path never blocks the event loop: the source
//! writes into a nonblocking pipe that the loop reads as it becomes
//! readable. It runs only while an IPC client subscribes, only for text,
//! never for the compositor's own selection, and not for selections a
//! password manager marks secret (`x-kde-passwordManagerHint`, as Klipper
//! honours it). A newer selection cancels a read in flight; a read stops
//! at [`MAX_TEXT`] bytes or after [`STALL`] without data. Writes of the
//! compositor's own selection to readers work the same way in reverse.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, Mode, PostAction, RegistrationToken};
use smithay::wayland::selection::data_device::{
    request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::selection::{SelectionSource, SelectionTarget};
use smithay::{delegate_data_control, delegate_ext_data_control};

use crate::state::State;

/// Text mime types, most specific first.
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];
/// What else of a selection outlives its owner: copied files (KDE's and
/// GTK's file managers, with their cut mark) and formatted text.
const KEPT_MIMES: [&str; 5] = [
    "text/uri-list",
    "application/x-kde4-urilist",
    "application/x-kde-cutselection",
    "x-special/gnome-copied-files",
    "text/html",
];
/// Offered by password managers for secret entries; such selections are
/// not read into the history.
const SECRET_HINT: &str = "x-kde-passwordManagerHint";
/// The most text read into one `Event::Clipboard`.
pub const MAX_TEXT: usize = 1 << 20;
/// A transfer that makes no progress for this long is abandoned.
pub(super) const STALL: Duration = Duration::from_secs(2);

/// The data of a selection: its text, offered as every one of
/// [`TEXT_MIMES`], and its [`KEPT_MIMES`].
#[derive(Debug, Default)]
pub struct Held {
    text: Vec<u8>,
    other: Vec<(String, Vec<u8>)>,
}

impl Held {
    fn mimes(&self) -> Vec<String> {
        let text = match self.text.is_empty() {
            true => &[][..],
            false => &TEXT_MIMES[..],
        };
        let other = self.other.iter().map(|(m, _)| m.clone());
        text.iter().map(|m| (*m).to_owned()).chain(other).collect()
    }

    fn data(&self, mime: &str) -> &[u8] {
        let other = self.other.iter().find(|(m, _)| m == mime);
        other.map_or(&self.text, |(_, d)| d)
    }
}

/// The selection's user data: what a compositor-owned selection holds.
pub type Offer = Arc<Held>;

/// What happens after the dispatch in which the selection changed.
#[derive(Debug)]
pub(super) enum Pending {
    /// A Wayland client's is read, in these mime types.
    Client(Vec<String>),
    /// An X11 client's text is read (`clipboard_x11.rs`).
    X11,
    /// It was cleared: what was held of it comes back.
    Cleared,
}

/// A pipe transfer in flight: its fd source and its stall timer.
#[derive(Debug)]
struct Transfer {
    io: RegistrationToken,
    stall: Option<RegistrationToken>,
}

#[derive(Debug)]
pub struct Clipboard {
    pub wlr: smithay::wayland::selection::wlr_data_control::DataControlState,
    pub ext: smithay::wayland::selection::ext_data_control::DataControlState,
    /// A client set or cleared the clipboard during this dispatch: acted
    /// on once Smithay has stored it, after the dispatch.
    pending: Option<Pending>,
    /// The read of the current selection, if one is in flight, the mime
    /// types to read after it, and what was read so far.
    reading: Option<Transfer>,
    unread: Vec<String>,
    read: Held,
    /// The last selection read, which outlives its owner.
    held: Option<Offer>,
    /// The selection was cleared while it was being read: what comes of the
    /// read is offered at its end (an app that copies and quits).
    cleared: bool,
    next_write: u64,
    /// Writes of the compositor's selection in flight, by id.
    writing: Vec<(u64, Transfer)>,
    /// Text of X11 clients' selections.
    pub(super) x11: super::clipboard_x11::X11Clipboard,
}

impl Clipboard {
    pub fn new(
        dh: &smithay::reexports::wayland_server::DisplayHandle,
        primary: &smithay::wayland::selection::primary_selection::PrimarySelectionState,
    ) -> Clipboard {
        use smithay::wayland::selection::{ext_data_control, wlr_data_control};
        Clipboard {
            wlr: wlr_data_control::DataControlState::new::<State, _>(
                dh,
                Some(primary),
                super::simple::unsandboxed,
            ),
            ext: ext_data_control::DataControlState::new::<State, _>(
                dh,
                Some(primary),
                super::simple::unsandboxed,
            ),
            pending: None,
            reading: None,
            unread: Vec::new(),
            read: Held::default(),
            held: None,
            cleared: false,
            next_write: 0,
            writing: Vec::new(),
            x11: Default::default(),
        }
    }
}

impl smithay::wayland::selection::wlr_data_control::DataControlHandler for State {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::wlr_data_control::DataControlState {
        &mut self.protocols.clipboard.wlr
    }
}
delegate_data_control!(State);

impl smithay::wayland::selection::ext_data_control::DataControlHandler for State {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::ext_data_control::DataControlState {
        &mut self.protocols.clipboard.ext
    }
}
delegate_ext_data_control!(State);

/// The mime types to read from a source: its best text, first, then its
/// [`KEPT_MIMES`]; none of one marked secret.
fn kept_mimes(mimes: &[String]) -> Vec<String> {
    let offered = |t: &&str| mimes.iter().any(|m| m == t);
    if offered(&SECRET_HINT) {
        return Vec::new();
    }
    let text = TEXT_MIMES.into_iter().find(offered);
    let other = KEPT_MIMES.into_iter().filter(offered);
    text.into_iter().chain(other).map(str::to_owned).collect()
}

/// A nonblocking, close-on-exec pipe: (read end, write end).
pub(super) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and are owned only here.
    Ok(unsafe {
        use std::os::fd::FromRawFd;
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    })
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    // SAFETY: fcntl on a descriptor this function borrows.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags < 0 || libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

impl State {
    /// Hook (seat.rs `SelectionHandler::new_selection`): a client set a
    /// selection. Smithay stores it after this returns, so the read starts
    /// after the dispatch (several changes in one dispatch read once).
    pub fn clipboard_new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let pending = match source {
            Some(s) => Pending::Client(kept_mimes(&s.mime_types())),
            None => Pending::Cleared,
        };
        self.clipboard_selection_changed(pending);
    }

    /// The clipboard changed: reads of the old one stop, `pending` runs
    /// after the dispatch.
    pub(super) fn clipboard_selection_changed(&mut self, pending: Pending) {
        if !matches!(pending, Pending::Cleared) {
            self.clipboard_cancel_read();
        }
        self.protocols.clipboard.pending = Some(pending);
    }

    /// Hook (after dispatch): starts the pending read, if anyone listens,
    /// or offers what was held of a selection that is gone.
    pub fn clipboard_after_dispatch(&mut self) {
        let Some(pending) = self.protocols.clipboard.pending.take() else {
            return;
        };
        match pending {
            Pending::Cleared => {
                self.protocols.clipboard.cleared = true;
                if self.protocols.clipboard.reading.is_none() {
                    self.clipboard_come_back();
                }
            }
            _ if !self.ipc_has_subscribers() => {}
            Pending::Client(mimes) => {
                self.protocols.clipboard.unread = mimes;
                self.clipboard_read_next();
            }
            Pending::X11 => self.clipboard_x11_request(),
        }
    }

    /// Offers what is held of a selection that was cleared.
    fn clipboard_come_back(&mut self) {
        let c = &mut self.protocols.clipboard;
        if std::mem::take(&mut c.cleared)
            && let Some(held) = c.held.clone()
        {
            self.clipboard_offer(held);
        }
    }

    /// The compositor's own selection, for Wayland and X11 clients.
    fn clipboard_offer(&mut self, held: Offer) {
        let mimes = held.mimes();
        self.wm_xwayland_offer(SelectionTarget::Clipboard, Some(mimes.clone()));
        set_data_device_selection::<State>(&self.display_handle, &self.seat, mimes, held);
    }

    /// Reads the next mime type of the selection; after the last, what was
    /// read is what outlives the selection's owner.
    fn clipboard_read_next(&mut self) {
        while !self.protocols.clipboard.unread.is_empty() {
            let mime = self.protocols.clipboard.unread.remove(0);
            match self.clipboard_start_read(mime) {
                Ok(()) => return,
                Err(e) => tracing::debug!("reading the clipboard: {e}"),
            }
        }
        let read = std::mem::take(&mut self.protocols.clipboard.read);
        if !read.text.is_empty() || !read.other.is_empty() {
            self.protocols.clipboard.held = Some(Arc::new(read));
        }
        self.clipboard_come_back();
    }

    /// `text` is what outlives the clipboard's owner (an X11 client's).
    pub(super) fn clipboard_hold_text(&mut self, text: &str) {
        self.protocols.clipboard.held = Some(Arc::new(Held {
            text: text.as_bytes().to_vec(),
            other: Vec::new(),
        }));
    }

    fn clipboard_cancel_read(&mut self) {
        if let Some(t) = self.protocols.clipboard.reading.take() {
            self.remove_transfer(t);
        }
        self.protocols.clipboard.unread.clear();
        self.protocols.clipboard.read = Held::default();
        self.protocols.clipboard.cleared = false;
        self.protocols.clipboard.x11.cancel();
    }

    fn remove_transfer(&self, t: Transfer) {
        self.loop_handle.remove(t.io);
        if let Some(s) = t.stall {
            self.loop_handle.remove(s);
        }
    }

    fn clipboard_start_read(&mut self, mime: String) -> Result<(), String> {
        let (rx, tx) = pipe().map_err(|e| format!("pipe: {e}"))?;
        request_data_device_client_selection::<State>(&self.seat, mime.clone(), tx)
            .map_err(|e| e.to_string())?;
        let mut text = Vec::new();
        let io = self
            .loop_handle
            .insert_source(
                Generic::new(File::from(rx), Interest::READ, Mode::Level),
                move |_, file, state| {
                    let mut f: &File = file;
                    let mut chunk = [0u8; 64 * 1024];
                    loop {
                        match f.read(&mut chunk) {
                            Ok(0) => {
                                state.clipboard_read_done(&mime, std::mem::take(&mut text));
                                return Ok(PostAction::Remove);
                            }
                            Ok(n) if text.len() + n > MAX_TEXT => {
                                tracing::debug!("clipboard text over {MAX_TEXT} bytes: not sent");
                                state.clipboard_read_done(&mime, Vec::new());
                                return Ok(PostAction::Remove);
                            }
                            Ok(n) => text.extend_from_slice(&chunk[..n]),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                state.clipboard_rearm_stall();
                                return Ok(PostAction::Continue);
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(e) => {
                                tracing::debug!("clipboard read: {e}");
                                state.clipboard_read_done(&mime, Vec::new());
                                return Ok(PostAction::Remove);
                            }
                        }
                    }
                },
            )
            .map_err(|e| format!("clipboard source: {e}"))?;
        self.protocols.clipboard.reading = Some(Transfer { io, stall: None });
        self.clipboard_rearm_stall();
        Ok(())
    }

    /// (Re)arms the stall timer of the read in flight.
    fn clipboard_rearm_stall(&mut self) {
        let Some(t) = self.protocols.clipboard.reading.as_mut() else {
            return;
        };
        if let Some(s) = t.stall.take() {
            self.loop_handle.remove(s);
        }
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(STALL), |_, _, state| {
                if let Some(t) = state.protocols.clipboard.reading.as_mut() {
                    t.stall = None;
                }
                tracing::debug!("clipboard source stalled; read abandoned");
                let cleared = state.protocols.clipboard.cleared;
                state.clipboard_cancel_read();
                state.protocols.clipboard.cleared = cleared;
                state.clipboard_come_back();
                TimeoutAction::Drop
            });
        if let Some(t) = self.protocols.clipboard.reading.as_mut() {
            t.stall = token.ok();
        }
    }

    /// The read of `mime` finished (its fd source removes itself): text is
    /// sent, and the next mime type is read.
    fn clipboard_read_done(&mut self, mime: &str, data: Vec<u8>) {
        if let Some(t) = self.protocols.clipboard.reading.take()
            && let Some(s) = t.stall
        {
            self.loop_handle.remove(s);
        }
        if TEXT_MIMES.contains(&mime) {
            // Text too long to hold: the text before it does not come back
            // in its place.
            self.protocols.clipboard.held = None;
            if !data.is_empty() {
                let text = String::from_utf8_lossy(&data).into_owned();
                self.protocols.clipboard.read.text = data;
                self.ipc_broadcast(&caelum_ipc::Event::Clipboard { text });
            }
        } else if !data.is_empty() {
            let read = &mut self.protocols.clipboard.read;
            read.other.push((mime.to_owned(), data));
        }
        self.clipboard_read_next();
    }

    /// `Request::SetClipboard`: the compositor offers `text` as the
    /// clipboard (restoring a history entry). Its subscribers hear it back as
    /// `Event::Clipboard`, as for any text selection.
    pub fn set_clipboard_text(&mut self, text: String) {
        self.clipboard_cancel_read();
        self.protocols.clipboard.pending = None;
        self.clipboard_hold_text(&text);
        if let Some(held) = self.protocols.clipboard.held.clone() {
            self.clipboard_offer(held);
        }
        self.ipc_broadcast(&caelum_ipc::Event::Clipboard { text });
    }

    /// Hook (seat.rs `SelectionHandler::send_selection`): a client reads
    /// the compositor's selection as `mime`; write it without blocking.
    pub fn clipboard_send(
        &mut self,
        ty: SelectionTarget,
        mime: String,
        fd: OwnedFd,
        offer: &Offer,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        if let Err(e) = set_nonblocking(&fd) {
            tracing::debug!("clipboard write: {e}");
            return;
        }
        let id = self.protocols.clipboard.next_write;
        self.protocols.clipboard.next_write += 1;
        let offer = offer.clone();
        let mut off = 0usize;
        let res = self.loop_handle.insert_source(
            Generic::new(File::from(fd), Interest::WRITE, Mode::Level),
            move |_, file, state| {
                let mut f: &File = file;
                let bytes = offer.data(&mime);
                while off < bytes.len() {
                    match f.write(&bytes[off..]) {
                        Ok(n) => off += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            state.clipboard_rearm_write_stall(id);
                            return Ok(PostAction::Continue);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                state.clipboard_write_done(id);
                Ok(PostAction::Remove)
            },
        );
        match res {
            Ok(io) => {
                self.protocols
                    .clipboard
                    .writing
                    .push((id, Transfer { io, stall: None }));
                self.clipboard_rearm_write_stall(id);
            }
            Err(e) => tracing::debug!("clipboard write source: {e}"),
        }
    }

    fn clipboard_rearm_write_stall(&mut self, id: u64) {
        let Some((_, t)) = self
            .protocols
            .clipboard
            .writing
            .iter_mut()
            .find(|(i, _)| *i == id)
        else {
            return;
        };
        if let Some(s) = t.stall.take() {
            self.loop_handle.remove(s);
        }
        let token =
            self.loop_handle
                .insert_source(Timer::from_duration(STALL), move |_, _, state| {
                    let w = &mut state.protocols.clipboard.writing;
                    if let Some(pos) = w.iter().position(|(i, _)| *i == id) {
                        let (_, mut t) = w.remove(pos);
                        t.stall = None;
                        state.remove_transfer(t);
                    }
                    TimeoutAction::Drop
                });
        if let Some((_, t)) = self
            .protocols
            .clipboard
            .writing
            .iter_mut()
            .find(|(i, _)| *i == id)
        {
            t.stall = token.ok();
        }
    }

    /// A write finished (its fd source removes itself).
    fn clipboard_write_done(&mut self, id: u64) {
        let w = &mut self.protocols.clipboard.writing;
        if let Some(pos) = w.iter().position(|(i, _)| *i == id) {
            let (_, t) = w.remove(pos);
            if let Some(s) = t.stall {
                self.loop_handle.remove(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_text_and_skips_secrets() {
        let m = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let kept = |v: &[&str]| kept_mimes(&m(v));
        assert_eq!(
            kept(&["image/png", "text/plain", "UTF8_STRING"]),
            ["UTF8_STRING"]
        );
        assert_eq!(
            kept(&[
                "text/html",
                "text/plain",
                "text/plain;charset=utf-8",
                "text/uri-list"
            ]),
            ["text/plain;charset=utf-8", "text/uri-list", "text/html"]
        );
        assert!(kept(&["image/png"]).is_empty());
        assert!(kept(&["text/plain", "text/uri-list", SECRET_HINT]).is_empty());
    }

    #[test]
    fn held_data_is_offered_as_it_came() {
        let files = Held {
            text: b"/tmp/a".to_vec(),
            other: vec![("text/uri-list".into(), b"file:///tmp/a\r\n".to_vec())],
        };
        assert_eq!(files.mimes().len(), TEXT_MIMES.len() + 1);
        assert_eq!(files.data("text/uri-list"), b"file:///tmp/a\r\n");
        assert_eq!(files.data("UTF8_STRING"), b"/tmp/a");
        assert!(Held::default().mimes().is_empty());
    }
}
