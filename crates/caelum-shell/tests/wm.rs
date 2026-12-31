//! The compositor UI the shell draws, driven by fake compositor events
//! (the shapes pinned by caelum-ipc's `window_management_shapes`).

mod support;

use caelum_config::{Action, Config};
use caelum_ipc::{Event, OutputInfo, Rect as R, Request, WindowInfo};
use caelum_shell::leave::Prompt;
use caelum_shell::wm::{Choice, Sub, WmMsg};
use caelum_shell::{Msg, Shell};
use wisp::event::{Key, KeyEvent, Modifiers, PointerKind};
use wisp::{Anchor, Headless, KeyboardMode, Point, SurfaceRole};

fn shell() -> Headless<Shell> {
    shell_from(Shell::new(Config::default(), None))
}

/// The shell with no windows open: leaving acts at once.
fn bare() -> Headless<Shell> {
    let mut h = shell();
    h.send(Msg::Ipc(
        (1..=3).map(|id| Event::WindowRemoved { id }).collect(),
    ));
    h
}

fn shell_from(shell: Shell) -> Headless<Shell> {
    let mut h = Headless::without_window(shell, 1.0);
    h.set_outputs(vec![wisp::OutputInfo {
        name: "DP-1".into(),
        width: 1920,
        height: 1080,
        ..Default::default()
    }]);
    let out = OutputInfo {
        name: "DP-1".into(),
        enabled: true,
        logical: R {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        ..Default::default()
    };
    let win = |id, app: &str, title: &str| WindowInfo {
        id,
        app_id: app.into(),
        title: title.into(),
        desktop: Some(0),
        ..Default::default()
    };
    h.send(Msg::Ipc(vec![
        Event::OutputsChanged { outputs: vec![out] },
        Event::WindowAdded {
            window: win(1, "org.kde.dolphin", "Home — Dolphin"),
        },
        Event::WindowAdded {
            window: win(2, "org.mozilla.firefox", "Caelum — Mozilla Firefox"),
        },
        Event::WindowAdded {
            window: win(3, "org.kde.konsole", "~ : bash — Konsole"),
        },
    ]));
    h
}

fn sent(h: &Headless<Shell>) -> Vec<Request> {
    h.app().outbox().borrow_mut().drain(..).collect()
}

fn layer(h: &Headless<Shell>, w: wisp::WindowId) -> wisp::LayerOptions {
    let SurfaceRole::Layer(l) = &h.window_options(w).unwrap().role else {
        panic!("not a layer surface")
    };
    l.clone()
}

fn escape() -> KeyEvent {
    KeyEvent {
        key: Key::Escape,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}

fn png(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

#[test]
fn the_switcher_is_left_to_the_compositor() {
    // The compositor draws the switcher with window thumbnails; the shell
    // opens no surface for its events and sends nothing back.
    let mut h = shell();
    sent(&h);
    let before = h.windows();
    h.send(Msg::Ipc(vec![Event::Switcher {
        windows: vec![2, 1, 3],
        selected: 1,
    }]));
    assert_eq!(h.windows(), before);
    h.send(Msg::Ipc(vec![Event::SwitcherClosed]));
    assert_eq!(h.windows(), before);
    assert!(sent(&h).is_empty());
}

#[test]
fn the_window_menu_stays_on_screen_and_sends_the_choice() {
    let mut h = shell();
    sent(&h);
    h.send(Msg::Ipc(vec![Event::WindowMenu {
        id: 1,
        x: 1900,
        y: 1070,
        fixed_size: false,
        no_border_fixed: false,
        shortcut_fixed: false,
    }]));
    let (w, id) = h.app().wm().menu_state().expect("open");
    assert_eq!(id, 1);
    let l = layer(&h, w);
    let size = h.pixmap(w).unwrap();
    assert_eq!(l.margin[3], 1920 - size.width, "moved left to fit");
    assert_eq!(l.margin[0], 1080 - size.height, "moved up to fit");
    assert_eq!(l.keyboard, KeyboardMode::Exclusive);
    h.save_png(w, png("window_menu.png")).unwrap();

    // Rows: Maximize, Minimize, Keep Above Others, More Actions, a
    // separator, Close. Padding 6, rows 29 px, separators 9 px.
    let row = |i: f32| Point::new(100.0, 6.0 + i * 29.0 + 14.0);
    h.click(w, row(1.0));
    assert_eq!(
        sent(&h),
        vec![Request::WindowAction {
            id: 1,
            action: Action::Minimize,
            menu: true
        }]
    );
    assert!(h.app().wm().menu_state().is_none());

    let open = |h: &mut Headless<Shell>, x| {
        h.send(Msg::Ipc(vec![Event::WindowMenu {
            id: 1,
            x,
            y: 10,
            fixed_size: false,
            no_border_fixed: false,
            shortcut_fixed: false,
        }]));
        h.app().wm().menu_state().unwrap().0
    };
    // More Actions opens beside its row when the pointer reaches it, and
    // closes when the pointer moves to another row.
    let w = open(&mut h, 10);
    h.pointer(w, PointerKind::Move, row(3.0));
    let (sub, which) = h.app().wm().submenu_state().expect("submenu");
    assert_eq!(which, Sub::More);
    let l = layer(&h, sub);
    assert_eq!(
        (l.margin[3], l.margin[0]),
        (10 + 280 - 4, 10 + 3 * 29),
        "beside its row"
    );
    assert_eq!(l.keyboard, KeyboardMode::Exclusive);
    h.pointer(w, PointerKind::Move, row(1.0));
    assert!(h.app().wm().submenu_state().is_none());
    assert!(h.app().wm().menu_state().is_some());
    // A press opens it too; its entries act on the window.
    h.click(w, row(3.0));
    let (sub, _) = h.app().wm().submenu_state().expect("pressed");
    h.save_png(sub, png("window_submenu.png")).unwrap();
    h.click(sub, row(2.0));
    assert_eq!(
        sent(&h),
        vec![Request::WindowAction {
            id: 1,
            action: Action::ToggleKeepBelow,
            menu: true
        }]
    );
    assert!(h.app().wm().menu_state().is_none() && h.app().wm().submenu_state().is_none());
    assert!(!h.windows().contains(&sub));

    // At the right edge it opens to the left; Escape there closes only it.
    let w = open(&mut h, 1900);
    h.click(w, row(3.0));
    let (sub, _) = h.app().wm().submenu_state().unwrap();
    assert_eq!(
        layer(&h, sub).margin[3],
        1920 - 280 - 280 + 4,
        "to the left"
    );
    h.key(sub, escape());
    assert!(h.app().wm().submenu_state().is_none() && h.app().wm().menu_state().is_some());
    h.key(w, escape());
    assert!(h.app().wm().menu_state().is_none(), "Escape closes it");

    h.send(Msg::Ipc(vec![Event::WindowMenu {
        id: 3,
        x: 10,
        y: 10,
        fixed_size: false,
        no_border_fixed: false,
        shortcut_fixed: false,
    }]));
    h.send(Msg::Ipc(vec![Event::WindowRemoved { id: 3 }]));
    assert!(h.app().wm().menu_state().is_none(), "the window went away");
    assert!(sent(&h).is_empty());
}

fn chord(key: Key, ctrl: bool, alt: bool) -> KeyEvent {
    KeyEvent {
        key,
        text: None,
        mods: Modifiers {
            ctrl,
            alt,
            ..Default::default()
        },
        repeat: false,
    }
}

/// KWin's "Set Window Shortcut…" dialog: over the window, kept on screen;
/// a key with modifiers replaces the one shown and OK sends it; a key
/// without a modifier, or the clear button, sends none; Escape, a click
/// outside or the window going away send nothing.
#[test]
fn the_shortcut_recorder_sends_the_key_it_shows() {
    let mut h = shell();
    sent(&h);
    let open = |h: &mut Headless<Shell>, keys: Option<&str>| {
        h.send(Msg::Ipc(vec![Event::WindowShortcutDialog {
            id: 2,
            x: 1900,
            y: 40,
            keys: keys.map(str::to_owned),
        }]));
        h.app().wm().key_dialog_state().expect("open")
    };
    let (w, id, keys) = open(&mut h, Some("Super+Ctrl+a"));
    assert_eq!((id, keys.as_deref()), (2, Some("Super+Ctrl+a")));
    let l = layer(&h, w);
    let size = h.pixmap(w).unwrap();
    assert_eq!(l.margin[3], 1920 - size.width, "moved left to fit");
    assert_eq!(l.margin[0], 40, "at the window's top");
    assert_eq!(l.keyboard, KeyboardMode::Exclusive);
    h.save_png(w, png("window_shortcut.png")).unwrap();
    // A second request while it is open is ignored, as KWin's.
    h.send(Msg::Ipc(vec![Event::WindowShortcutDialog {
        id: 3,
        x: 0,
        y: 0,
        keys: None,
    }]));
    assert_eq!(h.app().wm().key_dialog_state().map(|s| s.1), Some(2));
    // A modifier alone waits; the key with it replaces the one shown.
    h.key(w, chord(Key::Control, true, false));
    h.key(w, chord(Key::Char('k'), true, true));
    assert_eq!(
        h.app().wm().key_dialog_state().unwrap().2.as_deref(),
        Some("Ctrl+Alt+k")
    );
    h.key(w, chord(Key::Enter, false, false));
    assert_eq!(
        sent(&h),
        vec![Request::SetWindowShortcut {
            id: 2,
            keys: Some("Ctrl+Alt+k".into())
        }]
    );
    assert!(h.app().wm().key_dialog_state().is_none());

    // A key without a modifier means none (KWin's `accept`).
    let (w, ..) = open(&mut h, None);
    h.key(w, chord(Key::Char('q'), false, false));
    h.send(Msg::Wm(WmMsg::ShortcutDone(true)));
    assert_eq!(
        sent(&h),
        vec![Request::SetWindowShortcut { id: 2, keys: None }]
    );

    // The clear button empties it.
    open(&mut h, Some("Super+Ctrl+a"));
    h.send(Msg::Wm(WmMsg::ShortcutClear));
    h.send(Msg::Wm(WmMsg::ShortcutDone(true)));
    assert_eq!(
        sent(&h),
        vec![Request::SetWindowShortcut { id: 2, keys: None }]
    );

    // Escape, Cancel and the window going away send nothing.
    let (w, ..) = open(&mut h, None);
    h.key(w, chord(Key::Char('k'), true, false));
    h.key(w, escape());
    assert!(
        h.app().wm().key_dialog_state().is_none(),
        "Escape closes it"
    );
    open(&mut h, None);
    h.send(Msg::Wm(WmMsg::ShortcutDone(false)));
    open(&mut h, None);
    h.send(Msg::Ipc(vec![Event::WindowRemoved { id: 2 }]));
    assert!(
        h.app().wm().key_dialog_state().is_none(),
        "the window went away"
    );
    assert!(sent(&h).is_empty());
}

#[test]
fn the_logout_prompt_covers_the_screen_and_cancels_without_acting() {
    let mut h = bare();
    sent(&h);
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::LogoutPrompt,
    }]));
    let w = h.app().wm().logout_windows().expect("open")[0];
    let l = layer(&h, w);
    assert_eq!(
        (l.anchor, l.exclusive_zone, l.keyboard),
        (Anchor::ALL, -1, KeyboardMode::Exclusive)
    );
    h.save_png(w, png("logout.png")).unwrap();
    h.click(w, Point::new(20.0, 20.0));
    assert!(
        h.app().wm().logout_windows().is_none(),
        "a click on the backdrop cancels"
    );
    assert!(sent(&h).is_empty());

    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::LogoutPrompt,
    }]));
    let w = h.app().wm().logout_windows().unwrap()[0];
    h.key(w, escape());
    assert!(h.app().wm().logout_windows().is_none());

    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::LogoutPrompt,
    }]));
    h.send(Msg::Wm(WmMsg::Logout(Choice::Restart)));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::Reboot
        }]
    );
    assert!(h.app().wm().logout_windows().is_none());
}

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}

/// Every named element of `w`, top to bottom, left to right.
fn labels(h: &Headless<Shell>, w: wisp::WindowId) -> Vec<String> {
    let Some(t) = h.access_tree(w) else {
        return Vec::new();
    };
    let mut v: Vec<_> = t
        .nodes
        .values()
        .filter(|n| !n.access.name.is_empty())
        .map(|n| (n.bounds.y, n.bounds.x, n.access.name.clone()))
        .collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    v.into_iter().map(|x| x.2).collect()
}

fn ask(h: &mut Headless<Shell>, action: Action) {
    h.send(Msg::Ipc(vec![Event::Action { action }]));
}

#[test]
fn ctrl_alt_delete_offers_everything_without_a_countdown() {
    let mut h = shell();
    ask(&mut h, Action::LogoutPrompt);
    assert_eq!(h.app().wm().logout_prompt(), Some((Prompt::All, None)));
    let w = h.app().wm().logout_windows().unwrap()[0];
    let l = labels(&h, w);
    assert!(!l.iter().any(|x| x.contains(" in ")), "{l:?}");
    assert!(l.iter().any(|x| x == "Log Out"), "{l:?}");
}

#[test]
fn the_single_choice_prompt_counts_down_to_it() {
    let mut h = shell();
    sent(&h);
    ask(&mut h, Action::LogoutConfirm);
    let (prompt, secs) = h.app().wm().logout_prompt().expect("open");
    assert_eq!(prompt, Prompt::Only(Choice::LogOut));
    assert!(matches!(secs, Some(29 | 30)), "{secs:?}");
    let w = h.app().wm().logout_windows().unwrap()[0];
    let l = labels(&h, w);
    for want in ["Logging out in 30 seconds", "Log Out Now", "Cancel"] {
        assert!(l.iter().any(|x| x == want), "{want} in {l:?}");
    }
    assert!(!l.iter().any(|x| x == "Restart"), "{l:?}");
    h.save_png(w, png("logout-countdown.png")).unwrap();
    // A second request while it is open changes nothing (Plasma's greeter).
    ask(&mut h, Action::PowerOffConfirm);
    assert_eq!(
        h.app().wm().logout_prompt().map(|p| p.0),
        Some(Prompt::Only(Choice::LogOut))
    );

    // Any key stops the count; the prompt stays and nothing happens.
    h.key(w, key(Key::Char('a')));
    assert_eq!(
        h.app().wm().logout_prompt(),
        Some((Prompt::Only(Choice::LogOut), None))
    );
    h.save_png(w, png("logout-countdown-stopped.png")).unwrap();
    // Timers armed before the stop find nothing to do.
    for generation in 0..8 {
        h.send(Msg::Wm(WmMsg::LogoutTick(generation)));
    }
    assert!(h.app().wm().logout_windows().is_some());
    assert!(sent(&h).is_empty());
    // Enter presses the focused "Log Out Now", as in Plasma: the apps are
    // asked to close, and the session ends once they have.
    h.key(w, key(Key::Enter));
    assert!(h.app().wm().logout_windows().is_none());
    let close = |id| Request::CloseWindow { id };
    assert_eq!(sent(&h), vec![close(1), close(2), close(3)]);
    h.send(Msg::Ipc(vec![
        Event::WindowRemoved { id: 2 },
        Event::WindowRemoved { id: 1 },
    ]));
    assert!(sent(&h).is_empty());
    h.send(Msg::Ipc(vec![Event::WindowRemoved { id: 3 }]));
    assert_eq!(sent(&h), vec![Request::Quit]);
    assert!(h.app().wm().ending().is_none());
}

#[test]
fn restart_now_cancel_and_the_keyboard() {
    let mut h = bare();
    sent(&h);
    ask(&mut h, Action::RebootConfirm);
    let w = h.app().wm().logout_windows().unwrap()[0];
    assert!(
        labels(&h, w)
            .iter()
            .any(|x| x == "Restarting in 30 seconds")
    );
    h.send(Msg::Wm(WmMsg::Logout(Choice::Restart)));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::Reboot
        }]
    );
    assert!(h.app().wm().logout_windows().is_none());

    // Tab moves to Cancel; Enter cancels.
    ask(&mut h, Action::PowerOffConfirm);
    let w = h.app().wm().logout_windows().unwrap()[0];
    assert!(
        labels(&h, w)
            .iter()
            .any(|x| x == "Shutting down in 30 seconds")
    );
    h.key(w, key(Key::Tab));
    h.save_png(w, png("logout-countdown-cancel-selected.png"))
        .unwrap();
    h.key(w, key(Key::Enter));
    assert!(h.app().wm().logout_windows().is_none());
    assert!(sent(&h).is_empty());

    // Escape cancels at once.
    ask(&mut h, Action::PowerOffConfirm);
    let w = h.app().wm().logout_windows().unwrap()[0];
    h.key(w, escape());
    assert!(h.app().wm().logout_windows().is_none());
    assert!(sent(&h).is_empty());
}

#[test]
fn every_key_acts_on_the_prompt_from_its_first_instant() {
    // Keys pressed the moment a prompt opens, with nothing in it focused
    // yet. No timer or frame decides where they go, so each outcome is the
    // same on every run and under any load. A Tab lost here would let the
    // Enter after it press "Shut Down Now" instead of Cancel.
    let tab = key(Key::Tab);
    let back = KeyEvent {
        mods: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        ..key(Key::Tab)
    };
    let (enter, space) = (key(Key::Enter), key(Key::Space));
    let run = |action| Request::RunAction { action };
    let cases = [
        (
            Action::PowerOffConfirm,
            vec![&enter],
            vec![run(Action::PowerOff)],
        ),
        (Action::PowerOffConfirm, vec![&tab, &enter], vec![]),
        (Action::PowerOffConfirm, vec![&back, &enter], vec![]),
        (
            Action::PowerOffConfirm,
            vec![&tab, &tab, &enter],
            vec![run(Action::PowerOff)],
        ),
        (
            Action::PowerOffConfirm,
            vec![&back, &tab, &enter],
            vec![run(Action::PowerOff)],
        ),
        (
            Action::PowerOffConfirm,
            vec![&back, &back, &space],
            vec![run(Action::PowerOff)],
        ),
        (Action::RebootConfirm, vec![&tab, &space], vec![]),
        (Action::LogoutConfirm, vec![&back, &enter], vec![]),
        // Every choice: the selection starts on Shut Down.
        (
            Action::LogoutPrompt,
            vec![&back, &enter],
            vec![run(Action::Reboot)],
        ),
        (
            Action::LogoutPrompt,
            vec![&tab, &enter],
            vec![Request::Quit],
        ),
        (Action::LogoutPrompt, vec![&tab, &tab, &enter], vec![]),
        (
            Action::LogoutPrompt,
            vec![&back, &tab, &tab, &enter],
            vec![Request::Quit],
        ),
    ];
    let mut h = bare();
    sent(&h);
    for (action, keys, want) in cases {
        ask(&mut h, action.clone());
        let w = h.app().wm().logout_windows().unwrap()[0];
        for k in &keys {
            h.key(w, (*k).clone());
        }
        let shown: Vec<_> = keys.iter().map(|k| (k.key.clone(), k.mods.shift)).collect();
        assert!(
            h.app().wm().logout_windows().is_none(),
            "{action:?} {shown:?}"
        );
        assert_eq!(sent(&h), want, "{action:?} {shown:?}");
    }
}

#[test]
fn a_lock_cancels_the_countdown_and_none_opens_while_locked() {
    let mut h = shell();
    sent(&h);
    ask(&mut h, Action::PowerOffConfirm);
    assert!(h.app().wm().logout_windows().is_some());
    h.send(Msg::Ipc(vec![Event::Locked { locked: true }]));
    assert!(h.app().wm().logout_windows().is_none(), "the lock cancels");
    ask(&mut h, Action::LogoutConfirm);
    ask(&mut h, Action::LogoutPrompt);
    assert!(h.app().wm().logout_windows().is_none(), "not while locked");
    h.send(Msg::Ipc(vec![Event::Locked { locked: false }]));
    ask(&mut h, Action::LogoutConfirm);
    assert!(h.app().wm().logout_windows().is_some());
    assert!(sent(&h).is_empty());
}

/// The real 30 s: run with `--ignored`.
#[test]
#[ignore = "waits the whole 30 seconds"]
fn the_countdown_acts_after_thirty_seconds() {
    let mut h = bare();
    sent(&h);
    let t0 = std::time::Instant::now();
    ask(&mut h, Action::LogoutConfirm);
    let mut shown = Vec::new();
    while h.app().wm().logout_windows().is_some() {
        assert!(t0.elapsed().as_secs() < 33, "it acts");
        if let Some((_, Some(s))) = h.app().wm().logout_prompt()
            && shown.last() != Some(&s)
        {
            shown.push(s);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.settle();
    }
    let took = t0.elapsed();
    assert_eq!(sent(&h), vec![Request::Quit]);
    assert!(
        took >= std::time::Duration::from_secs(30) && took.as_millis() < 30_300,
        "{took:?}"
    );
    assert_eq!(shown, (1..=30).rev().collect::<Vec<u64>>());
    eprintln!("acted after {took:?}");
}

/// Polls the shell until `done`, for at most 5 s.
fn until(h: &mut Headless<Shell>, done: impl Fn(&Headless<Shell>) -> bool) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < end {
        h.settle();
        if done(h) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

/// What the notice server was asked: `(replaces, summary, body, actions)`
/// for each `Notify`, and the ids closed.
#[derive(Default)]
struct Notices {
    notify: Vec<(u32, String, String, Vec<String>)>,
    closed: Vec<u32>,
}

/// A notification server on the private bus that only records.
struct FakeServer(std::sync::Arc<std::sync::Mutex<Notices>>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeServer {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: String,
        replaces: u32,
        _icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        let mut n = self.0.lock().unwrap();
        n.notify.push((replaces, summary, body, actions));
        if replaces != 0 {
            replaces
        } else {
            n.notify.len() as u32 + 100
        }
    }

    fn close_notification(&self, id: u32) {
        self.0.lock().unwrap().closed.push(id);
    }
}

/// The end of the session: the open apps are saved for the next login
/// (each once, X11 ones too), only Wayland windows are asked to close,
/// a second request is ignored, and the notice's buttons, its closing and
/// the 2 minutes each decide once.
#[test]
fn the_end_saves_the_apps_closes_them_and_waits() {
    use caelum_shell::bus::{self, Bus};
    use caelum_shell::ending::SessionFiles;
    use std::sync::{Arc, Mutex};
    let daemon = support::PrivateBus::start("ending");
    bus::set_address(Bus::Session, daemon.address.clone());
    let notices = Arc::new(Mutex::new(Notices::default()));
    let server = async_io::block_on(async {
        zbus::connection::Builder::address(daemon.address.as_str())?
            .serve_at(
                "/org/freedesktop/Notifications",
                FakeServer(notices.clone()),
            )?
            .name("org.freedesktop.Notifications")?
            .build()
            .await
    })
    .unwrap();
    let signal = |member: &str, body: &(u32, &str)| {
        async_io::block_on(server.emit_signal(
            None::<zbus::names::BusName>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            member,
            body,
        ))
        .unwrap()
    };
    let closed = |id: u32| {
        async_io::block_on(server.emit_signal(
            None::<zbus::names::BusName>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "NotificationClosed",
            &(id, 2u32),
        ))
        .unwrap()
    };

    let root = caelum_config::paths::cache_home()
        .join(format!("caelum-test/ending-wm-{}", std::process::id()));
    std::fs::create_dir_all(root.join("config")).unwrap();
    let files = SessionFiles {
        state: root.join("state/plasmasessionrestorestaterc"),
        config_dirs: vec![root.join("config")],
    };
    let mut h = shell_from(Shell::new(Config::default(), None).with_session_files(files.clone()));
    let win = |id, app: &str, title: &str, xwayland| WindowInfo {
        id,
        app_id: app.into(),
        title: title.into(),
        xwayland,
        ..Default::default()
    };
    h.send(Msg::Ipc(vec![
        Event::WindowAdded {
            window: win(4, "xterm", "xterm", true),
        },
        Event::WindowAdded {
            window: win(5, "org.kde.dolphin", "Downloads — Dolphin", false),
        },
    ]));
    sent(&h);
    let close = |ids: &[u64]| -> Vec<Request> {
        ids.iter().map(|&id| Request::CloseWindow { id }).collect()
    };
    let generation = |h: &Headless<Shell>| h.app().wm().ending().unwrap().generation;
    let shown = |h: &mut Headless<Shell>| {
        let g = generation(h);
        h.send(Msg::Wm(WmMsg::EndingNotice(g)));
        assert!(
            until(h, |h| h
                .app()
                .wm()
                .ending()
                .and_then(|e| e.notice)
                .is_some()),
            "the notice is shown"
        );
        h.app().wm().ending().unwrap().notice.unwrap()
    };

    // Log Out from the prompt. Every window's app is saved in window
    // order, Dolphin once; the X11 xterm is saved but not asked to close.
    ask(&mut h, Action::LogoutConfirm);
    h.send(Msg::Wm(WmMsg::Logout(Choice::LogOut)));
    assert_eq!(sent(&h), close(&[1, 2, 3, 5]));
    let index = caelum_shell::apps::index();
    let mut want = String::new();
    let mut seen = Vec::new();
    for (i, app) in [
        "org.kde.dolphin",
        "org.mozilla.firefox",
        "org.kde.konsole",
        "xterm",
        "org.kde.dolphin",
    ]
    .iter()
    .enumerate()
    {
        if let Some(e) = index.for_app_id(app)
            && !seen.contains(&e.id)
        {
            if !want.is_empty() {
                want.push('\n');
            }
            want.push_str(&format!("[{i}]\nappId={}\n", e.id));
            seen.push(e.id.clone());
        }
    }
    assert_eq!(std::fs::read_to_string(&files.state).unwrap(), want);
    // A second request while it runs changes nothing, and no prompt opens.
    ask(&mut h, Action::PowerOff);
    ask(&mut h, Action::LogoutPrompt);
    assert!(h.app().wm().logout_windows().is_none());
    assert!(sent(&h).is_empty());

    // After 10 s, the notice names the apps still open; it follows them.
    let id = shown(&mut h);
    let body = |n: &Notices, i: usize| n.notify[i].2.clone();
    {
        let n = notices.lock().unwrap();
        assert_eq!(n.notify.len(), 1);
        assert_eq!(n.notify[0].0, 0);
        assert!(body(&n, 0).starts_with("The following applications did not close:\n"));
        assert!(body(&n, 0).ends_with("\nLogging out anyway in 2 minutes."));
        assert_eq!(body(&n, 0).matches("• ").count(), 3, "{}", body(&n, 0));
        assert_eq!(
            n.notify[0].3,
            ["cancel", "Cancel Logout", "anyway", "Log Out Anyway"]
        );
    }
    h.send(Msg::Ipc(vec![Event::WindowRemoved { id: 2 }]));
    assert!(until(&mut h, |_| notices.lock().unwrap().notify.len() == 2));
    {
        let n = notices.lock().unwrap();
        assert_eq!(n.notify[1].0, id, "the notice is replaced, not added");
        assert_eq!(body(&n, 1).matches("• ").count(), 2, "{}", body(&n, 1));
    }
    // "Cancel Logout": the session stays.
    signal("ActionInvoked", &(id, "cancel"));
    assert!(until(&mut h, |h| h.app().wm().ending().is_none()));
    assert!(sent(&h).is_empty());

    // A shortcut without confirmation (handed over by the compositor):
    // closing the notice cancels too.
    ask(&mut h, Action::Logout);
    assert_eq!(sent(&h), close(&[1, 3, 5]));
    let old = generation(&h);
    let id = shown(&mut h);
    closed(id);
    assert!(until(&mut h, |h| h.app().wm().ending().is_none()));
    assert!(sent(&h).is_empty());

    // "Log Out Anyway" shuts down now.
    ask(&mut h, Action::PowerOff);
    assert_eq!(sent(&h), close(&[1, 3, 5]));
    // Timers of an earlier end find nothing to do.
    h.send(Msg::Wm(WmMsg::EndingDeadline(old)));
    h.send(Msg::Wm(WmMsg::EndingAnswer(old, true)));
    assert!(h.app().wm().ending().is_some());
    let id = shown(&mut h);
    signal("ActionInvoked", &(id, "anyway"));
    assert!(until(&mut h, |h| h.app().wm().ending().is_none()));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::PowerOff
        }]
    );

    // Two minutes: restarts whatever is still open.
    ask(&mut h, Action::Reboot);
    assert_eq!(sent(&h), close(&[1, 3, 5]));
    let g = generation(&h);
    h.send(Msg::Wm(WmMsg::EndingDeadline(g)));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::Reboot
        }]
    );

    // Every app closes after the notice: it goes, and the session ends.
    ask(&mut h, Action::Logout);
    assert_eq!(sent(&h), close(&[1, 3, 5]));
    let id = shown(&mut h);
    h.send(Msg::Ipc(
        [1, 3, 5].map(|id| Event::WindowRemoved { id }).to_vec(),
    ));
    assert_eq!(sent(&h), vec![Request::Quit]);
    assert!(until(&mut h, |_| notices.lock().unwrap().closed == [id]));
    // The answered and closed notices were not closed again by the shell.
    assert_eq!(notices.lock().unwrap().closed, [id]);
    drop(h);
    std::fs::remove_dir_all(&root).unwrap();
}
