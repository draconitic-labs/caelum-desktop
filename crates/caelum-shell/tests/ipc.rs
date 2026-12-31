//! The compositor connection as wisp's event loop drives it: connect and
//! subscribe, deliver events, send queued requests, notice the compositor
//! going away and reconnect after the back-off.

use caelum_ipc::{Event, Request, encode};
use caelum_shell::Msg;
use caelum_shell::ipc::{IpcSource, Outbox};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wisp::ext::LoopSource;

const POLLIN: i16 = 1;
const POLLHUP: i16 = 0x10;
/// The longest wait on the fake compositor's socket.
const BOUND: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum Got {
    Events(Vec<Event>),
    Down,
}

fn source(path: &std::path::Path) -> (IpcSource, Outbox, Rc<RefCell<Vec<Got>>>) {
    let outbox = Outbox::default();
    let got = Rc::new(RefCell::new(Vec::new()));
    let g = got.clone();
    let src = IpcSource::new(path.to_owned(), outbox.clone(), move |m| {
        g.borrow_mut().push(match m {
            Msg::Ipc(events) => Got::Events(events),
            Msg::IpcDown => Got::Down,
            _ => panic!("unexpected message"),
        })
    });
    (src, outbox, got)
}

/// One turn of the loop with `revents` reported for the source's descriptor.
fn turn(src: &mut IpcSource, revents: i16) -> Option<Duration> {
    let mut fds = Vec::new();
    let limit = src.prepare(&mut fds);
    for f in &mut fds {
        f.revents = revents & (f.events | POLLHUP);
    }
    src.dispatch(&fds);
    limit
}

#[test]
fn events_flow_requests_go_out_and_a_lost_compositor_is_reconnected() {
    // A long Cargo target path can exceed the Unix socket path limit, so the
    // socket lives in a short private directory removed when the test ends.
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("comp.sock");
    let (mut src, outbox, got) = source(&path);

    // No compositor yet: the shell is told once and the source backs off.
    let limit = turn(&mut src, 0);
    assert_eq!(*got.borrow(), vec![Got::Down]);
    assert!(limit.is_some_and(|d| d > Duration::ZERO));

    let listener = UnixListener::bind(&path).unwrap();
    // Accepted only once the source reports itself connected: at once, or
    // the test fails instead of waiting.
    listener.set_nonblocking(true).unwrap();
    std::thread::sleep(limit.unwrap());
    let mut fds = Vec::new();
    assert_eq!(src.prepare(&mut fds), None, "connected: no time limit");
    assert_eq!(fds.len(), 1, "waits on the connection");
    let (server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(BOUND)).unwrap();
    let mut lines = BufReader::new(server.try_clone().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains("\"subscribe\""));

    (&server)
        .write_all(&encode(&Event::ActiveWindow { id: Some(3) }))
        .unwrap();
    turn(&mut src, POLLIN);
    assert_eq!(
        got.borrow().last(),
        Some(&Got::Events(vec![Event::ActiveWindow { id: Some(3) }]))
    );

    outbox
        .borrow_mut()
        .push_back(Request::ActivateWindow { id: 3 });
    turn(&mut src, 0);
    assert!(
        lines
            .next()
            .unwrap()
            .unwrap()
            .contains("\"activate_window\"")
    );
    assert!(outbox.borrow().is_empty());

    // The compositor goes away, then comes back.
    drop((server, lines));
    turn(&mut src, POLLIN | POLLHUP);
    assert_eq!(got.borrow().last(), Some(&Got::Down));
    let start = Instant::now();
    loop {
        let mut fds = Vec::new();
        if src.prepare(&mut fds).is_none() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "reconnects after the back-off"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(BOUND)).unwrap();
    let mut lines = BufReader::new(server).lines();
    assert!(
        lines.next().unwrap().unwrap().contains("\"subscribe\""),
        "subscribes again"
    );
    drop(listener);
    std::fs::remove_file(&path).unwrap();
}
