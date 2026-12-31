//! An X11 window that answers `_NET_WM_PING`, for the kill prompt tests: `xping TITLE`. It ignores
//! `WM_DELETE_WINDOW` (prints it), so a close leaves it open; stop it
//! (SIGSTOP) and it answers nothing.

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let title = std::env::args().nth(1).unwrap_or_else(|| "xping".into());
    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let win = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        root,
        0,
        0,
        480,
        320,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(0x0033_66aa)
            .event_mask(EventMask::STRUCTURE_NOTIFY),
    )?;
    let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name)?.reply()?.atom)
    };
    let protocols = atom(b"WM_PROTOCOLS")?;
    let delete = atom(b"WM_DELETE_WINDOW")?;
    let ping = atom(b"_NET_WM_PING")?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        protocols,
        AtomEnum::ATOM,
        &[delete, ping],
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"xping\0XPing\0",
    )?;
    conn.map_window(win)?;
    conn.flush()?;
    loop {
        let Event::ClientMessage(mut m) = conn.wait_for_event()? else {
            continue;
        };
        if m.type_ != protocols {
            continue;
        }
        let d = m.data.as_data32();
        if d[0] == ping {
            // EWMH: back to the root window, unchanged but for `window`.
            m.window = root;
            conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                m,
            )?;
            conn.flush()?;
            println!("pong {}", d[1]);
        } else if d[0] == delete {
            println!("delete");
        }
    }
}
