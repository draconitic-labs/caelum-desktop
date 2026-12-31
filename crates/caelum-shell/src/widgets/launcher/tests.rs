//! The launcher driven through the whole shell, headless, on this
//! machine's applications (tests that need Dolphin and Konsole return
//! early without them). Nothing is launched: effects are recorded.

use super::*;
use crate::Shell;
use caelum_config::{Config, Panel, WidgetConfig};
use caelum_ipc::Event;
use std::time::{Duration, Instant};
use wisp::event::{Key, KeyEvent, Modifiers};
use wisp::{Headless, WindowId};

const DOLPHIN: &str = "org.kde.dolphin.desktop";
const KONSOLE: &str = "org.kde.konsole.desktop";

fn have_apps() -> bool {
    let idx = apps::index();
    idx.is_shown(DOLPHIN) && idx.is_shown(KONSOLE)
}

fn shell(favorites: &[&str]) -> Headless<Shell> {
    let mut config = Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![WidgetConfig::new("launcher")],
            ..Panel::default()
        }],
        ..Config::default()
    };
    config.launcher.favorites = favorites.iter().map(|s| s.to_string()).collect();
    Headless::without_window(Shell::new(config, None), 1.0)
}

fn send(h: &mut Headless<Shell>, m: Message) {
    h.send(Msg::Widget(0, Arc::new(m)));
}

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        text: None,
        mods: Modifiers::default(),
        repeat: false,
    }
}

/// The popup's text, top to bottom, left to right.
fn labels(h: &Headless<Shell>, w: WindowId) -> Vec<String> {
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

/// Settles until `f` holds (the startup thread and icon loads are
/// asynchronous), for up to 10 s.
fn wait(h: &mut Headless<Shell>, mut f: impl FnMut(&mut Headless<Shell>) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        h.settle();
        if f(h) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn open(h: &mut Headless<Shell>) -> WindowId {
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ToggleLauncher,
    }]));
    let (slot, w, _) = h
        .app()
        .open_popup()
        .expect("ToggleLauncher opens the popup");
    assert_eq!(slot, 0);
    assert!(
        wait(h, |h| labels(h, w).iter().any(|l| l == "All Applications")
            && labels(h, w).iter().any(|l| [
                "Development",
                "System",
                "Utilities"
            ]
            .contains(&l.as_str()))),
        "the data loads"
    );
    w
}

fn effects() -> Vec<Effect> {
    EFFECTS.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

#[test]
fn opens_on_the_shortcut_at_the_configured_size_with_the_search_focused() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[DOLPHIN, KONSOLE]);
    let w = open(&mut h);
    let px = h.pixmap(w).unwrap();
    assert_eq!((px.width, px.height), (647, 509));
    let l = labels(&h, w);
    for want in [
        "Favourites",
        "All Applications",
        "Applications",
        "Places",
        "Dolphin",
        "Konsole",
        "Shut Down",
        "Restart",
    ] {
        assert!(l.iter().any(|x| x == want), "{want} missing from {l:?}");
    }
    // The search field takes the focus right after the first frame.
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    // The shortcut again closes it.
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ToggleLauncher,
    }]));
    assert!(h.app().open_popup().is_none());
}

#[test]
fn typing_searches_and_enter_launches_the_best_match() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[]);
    let w = open(&mut h);
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    h.type_text(w, "konso");
    let l = labels(&h, w);
    assert!(
        !l.iter().any(|x| x == "All Applications"),
        "search replaces the sidebar: {l:?}"
    );
    // A row's button is named by its text: name and generic name.
    assert!(l.iter().any(|x| x.starts_with("Konsole")), "{l:?}");
    h.key(w, key(Key::Enter));
    assert_eq!(
        effects(),
        [Effect::Launch {
            id: KONSOLE.into(),
            action: None
        }]
    );
    assert!(h.app().open_popup().is_none(), "launching closes the popup");
}

#[test]
fn the_overview_search_is_answered_once_and_runs_the_pick() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[]);
    open(&mut h);
    h.app().outbox().borrow_mut().clear();
    let ask = || {
        Msg::Ipc(vec![Event::OverviewSearch {
            serial: 9001,
            query: "konso".into(),
        }])
    };
    // The off-thread runners (Software Center here) add answers for the
    // same serial; the last says nothing more follows.
    let mut answers: Vec<(Vec<caelum_ipc::SearchMatch>, bool)> = Vec::new();
    let take = |h: &mut Headless<Shell>, answers: &mut Vec<_>| {
        let sent: Vec<_> = h.app().outbox().borrow_mut().drain(..).collect();
        let mut rest = Vec::new();
        for r in sent {
            match r {
                Request::OverviewResults {
                    serial: 9001,
                    matches,
                    pending,
                } => answers.push((matches, pending)),
                r => rest.push(r),
            }
        }
        rest
    };
    h.send(ask());
    let rest = take(&mut h, &mut answers);
    assert!(rest.is_empty(), "{rest:?}");
    let (matches, _) = answers.first().expect("an answer").clone();
    assert_eq!(matches[0].id, KONSOLE, "{matches:?}");
    assert_eq!(matches[0].category, "Applications");
    assert!(wait(&mut h, |h| {
        take(h, &mut answers);
        answers.last().is_some_and(|(_, pending)| !pending)
    }));
    // Later answers keep the first one's matches; only the last is final.
    for (a, _) in &answers[1..] {
        assert!(
            a.len() == 20 || matches.iter().all(|m| a.iter().any(|n| n.id == m.id)),
            "a late answer keeps the matches: {a:?}"
        );
    }
    assert_eq!(answers.iter().filter(|(_, pending)| !pending).count(), 1);
    // The same serial again (a launcher on another panel): no answer.
    h.send(ask());
    let mut again = Vec::new();
    assert!(take(&mut h, &mut again).is_empty());
    assert!(again.is_empty(), "answered again: {again:?}");
    h.send(Msg::Ipc(vec![Event::OverviewRun {
        serial: 9001,
        id: KONSOLE.into(),
    }]));
    assert_eq!(
        effects(),
        [Effect::Launch {
            id: KONSOLE.into(),
            action: None
        }]
    );
    let sent = take(&mut h, &mut answers);
    assert!(
        sent.is_empty(),
        "apps::launch shows the start, not the launcher: {sent:?}"
    );
}

#[test]
fn searches_the_clipboard_like_krunner() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[]);
    h.send(Msg::Ipc(vec![Event::Clipboard {
        text: "konso".into(),
    }]));
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::SearchClipboard,
    }]));
    let (_, w, _) = h.app().open_popup().expect("the search opens");
    assert!(
        wait(&mut h, |h| labels(h, w)
            .iter()
            .any(|x| x.starts_with("Konsole"))),
        "the clipboard's text is the search: {:?}",
        labels(&h, w)
    );
    h.key(w, key(Key::Enter));
    assert_eq!(
        effects(),
        [Effect::Launch {
            id: KONSOLE.into(),
            action: None
        }]
    );
}

/// Plasma's `ActivateWhenTypingOnDesktop`: what is typed on the desktop is
/// the search, and typing goes on after it.
#[test]
fn typing_on_the_desktop_searches() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[]);
    h.send(Msg::Search("k".into()));
    // Typed before the popup had the keyboard.
    h.send(Msg::Search("o".into()));
    let (_, w, _) = h.app().open_popup().expect("the search opens");
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    h.type_text(w, "nso");
    assert!(
        wait(&mut h, |h| labels(h, w)
            .iter()
            .any(|x| x.starts_with("Konsole"))),
        "{:?}",
        labels(&h, w)
    );
}

#[test]
fn escape_clears_the_search_then_closes() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[]);
    let w = open(&mut h);
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    h.type_text(w, "zzzz-no-such-app");
    // Nothing matches: once every runner has answered, Web Search
    // Keywords offers the default search engine, as in Kickoff.
    assert!(wait(&mut h, |h| labels(h, w)
        .iter()
        .any(|x| x == "No matches"
            || (x.starts_with("Search ")
                && x.ends_with(" for zzzz-no-such-app")))));
    h.key(w, key(Key::Escape));
    assert!(
        h.app().open_popup().is_some(),
        "the first Escape only clears"
    );
    assert!(labels(&h, w).iter().any(|x| x == "All Applications"));
    h.key(w, key(Key::Escape));
    assert!(h.app().open_popup().is_none());
}

#[test]
fn arrows_move_through_favourites_and_tab_switches_sections() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[DOLPHIN, KONSOLE]);
    let w = open(&mut h);
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    // Favourites grid: Right moves to Konsole.
    h.key(w, key(Key::Right));
    h.key(w, key(Key::Enter));
    assert_eq!(
        effects(),
        [Effect::Launch {
            id: KONSOLE.into(),
            action: None
        }]
    );

    let w = open(&mut h);
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    // Tab: All Applications, a list sorted by name; Down then Enter starts the second.
    h.key(w, key(Key::Tab));
    h.key(w, key(Key::Down));
    h.key(w, key(Key::Enter));
    let idx = apps::index();
    let mut names: Vec<_> = idx
        .shown()
        .map(|e| (e.name.to_lowercase(), e.id.clone()))
        .collect();
    names.sort();
    assert_eq!(
        effects(),
        [Effect::Launch {
            id: names[1].1.clone(),
            action: None
        }]
    );
}

/// Log Out, Restart and Shut Down ask for the shell's countdown prompt
/// (through the compositor, as a shortcut does); Sleep acts at once.
#[test]
fn leave_buttons_ask_for_the_countdown_prompt_and_sleep_does_not() {
    let mut h = shell(&[]);
    for (p, action) in [
        (Power::ShutDown, Action::PowerOffConfirm),
        (Power::Restart, Action::RebootConfirm),
        (Power::Sleep, Action::Suspend),
    ] {
        let _ = open_quick(&mut h);
        send(&mut h, Message::Power(p));
        let sent: Vec<_> = h.app().outbox().borrow_mut().drain(..).collect();
        assert_eq!(sent, [Request::RunAction { action }]);
        assert!(h.app().open_popup().is_none());
    }

    let w = open_quick(&mut h);
    send(&mut h, Message::SessionMenu);
    assert!(labels(&h, w).iter().any(|x| x == "Log Out"));
    send(&mut h, Message::Power(Power::LogOut));
    let sent: Vec<_> = h.app().outbox().borrow_mut().drain(..).collect();
    assert_eq!(
        sent,
        [Request::RunAction {
            action: Action::LogoutConfirm
        }]
    );
    let _ = effects();
}

/// Opens without waiting for the application data.
fn open_quick(h: &mut Headless<Shell>) -> WindowId {
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ToggleLauncher,
    }]));
    h.app().open_popup().expect("the popup opens").1
}

#[test]
fn the_context_menu_adds_and_removes_favourites() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[DOLPHIN]);
    let w = open(&mut h);
    send(&mut h, Message::Context(KONSOLE.into()));
    assert!(labels(&h, w).iter().any(|x| x == "Add to Favourites"));
    send(&mut h, Message::ContextPick(0));
    assert!(
        labels(&h, w).iter().any(|x| x == "Konsole"),
        "Konsole joined the grid"
    );
    send(&mut h, Message::Context(DOLPHIN.into()));
    assert!(labels(&h, w).iter().any(|x| x == "Remove from Favourites"));
    send(&mut h, Message::ContextPick(0));
    let l = labels(&h, w);
    assert!(
        !l.iter().any(|x| x == "Dolphin") && l.iter().any(|x| x == "Konsole"),
        "{l:?}"
    );
}

/// Prints what opening and typing cost through the whole shell
/// (`cargo test -p caelum-shell --lib launcher::tests::cost -- --nocapture`):
/// the time from the shortcut's message to the popup's first frame, and
/// per keystroke from the key to the repainted frame (update, view of
/// every window, layout and CPU paint).
#[test]
fn cost() {
    if !have_apps() {
        return;
    }
    let mut h = shell(&[DOLPHIN, KONSOLE]);
    let w = open(&mut h);
    // Let every icon of the first view load, then measure warm opens.
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    std::thread::sleep(Duration::from_millis(300));
    h.settle();
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ToggleLauncher,
    }]));
    let mut opens = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        h.send(Msg::Ipc(vec![Event::Action {
            action: Action::ToggleLauncher,
        }]));
        opens.push(t0.elapsed());
        let w = h.app().open_popup().unwrap().1;
        h.settle();
        assert!(labels(&h, w).iter().any(|x| x == "Dolphin"));
        h.send(Msg::Ipc(vec![Event::Action {
            action: Action::ToggleLauncher,
        }]));
    }
    let w = open(&mut h);
    assert!(wait(&mut h, |h| h
        .access_tree(w)
        .is_some_and(|t| t.focus.is_some())));
    let mut keys = Vec::new();
    for round in 0..5 {
        for c in "konsole".chars() {
            let t0 = Instant::now();
            h.key(
                w,
                KeyEvent {
                    key: Key::Char(c),
                    text: Some(c.to_string()),
                    mods: Modifiers::default(),
                    repeat: false,
                },
            );
            keys.push(t0.elapsed());
        }
        for _ in 0..7 {
            h.key(w, key(Key::Backspace));
        }
        if round == 0 {
            // Icons of the results load once.
            std::thread::sleep(Duration::from_millis(200));
            h.settle();
            keys.clear();
        }
    }
    opens.sort();
    keys.sort();
    let med = |v: &[Duration]| v[v.len() / 2];
    eprintln!(
        "launcher cost: open to first frame median {:?} (min {:?}, max {:?}); keystroke median {:?} (min {:?}, max {:?}), {} samples",
        med(&opens),
        opens[0],
        opens[opens.len() - 1],
        med(&keys),
        keys[0],
        keys[keys.len() - 1],
        keys.len()
    );
    let idx = apps::index();
    let apps: Vec<Arc<DesktopEntry>> = idx.shown().cloned().collect();
    let engine = runners::Engine::new(&apps);
    for q in [
        "k",
        "kons",
        "bra",
        "obsidi",
        "system settings",
        "100 f to c",
        "5 kg",
        "12*7",
    ] {
        let t0 = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(runners::results(engine.native(q, &runners::Env::default())));
        }
        eprintln!(
            "launcher cost: native runners and order for {q:?} over {} applications {:?}",
            apps.len(),
            t0.elapsed() / 100
        );
    }
}

/// With `CAELUM_LAUNCHER_SHOTS=<dir>`, saves the popup's views as PNGs
/// there to look at.
#[test]
fn screenshots() {
    let Some(dir) = std::env::var_os("CAELUM_LAUNCHER_SHOTS").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let mut h = shell(&[
        "google-chrome.desktop",
        "org.kde.kontact.desktop",
        "systemsettings.desktop",
        DOLPHIN,
        KONSOLE,
        "org.kde.kwrite.desktop",
        "org.kde.discover.desktop",
    ]);
    let w = open(&mut h);
    let settle = |h: &mut Headless<Shell>| {
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(10));
            h.settle();
        }
    };
    settle(&mut h);
    h.save_png(w, dir.join("1-favourites.png")).unwrap();
    let panel = h.app().panel_windows()[0].unwrap();
    h.save_png(panel, dir.join("0-panel.png")).unwrap();
    h.key(w, key(Key::Tab));
    h.key(w, key(Key::Down));
    h.key(w, key(Key::Down));
    settle(&mut h);
    h.save_png(w, dir.join("2-all.png")).unwrap();
    h.type_text(w, "text");
    settle(&mut h);
    h.save_png(w, dir.join("3-search.png")).unwrap();
    h.key(w, key(Key::Escape));
    send(&mut h, Message::Context(DOLPHIN.into()));
    settle(&mut h);
    h.save_png(w, dir.join("4-context.png")).unwrap();
    send(&mut h, Message::Cancel);
    send(&mut h, Message::Tab(Tab::Places));
    settle(&mut h);
    h.save_png(w, dir.join("5-places.png")).unwrap();
    send(&mut h, Message::SessionMenu);
    settle(&mut h);
    h.save_png(w, dir.join("6-session.png")).unwrap();
    send(&mut h, Message::Cancel);
    let _ = effects();
}
