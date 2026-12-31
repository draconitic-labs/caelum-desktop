//! An X11 drag-and-drop (XDND 5) test client for the Xwayland DnD tests.
//!
//! ```text
//! DISPLAY=:N xdnd source TEXT [SECONDS]   a window that drags TEXT out
//! DISPLAY=:N xdnd target [SECONDS] [--vanish]
//!                                         a window that takes one drop
//!                                         (`--vanish`: exits once it has the
//!                                         data, without XdndFinished, as a
//!                                         crashing app does)
//! ```
//!
//! Prints `at X Y W H` (root coordinates, again whenever the window moves),
//! then as they happen. Target: `enter TYPE…`, `position X Y`, `leave`,
//! `drop TYPE: TEXT`. Source: `over WINDOW`, `status accept|reject`,
//! `send TYPE`, `finished accepted|rejected`, `no drop`. The source offers
//! `text/uri-list`, `UTF8_STRING` and `text/plain`; the target takes the
//! first of those offered. Exits after a drop, `finished` or `no drop`.
//! With `XDND_TRACE` set, prints each client message it gets on stderr.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct Atoms {
    aware: Atom,
    enter: Atom,
    position: Atom,
    status: Atom,
    leave: Atom,
    drop: Atom,
    finished: Atom,
    selection: Atom,
    type_list: Atom,
    copy: Atom,
    proxy: Atom,
    prop: Atom,
    /// What the source offers and the target takes, in preference order.
    types: [Atom; 3],
}

fn atom(c: &RustConnection, name: &str) -> Result<Atom, String> {
    Ok(c.intern_atom(false, name.as_bytes())
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom)
}

fn name(c: &RustConnection, a: Atom) -> String {
    c.get_atom_name(a)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.name).into_owned())
        .unwrap_or_else(|| a.to_string())
}

fn send(
    c: &RustConnection,
    to: Window,
    window: Window,
    ty: Atom,
    data: [u32; 5],
) -> Result<(), String> {
    c.send_event(
        false,
        to,
        EventMask::NO_EVENT,
        ClientMessageEvent::new(32, window, ty, data),
    )
    .map_err(|e| e.to_string())?;
    c.flush().map_err(|e| e.to_string())
}

fn prop32(c: &RustConnection, w: Window, p: Atom) -> Option<Vec<u32>> {
    let reply = c
        .get_property(false, w, p, AtomEnum::ANY, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value32()?.collect())
}

/// The XDND-aware window under the root position, and where its messages
/// go (its `XdndProxy`, if it names one). Descends from the root's child as
/// GTK and Qt do: the window manager puts each client window in a frame.
fn target_at(
    c: &RustConnection,
    root: Window,
    a: &Atoms,
    x: i16,
    y: i16,
) -> Option<(Window, Window)> {
    let mut parent = root;
    loop {
        let child = c
            .translate_coordinates(root, parent, x, y)
            .ok()?
            .reply()
            .ok()?
            .child;
        if child == x11rb::NONE {
            return None;
        }
        let proxy = prop32(c, child, a.proxy)
            .and_then(|v| v.first().copied())
            .filter(|&p| prop32(c, p, a.proxy).and_then(|v| v.first().copied()) == Some(p));
        let to = proxy.unwrap_or(child);
        if prop32(c, to, a.aware)
            .and_then(|v| v.first().copied())
            .is_some_and(|v| v >= 3)
        {
            return Some((child, to));
        }
        parent = child;
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: xdnd source TEXT [SECONDS] | xdnd target [SECONDS] [--vanish]";
    let (text, rest) = match args.first().map(String::as_str) {
        Some("source") => (Some(args.get(1).ok_or(usage)?.clone()), &args[2..]),
        Some("target") => (None, &args[1..]),
        _ => return Err(usage.into()),
    };
    let secs: u64 = rest.iter().find_map(|s| s.parse().ok()).unwrap_or(20);
    let vanish = rest.iter().any(|s| s == "--vanish");
    let e = |e: x11rb::errors::ConnectionError| e.to_string();
    // A round trip, so the server has processed the last message before the
    // process exits (it drops the unread requests of a client it cannot
    // write to).
    let sync = |c: &RustConnection| -> Result<(), String> {
        c.get_input_focus()
            .map_err(e)?
            .reply()
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let (c, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = c.setup().roots[screen].root;
    let a = Atoms {
        aware: atom(&c, "XdndAware")?,
        enter: atom(&c, "XdndEnter")?,
        position: atom(&c, "XdndPosition")?,
        status: atom(&c, "XdndStatus")?,
        leave: atom(&c, "XdndLeave")?,
        drop: atom(&c, "XdndDrop")?,
        finished: atom(&c, "XdndFinished")?,
        selection: atom(&c, "XdndSelection")?,
        type_list: atom(&c, "XdndTypeList")?,
        copy: atom(&c, "XdndActionCopy")?,
        proxy: atom(&c, "XdndProxy")?,
        prop: atom(&c, "CAELUM_XDND")?,
        types: [
            atom(&c, "text/uri-list")?,
            atom(&c, "UTF8_STRING")?,
            atom(&c, "text/plain")?,
        ],
    };
    let win = c.generate_id().map_err(|e| e.to_string())?;
    let colour = if text.is_some() { 0x2060c0 } else { 0x30a050 };
    c.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        root,
        0,
        0,
        240,
        160,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(colour).event_mask(
            EventMask::STRUCTURE_NOTIFY
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::PROPERTY_CHANGE,
        ),
    )
    .map_err(e)?;
    let title = if text.is_some() {
        "xdnd source"
    } else {
        "xdnd target"
    };
    c.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .map_err(e)?;
    if text.is_none() {
        c.change_property32(PropMode::REPLACE, win, a.aware, AtomEnum::ATOM, &[5])
            .map_err(e)?;
    }
    c.map_window(win).map_err(e)?;
    c.flush().map_err(e)?;

    let mut at = None;
    // Target: the source window and the type to ask for.
    let mut from: Option<(Window, Option<Atom>)> = None;
    // Source: the window under the pointer (and where its messages go),
    // whether it accepts, a position awaiting its status, a position to
    // send after it.
    let mut over: Option<(Window, Window)> = None;
    let mut accepted = false;
    let mut awaiting = false;
    let mut next: Option<(i16, i16, u32)> = None;
    let mut dragging = false;
    let trace = std::env::var_os("XDND_TRACE").is_some();
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let Some(ev) = c.poll_for_event().map_err(e)? else {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        if trace && let Event::ClientMessage(m) = &ev {
            eprintln!(
                "got {} {:?} on {}",
                name(&c, m.type_),
                m.data.as_data32(),
                m.window
            );
        }
        match ev {
            Event::MapNotify(_) | Event::ConfigureNotify(_) => {
                let t = c.translate_coordinates(win, root, 0, 0).map_err(e)?.reply();
                let g = c.get_geometry(win).map_err(e)?.reply();
                if let (Ok(t), Ok(g)) = (t, g) {
                    let now = (t.dst_x, t.dst_y, g.width, g.height);
                    if at != Some(now) {
                        println!("at {} {} {} {}", now.0, now.1, now.2, now.3);
                        at = Some(now);
                    }
                }
            }
            // Target side.
            Event::ClientMessage(m) if text.is_none() => {
                let d = m.data.as_data32();
                if m.type_ == a.enter {
                    let offered = if d[1] & 1 != 0 {
                        prop32(&c, d[0], a.type_list).unwrap_or_default()
                    } else {
                        d[2..5]
                            .iter()
                            .copied()
                            .filter(|&t| t != x11rb::NONE)
                            .collect()
                    };
                    let names: Vec<String> = offered.iter().map(|&t| name(&c, t)).collect();
                    println!("enter {}", names.join(" "));
                    let pick = a.types.iter().copied().find(|t| offered.contains(t));
                    from = Some((d[0], pick));
                } else if m.type_ == a.position {
                    let (x, y) = ((d[2] >> 16) as i16, (d[2] & 0xffff) as i16);
                    println!("position {x} {y}");
                    let ok = from.is_some_and(|(_, t)| t.is_some());
                    let action = if ok { a.copy } else { x11rb::NONE };
                    send(
                        &c,
                        d[0],
                        d[0],
                        a.status,
                        [win, u32::from(ok) | 2, 0, 0, action],
                    )?;
                } else if m.type_ == a.leave {
                    println!("leave");
                    from = None;
                } else if m.type_ == a.drop {
                    match from {
                        Some((_, Some(t))) => {
                            c.convert_selection(win, a.selection, t, a.prop, d[2])
                                .map_err(e)?;
                            c.flush().map_err(e)?;
                        }
                        _ => {
                            println!("drop: nothing to take");
                            send(&c, d[0], d[0], a.finished, [win, 0, 0, 0, 0])?;
                            return sync(&c);
                        }
                    }
                }
            }
            Event::SelectionNotify(n) if text.is_none() => {
                let Some((src, Some(t))) = from else { continue };
                let ok = n.property != x11rb::NONE;
                if ok {
                    let v = c
                        .get_property(true, win, a.prop, AtomEnum::ANY, 0, 1 << 20)
                        .map_err(e)?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    println!(
                        "drop {}: {}",
                        name(&c, t),
                        String::from_utf8_lossy(&v.value)
                    );
                } else {
                    println!("drop {}: refused", name(&c, t));
                }
                if vanish {
                    println!("vanish");
                    return Ok(());
                }
                let action = if ok { a.copy } else { x11rb::NONE };
                send(&c, src, src, a.finished, [win, u32::from(ok), action, 0, 0])?;
                return sync(&c);
            }
            // Source side.
            Event::ButtonPress(b) if text.is_some() && b.detail == 1 => {
                c.set_selection_owner(win, a.selection, b.time).map_err(e)?;
                c.flush().map_err(e)?;
                dragging = true;
            }
            Event::MotionNotify(m) if dragging => {
                let hit = target_at(&c, root, &a, m.root_x, m.root_y).filter(|&(w, _)| w != win);
                if hit.map(|h| h.0) != over.map(|o| o.0) {
                    if let Some((w, to)) = over {
                        send(&c, to, w, a.leave, [win, 0, 0, 0, 0])?;
                    }
                    over = hit;
                    accepted = false;
                    awaiting = false;
                    next = None;
                    if let Some((w, to)) = over {
                        println!("over {w}");
                        let [t0, t1, t2] = a.types;
                        send(&c, to, w, a.enter, [win, 5 << 24, t0, t1, t2])?;
                    }
                }
                if let Some((w, to)) = over {
                    if awaiting {
                        next = Some((m.root_x, m.root_y, m.time));
                    } else {
                        let xy = ((m.root_x as u32) << 16) | (m.root_y as u16 as u32);
                        send(&c, to, w, a.position, [win, 0, xy, m.time, a.copy])?;
                        awaiting = true;
                    }
                }
            }
            Event::ClientMessage(m) if text.is_some() => {
                let d = m.data.as_data32();
                if m.type_ == a.status && over.is_some_and(|(w, _)| w == d[0]) {
                    let now = d[1] & 1 != 0;
                    if now != accepted {
                        println!("status {}", if now { "accept" } else { "reject" });
                    }
                    accepted = now;
                    awaiting = false;
                    if let (Some((x, y, t)), Some((w, to))) = (next.take(), over) {
                        let xy = ((x as u32) << 16) | (y as u16 as u32);
                        send(&c, to, w, a.position, [win, 0, xy, t, a.copy])?;
                        awaiting = true;
                    }
                } else if m.type_ == a.finished {
                    println!(
                        "finished {}",
                        if d[1] & 1 != 0 {
                            "accepted"
                        } else {
                            "rejected"
                        }
                    );
                    return Ok(());
                }
            }
            Event::ButtonRelease(b) if dragging && b.detail == 1 => {
                dragging = false;
                match over {
                    Some((w, to)) if accepted => {
                        send(&c, to, w, a.drop, [win, 0, b.time, 0, 0])?;
                    }
                    Some((w, to)) => {
                        send(&c, to, w, a.leave, [win, 0, 0, 0, 0])?;
                        println!("no drop");
                        return sync(&c);
                    }
                    None => {
                        println!("no drop");
                        return Ok(());
                    }
                }
            }
            Event::SelectionRequest(r) if r.selection == a.selection => {
                let property = match &text {
                    Some(t) if a.types.contains(&r.target) => {
                        println!("send {}", name(&c, r.target));
                        c.change_property8(
                            PropMode::REPLACE,
                            r.requestor,
                            r.property,
                            r.target,
                            t.as_bytes(),
                        )
                        .map_err(e)?;
                        r.property
                    }
                    _ => x11rb::NONE,
                };
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: r.time,
                    requestor: r.requestor,
                    selection: r.selection,
                    target: r.target,
                    property,
                };
                c.send_event(false, r.requestor, EventMask::NO_EVENT, notify)
                    .map_err(e)?;
                c.flush().map_err(e)?;
            }
            _ => {}
        }
    }
    println!("timeout");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xdnd: {e}");
            ExitCode::FAILURE
        }
    }
}
