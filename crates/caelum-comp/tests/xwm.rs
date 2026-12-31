//! The X11 window manager against a real Xwayland in a private headless
//! compositor.
//!
//! Window records (`vendor/smithay-x11-window-records.patch`): Tk creates every toplevel under the root and then moves it into a
//! wrapper window of its own, where it is destroyed when the app ends. The
//! WM hears of the root's children only, so it kept that window's record,
//! and the next X11 window with the same id (the next client in the same
//! slot) was shown with the old record: the old title and class, and the
//! window rules of the old app (the market-trading "keep above" landed on
//! another app).
//!
//! Modal dialogs: an X11 dialog with `_NET_WM_STATE_MODAL` and
//! `WM_TRANSIENT_FOR` (`vendor/smithay-x11-modal.patch`) stays above its
//! main window, takes the focus its main window is given, and stays shown
//! when its main window is minimized while other transients go with it
//! (KWin's `constrainedStackingOrder`, `requestFocus`,
//! `updateMinimizedOfTransients`).
//!
//! Clicks: a left press in a window behind another activates it and
//! leaves it there; the release raises it (KWin's default
//! "activate, pass click and raise on release").
//!
//! Titles in `COMPOUND_TEXT` (`vendor/smithay-x11-compound-text.patch`):
//! what Xlib writes for a title that is not all Latin-1 was shown empty.
//!
//! Each test sets a window's properties under a server grab, before the WM
//! can ask to hear of their changes, as a real client's first requests
//! usually are.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use common::{Session, input};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode, GrabStatus, PropMode,
    Rectangle, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Waits until the server has handled every request sent so far.
fn sync(conn: &RustConnection) {
    conn.get_input_focus().unwrap().reply().unwrap();
}

/// Creates window `id` under `parent` with a title and class, under a
/// server grab so the WM cannot see the properties change.
fn create(conn: &RustConnection, id: Window, parent: Window, title: &str, class: &str) {
    create_typed(
        conn,
        id,
        parent,
        AtomEnum::STRING.into(),
        title.as_bytes(),
        class,
    );
}

/// [`create`] with a title of type `kind`.
fn create_typed(
    conn: &RustConnection,
    id: Window,
    parent: Window,
    kind: Atom,
    title: &[u8],
    class: &str,
) {
    conn.grab_server().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        id,
        parent,
        10,
        10,
        200,
        120,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().background_pixel(0x00ff_0000),
    )
    .unwrap();
    conn.change_property8(PropMode::REPLACE, id, AtomEnum::WM_NAME, kind, title)
        .unwrap();
    let wm_class = format!("{}\0{class}\0", class.to_lowercase());
    conn.change_property8(
        PropMode::REPLACE,
        id,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        wm_class.as_bytes(),
    )
    .unwrap();
    conn.ungrab_server().unwrap();
    sync(conn);
}

/// Lets the WM handle the events so far.
fn settle() {
    std::thread::sleep(Duration::from_millis(400));
}

#[test]
fn a_window_destroyed_inside_its_clients_wrapper_leaves_no_record_behind() {
    let Some(session) = Session::start("tk") else {
        return;
    };
    let (conn, root) = session.connect();

    // Tk's toplevel: created under the root, moved into its wrapper,
    // destroyed with it.
    let win = conn.generate_id().unwrap();
    create(&conn, win, root, "stale", "Stale");
    let wrapper = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        wrapper,
        root,
        0,
        0,
        200,
        120,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )
    .unwrap();
    sync(&conn);
    settle();
    conn.reparent_window(win, wrapper, 0, 0).unwrap();
    sync(&conn);
    settle();
    conn.destroy_window(wrapper).unwrap();
    sync(&conn);
    settle();

    // The next window with that id (the next client in the slot).
    create(&conn, win, root, "fresh", "Fresh");
    conn.map_window(win).unwrap();
    sync(&conn);

    let wins = session.wait_x11_window();
    assert_eq!(wins, vec![("Fresh".to_owned(), "fresh".to_owned())]);
}

#[test]
fn a_window_moved_to_the_root_from_its_clients_window_is_managed() {
    let Some(session) = Session::start("back") else {
        return;
    };
    let (conn, root) = session.connect();

    // A window made inside a client's own window (unseen by the WM), then
    // moved to the root and mapped, as an XEmbed plug that undocks.
    let holder = conn.generate_id().unwrap();
    create(&conn, holder, root, "holder", "Holder");
    let win = conn.generate_id().unwrap();
    create(&conn, win, holder, "returned", "Returned");
    settle();
    conn.reparent_window(win, root, 20, 20).unwrap();
    sync(&conn);
    settle();
    conn.map_window(win).unwrap();
    sync(&conn);

    let wins = session.wait_x11_window();
    assert_eq!(wins, vec![("Returned".to_owned(), "returned".to_owned())]);
}

#[test]
fn compound_text_titles_are_decoded() {
    let Some(session) = Session::start("ctext") else {
        return;
    };
    let (conn, root) = session.connect();
    let kind = conn
        .intern_atom(false, b"COMPOUND_TEXT")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let titles: [(&[u8], &str, &str); 3] = [
        // xterm -T "h — 1 é ü" in a UTF-8 locale: a UTF-8 segment, and
        // ISO 8859-1 in GR.
        (
            b"h \x1b%G\xe2\x80\x94\x1b%@ 1 \xe9 \xfc",
            "h \u{2014} 1 \u{e9} \u{fc}",
            "Utf",
        ),
        // xterm -T "日本語 Ελληνικά Ž": JIS X 0208 in GL, ISO 8859-7 and
        // ISO 8859-2 in GR.
        (
            b"\x1b$(BF|K\\8l\x1b(B \x1b-F\xc5\xeb\xeb\xe7\xed\xe9\xea\xdc \x1b-B\xae",
            "\u{65e5}\u{672c}\u{8a9e} \u{395}\u{3bb}\u{3bb}\u{3b7}\u{3bd}\u{3b9}\u{3ba}\u{3ac} \u{17d}",
            "Iso",
        ),
        // GB 2312 and KS C 5601 in GR, JIS X 0201 Katakana, directionality.
        (
            b"\x1b$)A\xd6\xd0\xce\xc4 \x1b$)C\xc7\xd1\xb1\xb9 \x9b1]\x1b)I\xb6\xc5\x9b]",
            "\u{4e2d}\u{6587} \u{d55c}\u{ad6d} \u{ff76}\u{ff85}",
            "Cjk",
        ),
    ];
    for (bytes, _, class) in &titles {
        let win = conn.generate_id().unwrap();
        create_typed(&conn, win, root, kind, bytes, class);
        conn.map_window(win).unwrap();
    }
    sync(&conn);

    let mut wins = session.wait_x11_windows(titles.len());
    wins.sort();
    let mut want: Vec<(String, String)> = titles
        .iter()
        .map(|(_, title, class)| ((*class).to_owned(), (*title).to_owned()))
        .collect();
    want.sort();
    assert_eq!(wins, want);
}

/// Sends a client message about `win` to the root, as pagers and toolkits
/// ask the WM.
fn ask_wm(conn: &RustConnection, root: Window, win: Window, kind: &str, data: [u32; 5]) {
    let kind = conn
        .intern_atom(false, kind.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let event = ClientMessageEvent::new(32, win, kind, data);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    conn.send_event(false, root, mask, event).unwrap();
    sync(conn);
}

/// The root's `_NET_CLIENT_LIST_STACKING`, bottom first.
fn stacking(conn: &RustConnection, root: Window) -> Vec<Window> {
    let atom = conn
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1024)
        .unwrap()
        .reply()
        .unwrap();
    reply.value32().into_iter().flatten().collect()
}

/// Waits up to 10 s for the root's client list to be `want`, bottom first:
/// the WM writes it after what the IPC reports.
fn wait_stacking(conn: &RustConnection, root: Window, want: &[Window]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while stacking(conn, root) != want && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(stacking(conn, root), want);
}

#[test]
fn a_modal_dialog_stays_above_its_main_window_and_takes_its_focus() {
    let Some(session) = Session::start("modal") else {
        return;
    };
    let (conn, root) = session.connect();
    let atom = |n: &str| {
        conn.intern_atom(false, n.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (state, modal) = (atom("_NET_WM_STATE"), atom("_NET_WM_STATE_MODAL"));

    let main = conn.generate_id().unwrap();
    create(&conn, main, root, "main", "Main");
    conn.map_window(main).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("main"));
    // A modal dialog and a plain transient of `main`, then another app.
    let dialog = conn.generate_id().unwrap();
    let tool = conn.generate_id().unwrap();
    for (win, title, is_modal) in [(dialog, "dialog", true), (tool, "tool", false)] {
        create(&conn, win, root, title, title);
        conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[main],
        )
        .unwrap();
        if is_modal {
            conn.change_property32(PropMode::REPLACE, win, state, AtomEnum::ATOM, &[modal])
                .unwrap();
        }
        conn.map_window(win).unwrap();
    }
    sync(&conn);
    session.wait_states(|(w, _)| w.len() == 3);
    let other = conn.generate_id().unwrap();
    create(&conn, other, root, "other", "Other");
    conn.map_window(other).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("other"));

    // A pager activates `main` (source 2): its dialog gets the focus, and
    // both transients come up with it, the dialog last activated on top.
    ask_wm(&conn, root, main, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    let (_, active) = session.wait_states(|(_, a)| a.as_deref() != Some("other"));
    assert_eq!(active.as_deref(), Some("dialog"));
    assert_eq!(stacking(&conn, root), vec![other, main, tool, dialog]);

    // `main` asks to be iconified: the plain transient goes with it, the
    // modal dialog stays shown.
    ask_wm(&conn, root, main, "WM_CHANGE_STATE", [3, 0, 0, 0, 0]);
    let (wins, _) = session.wait_states(|(w, _)| w.iter().any(|(t, m)| t == "main" && *m));
    let minimized: Vec<&str> = wins
        .iter()
        .filter(|(_, m)| *m)
        .map(|(t, _)| t.as_str())
        .collect();
    assert_eq!(minimized, ["main", "tool"]);

    // Activated again: both come back, and the focus goes to the dialog.
    ask_wm(&conn, root, main, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    let (wins, active) = session.wait_states(|(w, _)| w.iter().all(|(_, m)| !*m));
    assert!(wins.iter().all(|(_, m)| !*m), "{wins:?}");
    assert_eq!(active.as_deref(), Some("dialog"));
    assert_eq!(stacking(&conn, root), vec![other, main, tool, dialog]);
}

/// An X11 dialog that is made modal after it opened (`XChangeProperty` is
/// the WM's then: the client asks with a message) takes the focus from the
/// window it blocks, which ignores the keys; no longer modal, it does not.
#[test]
fn a_dialog_that_turns_modal_takes_the_focus() {
    let Some(session) = Session::start("turnsmodal") else {
        return;
    };
    let (conn, root) = session.connect();
    let atom = |n: &str| {
        conn.intern_atom(false, n.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let modal = atom("_NET_WM_STATE_MODAL");
    let (main, dialog) = (conn.generate_id().unwrap(), conn.generate_id().unwrap());
    for (win, title) in [(main, "main"), (dialog, "dialog")] {
        create(&conn, win, root, title, title);
        if win == dialog {
            conn.change_property32(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[main],
            )
            .unwrap();
        }
        conn.map_window(win).unwrap();
        sync(&conn);
        session.wait_states(|(_, a)| a.as_deref() == Some(title));
    }
    ask_wm(&conn, root, main, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    session.wait_states(|(_, a)| a.as_deref() == Some("main"));

    ask_wm(&conn, root, dialog, "_NET_WM_STATE", [1, modal, 0, 1, 0]);
    let (_, active) = session.wait_states(|(_, a)| a.as_deref() == Some("dialog"));
    assert_eq!(active.as_deref(), Some("dialog"));
    // A click on the window it blocks goes to the dialog.
    ask_wm(&conn, root, main, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    settle();
    assert_eq!(session.states().1.as_deref(), Some("dialog"));

    ask_wm(&conn, root, dialog, "_NET_WM_STATE", [0, modal, 0, 1, 0]);
    ask_wm(&conn, root, main, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    let (_, active) = session.wait_states(|(_, a)| a.as_deref() == Some("main"));
    assert_eq!(active.as_deref(), Some("main"));
}

/// A window that is gone again by the time the WM hears that it is to be
/// shown is no error (each one was logged as a failed event).
#[test]
fn a_window_that_goes_before_it_is_shown_is_no_error() {
    let Some(session) = Session::start("gone") else {
        return;
    };
    let (conn, root) = session.connect();
    for _ in 0..20 {
        let win = conn.generate_id().unwrap();
        create(&conn, win, root, "short", "Short");
        conn.map_window(win).unwrap();
        conn.destroy_window(win).unwrap();
        sync(&conn);
    }
    let win = conn.generate_id().unwrap();
    create(&conn, win, root, "stays", "Stays");
    conn.map_window(win).unwrap();
    sync(&conn);
    let wins = session.wait_x11_window();
    assert_eq!(wins, vec![("Stays".to_owned(), "stays".to_owned())]);
    settle();
    let log = session.log();
    assert!(!log.contains("Failed to handle X11 event"), "{log}");
}

/// A click that opens a menu under the pointer is over before anything
/// else happens there. The pointer was given to the menu with the
/// release, Xwayland reported that first, and a GTK menu took it for an
/// item picked with the button held, and closed.
#[test]
fn a_click_that_opens_a_menu_ends_before_the_pointer_is_in_it() {
    let Some(session) = Session::start("release") else {
        return;
    };
    let (conn, root) = session.connect();
    let [app, menu] = [(); 2].map(|()| conn.generate_id().unwrap());
    create(&conn, app, root, "app", "App");
    let buttons = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
    let hear = ChangeWindowAttributesAux::new().event_mask(buttons);
    conn.change_window_attributes(app, &hear).unwrap();
    conn.map_window(app).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("app"));
    let (x, y, w, h) = session.geometry("app");
    let (x, y) = (x + w / 2.0, y + h - 30.0);
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        menu,
        root,
        x as i16 - 50,
        y as i16 - 10,
        150,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(0x0000_ff00)
            .override_redirect(1),
    )
    .unwrap();
    let crossings = EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW;
    let mut pointer = session.pointer();
    let mut send = |event| input(&mut pointer, event);
    send(serde_json::json!({ "kind": "pointer_motion_absolute", "x": x, "y": y }));
    settle();
    for wait in [0, 10, 20, 40, 100] {
        send(serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": true }));
        while !matches!(conn.wait_for_event().unwrap(), Event::ButtonPress(_)) {}
        // As GTK opens one.
        conn.map_window(menu).unwrap();
        let grab = conn.grab_pointer(
            true,
            menu,
            buttons | crossings,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        );
        assert_eq!(grab.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
        std::thread::sleep(Duration::from_millis(wait));
        while conn.poll_for_event().unwrap().is_some() {}
        send(serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": false }));
        let first = conn.wait_for_event().unwrap();
        assert!(
            matches!(first, Event::ButtonRelease(_)),
            "{wait} ms after the menu: {first:?}"
        );
        conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        conn.unmap_window(menu).unwrap();
        sync(&conn);
        settle();
    }
}

/// After a switch between two X11 windows, the wheel and a click over a
/// mouse that stands still go to the one now in front. The compositor
/// leaves this to the X server (`State::pointer_refresh`).
#[test]
fn a_still_pointer_belongs_to_the_x11_window_now_in_front() {
    let Some(session) = Session::start("front") else {
        return;
    };
    let (conn, root) = session.connect();
    let buttons = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
    let hear = ChangeWindowAttributesAux::new().event_mask(buttons);
    let wins = [(); 2].map(|()| conn.generate_id().unwrap());
    let titles = ["one", "two"];
    for (win, title) in wins.into_iter().zip(titles) {
        create(&conn, win, root, title, title);
        conn.change_window_attributes(win, &hear).unwrap();
        conn.map_window(win).unwrap();
        sync(&conn);
        session.wait_states(|(_, a)| a.as_deref() == Some(title));
    }
    // Both are centred: a point of the one in front is in the other too.
    let (x, y, w, h) = session.geometry("two");
    let mut pointer = session.pointer();
    input(
        &mut pointer,
        serde_json::json!({ "kind": "pointer_motion_absolute", "x": x + w / 2.0, "y": y + h / 2.0 }),
    );
    settle();
    for front in [0, 1, 0, 1] {
        ask_wm(
            &conn,
            root,
            wins[front],
            "_NET_ACTIVE_WINDOW",
            [2, 0, 0, 0, 0],
        );
        session.wait_states(|(_, a)| a.as_deref() == Some(titles[front]));
        settle();
        while conn.poll_for_event().unwrap().is_some() {}
        for event in [
            serde_json::json!({ "kind": "pointer_axis_discrete", "axis": 0, "steps": 1 }),
            serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": true }),
            serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": false }),
        ] {
            input(&mut pointer, event);
        }
        settle();
        let mut heard = Vec::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let Event::ButtonPress(e) = event {
                heard.push((e.detail, e.event));
            }
        }
        // Button 5 is one notch down.
        assert_eq!(heard, [(5, wins[front]), (1, wins[front])]);
    }
}

/// The colour of a pixel of the screen.
fn pixel(session: &Session, x: usize, y: usize) -> [u8; 3] {
    let path = session.dir.join("shot.png");
    let ask = serde_json::json!({ "request": "screenshot", "region": "screen", "path": path });
    let mut ipc = std::os::unix::net::UnixStream::connect(session.ipc()).unwrap();
    ipc.write_all(format!("{ask}\n").as_bytes()).unwrap();
    // The answer comes when the file is there.
    let mut answer = String::new();
    BufReader::new(&ipc).read_line(&mut answer).unwrap();
    let file = BufReader::new(std::fs::File::open(&path).expect(&answer));
    let mut png = png::Decoder::new(file).read_info().unwrap();
    let mut data = vec![0; png.output_buffer_size().unwrap()];
    let info = png.next_frame(&mut data).unwrap();
    let at = y * info.line_size + x * info.color_type.samples();
    data[at..at + 3].try_into().unwrap()
}

/// A menu that an X11 app leaves open does not cover the window the user
/// switched to, and is back on top with its app. Every such menu was above
/// every window for as long as it stayed open.
#[test]
fn a_menu_left_open_stays_with_its_app() {
    let Some(session) = Session::start("leftmenu") else {
        return;
    };
    let (conn, root) = session.connect();
    let [app, menu, other] = [(); 3].map(|()| conn.generate_id().unwrap());
    // `app` with its menu on it, and `other` over both.
    create(&conn, app, root, "app", "App");
    conn.map_window(app).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("app"));
    create(&conn, other, root, "other", "Other");
    let big = ConfigureWindowAux::new().width(900).height(700);
    conn.configure_window(other, &big).unwrap();
    conn.map_window(other).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("other"));
    ask_wm(&conn, root, app, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    session.wait_states(|(_, a)| a.as_deref() == Some("app"));
    let events = EventMask::ENTER_WINDOW;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        menu,
        root,
        900,
        500,
        150,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(0x0000_ff00)
            .override_redirect(1)
            .event_mask(events),
    )
    .unwrap();
    conn.change_property32(
        PropMode::REPLACE,
        menu,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[app],
    )
    .unwrap();
    conn.map_window(menu).unwrap();
    sync(&conn);
    settle();

    // The window the pointer is in, at a point the menu and both windows
    // have, as X11 sees it: Xwayland is told by the compositor.
    let mut pointer = session.pointer();
    let mut under = || {
        for (x, y) in [(5.0, 5.0), (975.0, 550.0)] {
            input(
                &mut pointer,
                serde_json::json!({ "kind": "pointer_motion_absolute", "x": x, "y": y }),
            );
        }
        settle();
        // The WM's frame is between the root and a managed window.
        let child = |w| conn.query_pointer(w).unwrap().reply().unwrap().child;
        let mut at = child(root);
        while at != x11rb::NONE {
            match [(app, "app"), (menu, "menu"), (other, "other")]
                .iter()
                .find(|(w, _)| *w == at)
            {
                Some((_, name)) => return Some(*name),
                None => at = child(at),
            }
        }
        None
    };
    let green = |session: &Session| pixel(session, 975, 550) == [0, 255, 0];
    assert_eq!(under(), Some("menu"));
    assert!(green(&session));
    ask_wm(&conn, root, other, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    session.wait_states(|(_, a)| a.as_deref() == Some("other"));
    assert_eq!(under(), Some("other"));
    assert!(!green(&session));
    ask_wm(&conn, root, app, "_NET_ACTIVE_WINDOW", [2, 0, 0, 0, 0]);
    session.wait_states(|(_, a)| a.as_deref() == Some("app"));
    assert_eq!(under(), Some("menu"));
    assert!(green(&session));
}

#[test]
fn a_window_clicked_from_behind_is_raised_on_the_release() {
    let Some(session) = Session::start("click") else {
        return;
    };
    let (conn, root) = session.connect();
    let back = conn.generate_id().unwrap();
    create(&conn, back, root, "back", "Back");
    conn.configure_window(back, &ConfigureWindowAux::new().width(600).height(400))
        .unwrap();
    conn.map_window(back).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("back"));
    let front = conn.generate_id().unwrap();
    create(&conn, front, root, "front", "Front");
    conn.map_window(front).unwrap();
    sync(&conn);
    session.wait_states(|(_, a)| a.as_deref() == Some("front"));
    wait_stacking(&conn, root, &[back, front]);

    // A press near the bottom-left corner of `back`, which `front` (small
    // and centred) leaves uncovered.
    let (x, y, _, h) = session.geometry("back");
    let mut pointer = session.pointer();
    input(
        &mut pointer,
        serde_json::json!({ "kind": "pointer_motion_absolute", "x": x + 20.0, "y": y + h - 20.0 }),
    );
    input(
        &mut pointer,
        serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": true }),
    );
    let (_, active) = session.wait_states(|(_, a)| a.as_deref() == Some("back"));
    assert_eq!(active.as_deref(), Some("back"));
    assert_eq!(
        stacking(&conn, root),
        vec![back, front],
        "raised on the press"
    );

    input(
        &mut pointer,
        serde_json::json!({ "kind": "pointer_button", "button": 272, "pressed": false }),
    );
    // Raised on the release.
    wait_stacking(&conn, root, &[front, back]);
}

/// Xwayland's process id, a child of the compositor.
fn xwayland_pid(session: &Session) -> Option<i32> {
    let children = format!("/proc/{0}/task/{0}/children", session.pid());
    let children = std::fs::read_to_string(children).unwrap();
    children
        .split_whitespace()
        .find(|p| {
            std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "Xwayland")
        })
        .map(|p| p.parse().unwrap())
}

/// Waits until the middle of window `title` shows its red background.
fn wait_content(session: &Session, title: &str) {
    let (x, y, w, h) = session.geometry(title);
    let at = ((x + w / 2.0) as usize, (y + h / 2.0) as usize);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let [r, g, b] = pixel(session, at.0, at.1);
        if r > 200 && g < 60 && b < 60 {
            return;
        }
        assert!(Instant::now() < deadline, "{title}: {r} {g} {b} at {at:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Xwayland crashes: its windows close, and it is started again on the
/// same display. The windows stayed on the screen, dead, and no X11 app
/// started until the next login. Then the first windows after it that did
/// not draw at once, as most apps, were blank: they were joined to the
/// surfaces of the ones before.
#[test]
fn xwayland_starts_again_after_a_crash() {
    let Some(session) = Session::start("crash") else {
        return;
    };
    let (conn, root) = session.connect();
    for i in 0..8 {
        let win = conn.generate_id().unwrap();
        create(&conn, win, root, &format!("before {i}"), "Before");
        conn.map_window(win).unwrap();
        sync(&conn);
        session.wait_x11_windows(i + 1);
    }

    let pid = xwayland_pid(&session).expect("no Xwayland process");
    // SAFETY: signals the private session's own Xwayland.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let (wins, active) = session.wait_states(|(w, _)| w.is_empty());
    assert_eq!((wins, active), (Vec::new(), None));

    let deadline = Instant::now() + Duration::from_secs(20);
    while xwayland_pid(&session).is_none_or(|p| p == pid) {
        assert!(Instant::now() < deadline, "not started again");
        std::thread::sleep(Duration::from_millis(50));
    }
    let (conn, root) = session.connect();
    let red = conn.generate_id().unwrap();
    conn.create_gc(red, root, &CreateGCAux::new().foreground(0x00ff_0000))
        .unwrap();
    for i in 0..4 {
        let title = format!("after {i}");
        let win = conn.generate_id().unwrap();
        create(&conn, win, root, &title, "After");
        let nothing = ChangeWindowAttributesAux::new().background_pixmap(x11rb::NONE);
        conn.change_window_attributes(win, &nothing).unwrap();
        conn.map_window(win).unwrap();
        sync(&conn);
        assert_eq!(
            session.wait_x11_window(),
            [("After".to_owned(), title.clone())]
        );
        settle();
        let all = Rectangle {
            x: 0,
            y: 0,
            width: 2000,
            height: 2000,
        };
        conn.poly_fill_rectangle(win, red, &[all]).unwrap();
        sync(&conn);
        wait_content(&session, &title);
        conn.destroy_window(win).unwrap();
        sync(&conn);
        session.wait_states(|(w, _)| w.is_empty());
    }
}

/// An Xwayland that dies before it is ready leaves the session to run
/// without X11. The closed pipe woke the event loop all the time.
#[test]
fn an_xwayland_that_dies_at_the_start_costs_nothing() {
    // Cargo's scratch directory for tests; kept from run to run.
    let bin = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-xwayland");
    std::fs::create_dir_all(&bin).unwrap();
    let _ = std::os::unix::fs::symlink("/usr/bin/false", bin.join("Xwayland"));
    let mut session = Session::start_with("dead", "", &[("PATH", &bin)]);
    session.wait_log("Xwayland exited during start-up");
    // User and system time in clock ticks (100 per second).
    let cpu = || {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", session.pid())).unwrap();
        let after = stat.rsplit(')').next().unwrap().to_owned();
        let f: Vec<u64> = (after.split_whitespace().skip(11).take(2))
            .map(|v| v.parse().unwrap())
            .collect();
        f[0] + f[1]
    };
    let before = cpu();
    std::thread::sleep(Duration::from_secs(1));
    let used = cpu() - before;
    assert!(used < 30, "{used} of 100 ticks");
}

/// `caelum-session` starts kded6, the shell and the portals at `ADOPTED` or
/// `WAYLAND_DISPLAY`, whichever comes first, and a process keeps the
/// environment it starts with: `DISPLAY` has to come before both. An X11
/// client that connects at once is served when Xwayland is up, and one that
/// manages the XSETTINGS (kded6's xsettingsd) keeps them: the window manager
/// has its own, and xsettingsd exits when it loses the selection.
#[test]
fn the_session_units_have_display() {
    let path = std::env::var_os("PATH").unwrap_or_default();
    if !std::env::split_paths(&path).any(|d| d.join("Xwayland").is_file()) {
        eprintln!("skipped: no Xwayland on PATH");
        return;
    }
    let (_session, lines) = Session::start_handed("units", &[]);
    let mut lines = lines.lines().map(Result::unwrap);
    let first = lines.next().unwrap();
    let Some(display) = first.strip_prefix("DISPLAY=").map(str::to_owned) else {
        panic!("units can start without DISPLAY: {first} came first");
    };
    assert_eq!(lines.next().as_deref(), Some("ADOPTED"));
    let client = std::thread::spawn(move || {
        let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
        let (id, root) = (conn.generate_id().unwrap(), conn.setup().roots[screen].root);
        let atom = conn.intern_atom(false, b"_XSETTINGS_S0").unwrap();
        create(&conn, id, root, "settings", "settings");
        let atom = atom.reply().unwrap().atom;
        conn.set_selection_owner(id, atom, x11rb::CURRENT_TIME)
            .unwrap();
        sync(&conn);
        (conn, id, atom)
    });
    assert_eq!(lines.next().as_deref(), Some("WAYLAND_DISPLAY=cxr"));
    // Named again once Xwayland is set up; the session knows it by then.
    assert_eq!(lines.next(), Some(first));
    assert_eq!(lines.next().as_deref(), Some("READY"));
    let (conn, id, atom) = client.join().unwrap();
    let owner = conn
        .get_selection_owner(atom)
        .unwrap()
        .reply()
        .unwrap()
        .owner;
    assert_eq!(owner, id, "the window manager took the XSETTINGS back");
}

/// A compositor started after one that crashed: the units run already, and
/// that one's Xwayland may still hold the display number they know, so this
/// one does not take another at once.
#[test]
fn a_restarted_compositor_does_not_hurry_for_a_display() {
    let known = std::path::Path::new(":77");
    let (_session, lines) = Session::start_handed("again", &[("DISPLAY", known)]);
    let first = lines.lines().next().unwrap().unwrap();
    assert_eq!(first, "WAYLAND_DISPLAY=cxr");
}
