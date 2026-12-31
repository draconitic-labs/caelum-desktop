//! An X11 keyboard-grab test client for the Xwayland keyboard-grab test
//! (`protocols/xwayland_grab.rs`).
//!
//! ```text
//! DISPLAY=:N xgrab SECONDS [nograb]   a 300x200 window; once mapped it
//!                                     grabs the keyboard (XGrabKeyboard,
//!                                     as games and VMs do) unless `nograb`
//! ```
//!
//! Prints `mapped`, `grab STATUS`, then `press KEYCODE STATE` and
//! `release KEYCODE STATE` for each key event it gets.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, EventMask, GrabMode, WindowClass};

fn run(secs: f64, grab: bool) -> Result<(), String> {
    let e = |e: &dyn std::fmt::Display| e.to_string();
    let (c, screen) = x11rb::connect(None).map_err(|x| e(&x))?;
    let root = c.setup().roots[screen].root;
    let win = c.generate_id().map_err(|x| e(&x))?;
    c.create_window(
        0,
        win,
        root,
        0,
        0,
        300,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(0x00a0_4080)
            .event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE,
            ),
    )
    .map_err(|x| e(&x))?;
    c.map_window(win).map_err(|x| e(&x))?;
    c.flush().map_err(|x| e(&x))?;
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let mut grabbed = !grab;
    while Instant::now() < end {
        let Some(ev) = c.poll_for_event().map_err(|x| e(&x))? else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        match ev {
            Event::MapNotify(_) => println!("mapped"),
            Event::FocusIn(_) if !grabbed => {
                // Grab once the window has the focus, as a game does when
                // its window is activated.
                let reply = c
                    .grab_keyboard(true, win, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
                    .map_err(|x| e(&x))?
                    .reply()
                    .map_err(|x| e(&x))?;
                println!("grab {:?}", reply.status);
                grabbed = true;
            }
            Event::KeyPress(k) => println!("press {} {:#x}", k.detail, u16::from(k.state)),
            Event::KeyRelease(k) => println!("release {} {:#x}", k.detail, u16::from(k.state)),
            _ => {}
        }
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let secs = args.first().and_then(|a| a.parse().ok()).unwrap_or(10.0);
    let grab = args.get(1).is_none_or(|a| a != "nograb");
    match run(secs, grab) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xgrab: {e}");
            ExitCode::FAILURE
        }
    }
}
