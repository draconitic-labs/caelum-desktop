//! The shell's connection to the compositor, waited on inside wisp's event
//! loop ([`wisp::ext::add_loop_source`]): no thread, no polling. Events
//! arrive as one [`Msg::Ipc`] per read; requests queued in the [`Outbox`]
//! go out before the loop next sleeps. When the compositor is not there
//! (or goes away) the source retries with a growing back-off and the shell
//! gets [`Msg::IpcDown`].

use crate::widget::Msg;
use caelum_ipc::{Event, LineBuffer, Request, encode};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wisp::ext::{LoopSource, PollFd};

const POLLIN: i16 = 0x1;
const POLLOUT: i16 = 0x4;
const POLLERR: i16 = 0x8;
const POLLHUP: i16 = 0x10;

/// Requests waiting to be sent, shared by the app and the loop source on
/// the UI thread.
pub type Outbox = Rc<RefCell<VecDeque<Request>>>;

/// One connection: a non-blocking stream, its partial input line and its
/// unsent output.
pub struct Connection {
    stream: UnixStream,
    lines: LineBuffer,
    out: Vec<u8>,
}

impl Connection {
    /// Wraps a connected stream and queues the subscription.
    pub fn new(stream: UnixStream) -> io::Result<Connection> {
        stream.set_nonblocking(true)?;
        let mut c = Connection {
            stream,
            lines: LineBuffer::default(),
            out: Vec::new(),
        };
        c.queue(&Request::Subscribe {
            client: "caelum-shell".into(),
            version: caelum_ipc::PROTOCOL_VERSION,
        });
        Ok(c)
    }

    pub fn queue(&mut self, req: &Request) {
        self.out.extend_from_slice(&encode(req));
    }

    pub fn wants_write(&self) -> bool {
        !self.out.is_empty()
    }

    /// Writes as much queued output as the socket takes.
    pub fn flush(&mut self) -> io::Result<()> {
        while !self.out.is_empty() {
            match self.stream.write(&self.out) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => drop(self.out.drain(..n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Reads everything available and returns the complete events.
    /// `UnexpectedEof` when the compositor closed the connection.
    pub fn read(&mut self) -> io::Result<Vec<Event>> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.lines.push(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if self.lines.overflowed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC line too long",
            ));
        }
        let mut out = Vec::new();
        while let Some(msg) = self.lines.pop::<Event>() {
            // An event from a newer compositor that this shell does not know is skipped.
            if let Ok(ev) = msg {
                out.push(ev);
            }
        }
        Ok(out)
    }
}

/// The loop source: connects, reconnects, reads and writes.
pub struct IpcSource {
    path: PathBuf,
    conn: Option<Connection>,
    outbox: Outbox,
    sink: Box<dyn FnMut(Msg)>,
    retry_at: Instant,
    backoff: Duration,
    told_down: bool,
}

const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

impl IpcSource {
    /// A source for the socket at `path`, delivering messages to `sink`
    /// (normally a [`wisp::Proxy`]).
    pub fn new(path: PathBuf, outbox: Outbox, sink: impl FnMut(Msg) + 'static) -> IpcSource {
        IpcSource {
            path,
            conn: None,
            outbox,
            sink: Box::new(sink),
            retry_at: Instant::now(),
            backoff: FIRST_BACKOFF,
            told_down: false,
        }
    }

    fn down(&mut self) {
        self.conn = None;
        self.retry_at = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
        if !self.told_down {
            self.told_down = true;
            (self.sink)(Msg::IpcDown);
        }
    }

    fn try_connect(&mut self) {
        match UnixStream::connect(&self.path).and_then(Connection::new) {
            Ok(c) => {
                self.conn = Some(c);
                self.backoff = FIRST_BACKOFF;
                self.told_down = false;
            }
            Err(_) => self.down(),
        }
    }
}

impl LoopSource for IpcSource {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        if self.conn.is_none() {
            let now = Instant::now();
            if now < self.retry_at {
                // Requests made while disconnected are dropped: they refer
                // to windows and desktops of a compositor that is gone.
                self.outbox.borrow_mut().clear();
                return Some(self.retry_at - now);
            }
            self.try_connect();
        }
        let Some(conn) = self.conn.as_mut() else {
            self.outbox.borrow_mut().clear();
            return Some(self.retry_at.saturating_duration_since(Instant::now()));
        };
        for req in self.outbox.borrow_mut().drain(..) {
            conn.queue(&req);
        }
        if conn.flush().is_err() {
            self.down();
            return Some(self.backoff);
        }
        let events = POLLIN | if conn.wants_write() { POLLOUT } else { 0 };
        fds.push(PollFd {
            fd: conn.stream.as_raw_fd(),
            events,
            revents: 0,
        });
        None
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        let (Some(conn), Some(fd)) = (self.conn.as_mut(), fds.first()) else {
            return;
        };
        let mut failed = false;
        if fd.revents & POLLOUT != 0 {
            failed |= conn.flush().is_err();
        }
        if fd.revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            match conn.read() {
                Ok(events) if events.is_empty() => {}
                Ok(events) => (self.sink)(Msg::Ipc(events)),
                Err(_) => failed = true,
            }
        }
        if failed {
            self.down();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn subscribes_then_reads_whole_events_across_partial_writes() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(crate::test_support::BOUND))
            .unwrap();
        let mut c = Connection::new(ours).unwrap();
        c.queue(&Request::SwitchDesktop { index: 1 });
        c.flush().unwrap();
        let mut lines = io::BufReader::new(theirs.try_clone().unwrap()).lines();
        assert!(lines.next().unwrap().unwrap().contains("\"subscribe\""));
        assert!(
            lines
                .next()
                .unwrap()
                .unwrap()
                .contains("\"switch_desktop\"")
        );

        let line = encode(&Event::ShowDesktopChanged { shown: true });
        let (a, b) = line.split_at(5);
        theirs.write_all(a).unwrap();
        assert_eq!(c.read().unwrap(), vec![], "half a line is held back");
        theirs.write_all(b).unwrap();
        theirs
            .write_all(&encode(&Event::Locked { locked: false }))
            .unwrap();
        assert_eq!(
            c.read().unwrap(),
            vec![
                Event::ShowDesktopChanged { shown: true },
                Event::Locked { locked: false }
            ]
        );
        drop((theirs, lines));
        assert_eq!(c.read().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}
