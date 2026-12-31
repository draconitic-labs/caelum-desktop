//! Clipboard history driven headless: selections from the compositor, the
//! tray popup, Meta+V's menu at the pointer with keyboard picking, and the
//! saved history.

mod support;

use caelum_config::{Action, Config, Panel, WidgetConfig};
use caelum_ipc::Event;
use caelum_shell::bus::{self, Bus};
use caelum_shell::{Msg, Shell};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::event::{Key, KeyEvent, PointerKind};
use wisp::{Anchor, Headless, Point, SurfaceRole, WindowId};

fn config() -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![
                WidgetConfig::new("spacer").with("expand", true),
                WidgetConfig::new("system_tray").with("items", ["clipboard"]),
            ],
            ..Panel::default()
        }],
        ..Config::default()
    }
}

fn surface(h: &Headless<Shell>, namespace: &str) -> Option<(WindowId, Anchor, [i32; 4])> {
    h.windows().into_iter().find_map(|w| {
        let SurfaceRole::Layer(l) = &h.window_options(w)?.role else {
            return None;
        };
        (l.namespace == namespace).then_some((w, l.anchor, l.margin))
    })
}

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}

#[test]
fn history_popup_menu_at_the_pointer_and_saving() {
    let daemon = support::PrivateBus::start("clip");
    bus::set_address(Bus::Session, daemon.address.clone());
    let scratch = PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/caelum-tray-test");
    let state = scratch.join(format!("clip-state-{}", std::process::id()));
    // SAFETY: no other thread reads the environment yet.
    unsafe { std::env::set_var("XDG_STATE_HOME", &state) };

    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let panel = h.app().panel_windows()[0].unwrap();
    h.send(Msg::Ipc(vec![
        Event::Clipboard {
            text: "first entry".into(),
        },
        Event::Clipboard {
            text: "second entry\nwith a second line".into(),
        },
        Event::Clipboard { text: "   ".into() },
    ]));

    // The tray popup lists them, newest first.
    let tray = h.app().slot_rect(1).unwrap();
    h.click(panel, Point::new(tray.x + tray.w / 2.0, 23.0));
    let (_, popup, catcher) = h.app().open_popup().expect("the clipboard popup opened");
    h.save_png(popup, scratch.join("clipboard-popup.png"))
        .unwrap();
    h.click(catcher, Point::new(5.0, 5.0));

    // Meta+V: the catcher learns the pointer, the menu opens there.
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ClipboardMenu,
    }]));
    let (catcher, anchor, _) = surface(&h, "caelum-clipboard-catcher").expect("catcher");
    assert_eq!(anchor, Anchor::ALL);
    assert!(h.window_options(catcher).unwrap().invisible);
    h.pointer(catcher, PointerKind::Move, Point::new(500.0, 300.0));
    let (menu, anchor, margin) = surface(&h, "caelum-clipboard-menu").expect("menu");
    assert_eq!(
        (anchor, margin),
        (Anchor::TOP | Anchor::LEFT, [300, 0, 0, 500])
    );
    h.save_png(menu, scratch.join("clipboard-menu.png"))
        .unwrap();

    // Down, Enter: the older entry is picked and moves to the top.
    h.key(menu, key(Key::Down));
    h.key(menu, key(Key::Enter));
    assert!(
        surface(&h, "caelum-clipboard-menu").is_none()
            && surface(&h, "caelum-clipboard-catcher").is_none()
    );

    // Escape closes a menu without picking.
    h.send(Msg::Ipc(vec![Event::Action {
        action: Action::ClipboardMenu,
    }]));
    let (catcher, _, _) = surface(&h, "caelum-clipboard-catcher").unwrap();
    h.pointer(catcher, PointerKind::Move, Point::new(10.0, 10.0));
    let (menu, _, _) = surface(&h, "caelum-clipboard-menu").unwrap();
    h.key(menu, key(Key::Escape));
    assert!(surface(&h, "caelum-clipboard-menu").is_none());

    // Saved two seconds after the last change.
    let file = state.join("caelum/clipboard.json");
    let saved = |h: &mut Headless<Shell>, want: &[&str]| {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            h.settle();
            let is: Vec<String> = std::fs::read(&file)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            if is == want {
                break;
            }
            assert!(Instant::now() < end, "saved {is:?}, not {want:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    saved(&mut h, &["first entry", "second entry\nwith a second line"]);

    // Typing searches, as in Plasma's: Delete removes what is found, Enter
    // picks it, and Escape clears the search first.
    h.send(Msg::Ipc(vec![Event::Clipboard {
        text: "third entry".into(),
    }]));
    let open = |h: &mut Headless<Shell>| {
        h.send(Msg::Ipc(vec![Event::Action {
            action: Action::ClipboardMenu,
        }]));
        let (catcher, _, _) = surface(h, "caelum-clipboard-catcher").unwrap();
        h.pointer(catcher, PointerKind::Move, Point::new(10.0, 10.0));
        surface(h, "caelum-clipboard-menu").unwrap().0
    };
    let menu = open(&mut h);
    h.type_text(menu, "Second");
    h.save_png(menu, scratch.join("clipboard-search.png"))
        .unwrap();
    h.key(menu, key(Key::Delete));
    h.key(menu, key(Key::Escape));
    assert!(surface(&h, "caelum-clipboard-menu").is_some(), "still open");
    h.key(menu, key(Key::Escape));
    assert!(surface(&h, "caelum-clipboard-menu").is_none());
    let menu = open(&mut h);
    h.type_text(menu, "firstt");
    h.key(menu, key(Key::Backspace));
    h.key(menu, key(Key::Enter));
    assert!(surface(&h, "caelum-clipboard-menu").is_none());
    saved(&mut h, &["first entry", "third entry"]);
}
