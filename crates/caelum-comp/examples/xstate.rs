//! An X11 test client for the skip-state and transient tests (`xwayland.rs`,
//! `wm/ipc.rs`).
//!
//! ```text
//! DISPLAY=:N xstate plain NAME SECS    a red 200x120 window `xstate NAME`
//! DISPLAY=:N xstate skip NAME SECS     the same, green, with _NET_WM_STATE_SKIP_TASKBAR,
//!                                      _SKIP_PAGER and _KDE_NET_WM_STATE_SKIP_SWITCHER set
//!                                      before it maps; 1 s before the end it asks the WM to
//!                                      remove them (_NET_WM_STATE client messages, as wmctrl
//!                                      and KWindowSystem send)
//! DISPLAY=:N xstate transient SECS     a red window `xstate main` and a green 160x100
//!                                      `xstate dialog` with WM_TRANSIENT_FOR on it; 1 s
//!                                      before the end the dialog deletes WM_TRANSIENT_FOR
//! DISPLAY=:N xstate combo SECS         a red window `xstate combo` that sends requests
//!                                      combining a skip atom with another state: 3 s before
//!                                      the end it adds FULLSCREEN with SKIP_TASKBAR, at 2 s it
//!                                      removes both, at 1 s it adds MAXIMIZED_VERT with
//!                                      SKIP_PAGER
//! ```
//!
//! Prints `mapped` for each window, then `unskipped`, `untransient` or each
//! combined request.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type R<T> = Result<T, String>;

fn e(x: impl std::fmt::Display) -> String {
    x.to_string()
}

fn atom(c: &RustConnection, name: &str) -> R<Atom> {
    Ok(c.intern_atom(false, name.as_bytes())
        .map_err(e)?
        .reply()
        .map_err(e)?
        .atom)
}

fn window(c: &RustConnection, root: Window, title: &str, size: (u16, u16), rgb: u32) -> R<Window> {
    let win = c.generate_id().map_err(e)?;
    c.create_window(
        0,
        win,
        root,
        0,
        0,
        size.0,
        size.1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(rgb)
            .event_mask(EventMask::STRUCTURE_NOTIFY),
    )
    .map_err(e)?;
    c.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .map_err(e)?;
    c.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"xstate\0xstate\0",
    )
    .map_err(e)?;
    Ok(win)
}

fn run(args: &[String]) -> R<()> {
    let mode = args.first().map(String::as_str).unwrap_or("");
    let secs_at = if matches!(mode, "transient" | "combo") {
        1
    } else {
        2
    };
    let secs: f64 = args
        .get(secs_at)
        .and_then(|a| a.parse().ok())
        .ok_or("usage: see the header of examples/xstate.rs")?;
    let (c, screen) = x11rb::connect(None).map_err(e)?;
    let root = c.setup().roots[screen].root;
    let net_wm_state = atom(&c, "_NET_WM_STATE")?;
    let skips = [
        atom(&c, "_NET_WM_STATE_SKIP_TASKBAR")?,
        atom(&c, "_NET_WM_STATE_SKIP_PAGER")?,
        atom(&c, "_KDE_NET_WM_STATE_SKIP_SWITCHER")?,
    ];
    let fullscreen = atom(&c, "_NET_WM_STATE_FULLSCREEN")?;
    let max_vert = atom(&c, "_NET_WM_STATE_MAXIMIZED_VERT")?;
    let mut windows = Vec::new();
    match mode {
        "plain" | "skip" => {
            let name = args.get(1).ok_or("NAME missing")?;
            let skip = mode == "skip";
            let rgb = if skip { 0x0000_c000 } else { 0x00c0_0000 };
            let w = window(&c, root, &format!("xstate {name}"), (200, 120), rgb)?;
            if skip {
                c.change_property32(PropMode::REPLACE, w, net_wm_state, AtomEnum::ATOM, &skips)
                    .map_err(e)?;
            }
            windows.push(w);
        }
        "transient" => {
            let main = window(&c, root, "xstate main", (200, 120), 0x00c0_0000)?;
            let dialog = window(&c, root, "xstate dialog", (160, 100), 0x0000_c000)?;
            c.change_property32(
                PropMode::REPLACE,
                dialog,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[main],
            )
            .map_err(e)?;
            windows.extend([main, dialog]);
        }
        "combo" => windows.push(window(&c, root, "xstate combo", (200, 120), 0x00c0_0000)?),
        _ => return Err("usage: see the header of examples/xstate.rs".into()),
    }
    for &w in &windows {
        c.map_window(w).map_err(e)?;
    }
    c.flush().map_err(e)?;
    let last = *windows.last().unwrap();
    // A _NET_WM_STATE request: action (0 remove, 1 add), two atoms, source
    // indication 1 (an application), as wmctrl and KWindowSystem send.
    let request = |data: [u32; 5]| -> R<()> {
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let ev = ClientMessageEvent::new(32, last, net_wm_state, data);
        c.send_event(false, root, mask, ev).map_err(e)?;
        Ok(())
    };
    // Seconds before the end of each change.
    let steps: &[f64] = if mode == "combo" {
        &[3.0, 2.0, 1.0]
    } else {
        &[1.0]
    };
    let mut step = 0;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs_f64(secs) {
        if let Some(&before) = steps.get(step)
            && start.elapsed() >= Duration::from_secs_f64((secs - before).max(0.0))
        {
            match (mode, step) {
                ("skip", _) => {
                    request([0, skips[0], skips[1], 1, 0])?;
                    request([0, skips[2], 0, 1, 0])?;
                    println!("unskipped");
                }
                ("transient", _) => {
                    c.delete_property(last, AtomEnum::WM_TRANSIENT_FOR.into())
                        .map_err(e)?;
                    println!("untransient");
                }
                ("combo", 0) => {
                    request([1, skips[0], fullscreen, 1, 0])?;
                    println!("add skip_taskbar+fullscreen");
                }
                ("combo", 1) => {
                    request([0, fullscreen, skips[0], 1, 0])?;
                    println!("remove fullscreen+skip_taskbar");
                }
                ("combo", _) => {
                    request([1, max_vert, skips[1], 1, 0])?;
                    println!("add maximized_vert+skip_pager");
                }
                _ => {}
            }
            step += 1;
            c.flush().map_err(e)?;
        }
        let Some(ev) = c.poll_for_event().map_err(e)? else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        if let Event::MapNotify(m) = ev
            && windows.contains(&m.window)
        {
            println!("mapped");
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(x) => {
            eprintln!("xstate: {x}");
            ExitCode::FAILURE
        }
    }
}
