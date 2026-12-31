//! The notification server end to end on a private bus, with the shell
//! running headless: popups open as layer surfaces at their measured
//! height, stack above the panel, expire, close on a middle click or on
//! `CloseNotification`, and the history opens from the tray.

mod support;

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use caelum_shell::bus::{self, Bus};
use caelum_shell::widget::Msg;
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wisp::event::{MouseButton, PointerKind};
use wisp::{Anchor, Headless, Point, Size, SurfaceRole, WindowId};
use zbus::zvariant::Value;
use zbus::{Connection, MatchRule, MessageStream};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

fn config() -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![
                WidgetConfig::new("spacer").with("expand", true),
                WidgetConfig::new("system_tray").with("items", ["notifications"]),
            ],
            ..Panel::default()
        }],
        ..Config::default()
    }
}

/// Notification popups: window, margins (top, right, bottom, left), size.
fn popups(h: &Headless<Shell>) -> Vec<(WindowId, [i32; 4], Size)> {
    let mut v: Vec<_> = h
        .windows()
        .into_iter()
        .filter_map(|w| {
            let o = h.window_options(w)?;
            let SurfaceRole::Layer(l) = &o.role else {
                return None;
            };
            if !l.namespace.starts_with("caelum-notification:") {
                return None;
            }
            assert_eq!(l.anchor, Anchor::BOTTOM | Anchor::RIGHT);
            Some((w, l.margin, o.size))
        })
        .collect();
    v.sort_by_key(|p| p.1[2]);
    v
}

/// Runs the shell until `done` or five seconds pass.
fn until(h: &mut Headless<Shell>, done: impl Fn(&Headless<Shell>) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.settle();
        if done(h) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn notify(
    c: &Connection,
    summary: &str,
    body: &str,
    actions: &[&str],
    urgency: u8,
    timeout: i32,
) -> u32 {
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("urgency", Value::U8(urgency));
    let actions: Vec<&str> = actions.to_vec();
    let r = support::bounded(c.call_method(
        Some(NAME),
        PATH,
        Some(NAME),
        "Notify",
        &(
            "Test App",
            0u32,
            "dialog-information",
            summary,
            body,
            actions,
            hints,
            timeout,
        ),
    ))
    .unwrap();
    r.body().deserialize::<u32>().unwrap()
}

/// The next signal from the server, while the shell keeps running.
fn signal(h: &mut Headless<Shell>, s: &mut MessageStream) -> (String, u32, u32) {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.settle();
        let next = async_io::block_on(futures_lite::future::or(async { s.next().await }, async {
            async_io::Timer::after(Duration::from_millis(5)).await;
            None
        }));
        if let Some(Ok(m)) = next {
            let member = m.header().member().unwrap().to_string();
            let (id, reason) = match member.as_str() {
                "NotificationClosed" => m.body().deserialize::<(u32, u32)>().unwrap(),
                _ => (m.body().deserialize::<(u32, String)>().unwrap().0, 0),
            };
            return (member, id, reason);
        }
    }
    panic!("no signal");
}

#[test]
fn popups_stack_expire_close_and_the_history_opens() {
    let daemon = support::PrivateBus::start("notify");
    bus::set_address(Bus::Session, daemon.address.clone());
    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let panel = h.app().panel_windows()[0].unwrap();

    let client = support::bounded(async {
        zbus::connection::Builder::address(daemon.address.as_str())?
            .build()
            .await
    })
    .unwrap();
    let owned = |c: &Connection| {
        support::bounded(c.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(NAME,),
        ))
        .unwrap()
        .body()
        .deserialize::<bool>()
        .unwrap()
    };
    assert!(until(&mut h, |_| owned(&client)), "the shell took the name");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(NAME)
        .unwrap()
        .build();
    let mut signals =
        support::bounded(MessageStream::for_match_rule(rule, &client, Some(64))).unwrap();

    let info = support::bounded(client.call_method(
        Some(NAME),
        PATH,
        Some(NAME),
        "GetServerInformation",
        &(),
    ))
    .unwrap()
    .body()
    .deserialize::<(String, String, String, String)>()
    .unwrap();
    assert_eq!(info.0, "Caelum");

    // Two popups: the first lowest, 36 px above the panel; the second
    // 18 px above it; each exactly as tall as its card.
    let a = notify(
        &client,
        "Hello",
        "<b>World</b> &amp; more",
        &["default", "Open"],
        1,
        400,
    );
    let b = notify(
        &client,
        "A longer one",
        "This body wraps onto several lines because it is long enough to need them in a 324 px card.",
        &["later", "Remind me later"],
        1,
        60_000,
    );
    assert_eq!((a, b), (1, 2));
    assert!(until(&mut h, |h| popups(h).len() == 2), "both popups open");
    let p = popups(&h);
    let (h1, h2) = (p[0].2.h, p[1].2.h);
    assert_eq!(p[0].1, [0, 36, 36, 0]);
    assert_eq!(p[1].1, [0, 36, 36 + h1.round() as i32 + 18, 0]);
    assert!(p.iter().all(|x| x.2.w == 324.0));
    assert!(
        h1 > 50.0 && h2 > h1,
        "measured: {h1} then {h2} (more text, actions)"
    );
    let shots =
        std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/caelum-tray-test");
    h.save_png(p[1].0, shots.join("notification-popup.png"))
        .unwrap();

    // The first expires after 400 ms; the second moves down into its place.
    assert_eq!(
        signal(&mut h, &mut signals),
        ("NotificationClosed".to_owned(), a, 1)
    );
    assert!(
        until(&mut h, |h| popups(h).first().map(|p| p.1)
            == Some([0, 36, 36, 0])),
        "{:?}",
        popups(&h)
    );

    // A middle click on its body dismisses it.
    let (w, _, size) = popups(&h)[0];
    let at = Point::new(60.0, size.h / 2.0);
    h.pointer(w, PointerKind::Down(MouseButton::Middle), at);
    h.pointer(w, PointerKind::Up(MouseButton::Middle), at);
    assert_eq!(
        signal(&mut h, &mut signals),
        ("NotificationClosed".to_owned(), b, 2)
    );
    assert!(until(&mut h, |h| popups(h).is_empty()));

    // A critical one never expires; its application closes it.
    let c = notify(&client, "Battery low", "Plug in now.", &[], 2, 300);
    assert!(until(&mut h, |h| popups(h).len() == 1));
    std::thread::sleep(Duration::from_millis(400));
    h.settle();
    assert_eq!(popups(&h).len(), 1, "critical stays");
    h.save_png(popups(&h)[0].0, shots.join("notification-critical.png"))
        .unwrap();
    support::bounded(client.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &(c,)))
        .unwrap();
    assert_eq!(
        signal(&mut h, &mut signals),
        ("NotificationClosed".to_owned(), c, 3)
    );
    assert!(until(&mut h, |h| popups(h).is_empty()));

    // The tray icon (unread) opens the history.
    let tray = h.app().slot_rect(1).unwrap();
    h.click(panel, Point::new(tray.x + tray.w / 2.0, 23.0));
    let (_, history, _) = h.app().open_popup().expect("the history opened");
    h.save_png(history, shots.join("notification-history.png"))
        .unwrap();
    h.save_png(panel, shots.join("notification-panel.png"))
        .unwrap();
    // The bell stays while the history it opened is on screen.
    let bell = h.app().slot_rect(1).unwrap();
    assert_eq!(bell, tray, "nothing moves under the pointer");
    h.send(Msg::ClosePopup);

    // Any number of actions: the buttons take further lines.
    let many: Vec<String> = (0..9).map(|i| format!("Action {i}")).collect();
    let many: Vec<&str> = many.iter().flat_map(|a| [a.as_str(), a.as_str()]).collect();
    let few = notify(&client, "Choose", "", &many[..4], 2, 0);
    assert!(until(&mut h, |h| popups(h).len() == 1));
    let one_line = popups(&h)[0].2.h;
    let all = notify(&client, "Choose", "", &many, 2, 0);
    assert!(until(&mut h, |h| popups(h).len() == 2));
    let more = popups(&h).iter().map(|p| p.2.h).fold(0.0, f32::max);
    assert!(more > one_line + 40.0, "{one_line} then {more}");
    for id in [few, all] {
        support::bounded(client.call_method(
            Some(NAME),
            PATH,
            Some(NAME),
            "CloseNotification",
            &(id,),
        ))
        .unwrap();
    }
    assert!(until(&mut h, |h| popups(h).is_empty()));

    // A pile of them, most waiting for room: the panel draws as fast as
    // before (it laid all of them out with each of its frames), and Clear
    // All takes them away without opening each one's successors.
    let panel_time = |h: &mut Headless<Shell>| {
        let t = Instant::now();
        for _ in 0..20 {
            h.send(Msg::Redraw);
        }
        t.elapsed()
    };
    let before = panel_time(&mut h);
    // Unread, the signals of so many would hold up the client.
    drop(signals);
    let long = "Something happened, and here is all it had to say about it. ".repeat(40);
    for i in 0..120 {
        notify(&client, &format!("Number {i}"), &long, &[], 2, 0);
    }
    assert!(until(&mut h, |h| popups(h).len() >= 3), "some of the pile");
    for _ in 0..40 {
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    let piled = panel_time(&mut h);
    println!("20 frames of the panel: {before:?}, then {piled:?}");
    assert!(
        piled < before * 10 + Duration::from_millis(400),
        "{before:?} then {piled:?}"
    );
    let tray = h.app().slot_rect(1).unwrap();
    h.click(panel, Point::new(tray.x + tray.w / 2.0, 23.0));
    let (_, history, _) = h.app().open_popup().expect("the history opened");
    let width = h.window_options(history).unwrap().size.w;
    let last = *h.windows().iter().max().unwrap();
    h.click(history, Point::new(width - 40.0, 22.0));
    assert!(until(&mut h, |h| popups(h).is_empty()), "all cleared");
    h.send(Msg::ClosePopup);
    notify(&client, "After", "", &[], 2, 0);
    assert!(until(&mut h, |h| popups(h).len() == 1));
    let next = popups(&h)[0].0;
    assert!(next.0 - last.0 < 10, "{} windows opened", next.0 - last.0);
}
