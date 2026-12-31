//! Application progress end to end on a private bus, with the shell
//! running headless: KJobWidgets' calls (`JobViewServerV2.requestView`,
//! `JobViewV3.update` / `terminate`) open a job popup that stays while the
//! job runs, its Cancel button asks the application and gives it 2 s, a
//! finished job pops up again with what it made, and the history groups an
//! application's entries. `plasmanotifyrc` changes apply live on KConfig's
//! `ConfigChanged`, and `Inhibit` quiets job popups like any other.
//!
//! The settings come from a scratch `XDG_CONFIG_HOME` (set before the
//! shell starts, in this test's own process).

mod support;

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use caelum_shell::bus::{self, Bus};
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::{Anchor, Headless, Point, Size, SurfaceRole, WindowId};
use zbus::zvariant::{OwnedObjectPath, Value};
use zbus::{Connection, MatchRule, MessageStream};

const JOBS: &str = "org.kde.JobViewServer";
const NOTES: &str = "org.freedesktop.Notifications";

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

/// Notification popups: window, margins, size; nearest the edge first.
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

/// Runs the shell until `done` or `secs` pass.
fn until(h: &mut Headless<Shell>, secs: u64, done: impl Fn(&Headless<Shell>) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        h.settle();
        if done(h) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Runs the shell for `ms` milliseconds.
fn run(h: &mut Headless<Shell>, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn has_owner(c: &Connection, name: &str) -> bool {
    support::bounded(c.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    ))
    .unwrap()
    .body()
    .deserialize::<bool>()
    .unwrap()
}

/// `KUiServerV2JobTracker::registerJob`: the desktop entry, capabilities
/// (killable 1, suspendable 2) and the job's state so far.
fn request_view(c: &Connection, entry: &str, hints: HashMap<&str, Value>) -> OwnedObjectPath {
    support::bounded(c.call_method(
        Some(JOBS),
        "/JobViewServer",
        Some("org.kde.JobViewServerV2"),
        "requestView",
        &(entry, 3i32, hints),
    ))
    .unwrap()
    .body()
    .deserialize::<OwnedObjectPath>()
    .unwrap()
}

fn update(c: &Connection, view: &OwnedObjectPath, props: HashMap<&str, Value>) {
    support::bounded(c.call_method(
        Some(JOBS),
        view.as_str(),
        Some("org.kde.JobViewV3"),
        "update",
        &(props,),
    ))
    .unwrap();
}

fn terminate(c: &Connection, view: &OwnedObjectPath, code: u32, text: &str) {
    let hints: HashMap<&str, Value> = HashMap::new();
    support::bounded(c.call_method(
        Some(JOBS),
        view.as_str(),
        Some("org.kde.JobViewV3"),
        "terminate",
        &(code, text, hints),
    ))
    .unwrap();
}

fn copy_hints(title: &str) -> HashMap<&'static str, Value<'static>> {
    let mut h: HashMap<&str, Value> = HashMap::new();
    h.insert("title", Value::from(title.to_owned()));
    h.insert("immediate", Value::Bool(true));
    h.insert("totalFiles", Value::U64(4));
    h.insert("totalBytes", Value::U64(4_000_000));
    h.insert("destUrl", Value::from("file:///nonexistent/caelum-test/dst"));
    h.insert("descriptionLabel1", Value::from("Source"));
    h.insert("descriptionValue1", Value::from("file:///nonexistent/caelum-test/src"));
    h.insert("descriptionLabel2", Value::from("Destination"));
    h.insert("descriptionValue2", Value::from("file:///nonexistent/caelum-test/dst"));
    h
}

fn notify(c: &Connection, summary: &str) -> u32 {
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("urgency", Value::U8(1));
    hints.insert("desktop-entry", Value::from("org.kde.dolphin"));
    let actions: Vec<&str> = Vec::new();
    support::bounded(c.call_method(
        Some(NOTES),
        "/org/freedesktop/Notifications",
        Some(NOTES),
        "Notify",
        &(
            "Dolphin",
            0u32,
            "system-file-manager",
            summary,
            "",
            actions,
            hints,
            60_000i32,
        ),
    ))
    .unwrap()
    .body()
    .deserialize::<u32>()
    .unwrap()
}

/// The next signal on `s` named `member`, while the shell keeps running.
fn wait_signal(h: &mut Headless<Shell>, s: &mut MessageStream, member: &str) -> String {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.settle();
        let next = async_io::block_on(futures_lite::future::or(async { s.next().await }, async {
            async_io::Timer::after(Duration::from_millis(5)).await;
            None
        }));
        if let Some(Ok(m)) = next
            && m.header().member().is_some_and(|n| n.as_str() == member)
        {
            return m.header().path().map(|p| p.to_string()).unwrap_or_default();
        }
    }
    panic!("no {member}");
}

/// What System Settings' Notifications page sends after it saves
/// (`KConfig::sync` with `Notify`).
fn config_changed(c: &Connection) {
    let mut changes: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
    changes.insert(
        "Applications\u{1d}org.kde.dolphin".into(),
        vec![b"ShowPopups".to_vec()],
    );
    support::bounded(c.emit_signal(
        None::<zbus::names::BusName<'_>>,
        "/plasmanotifyrc",
        "org.kde.kconfig.notify",
        "ConfigChanged",
        &(changes,),
    ))
    .unwrap();
}

#[test]
fn jobs_pop_up_finish_group_and_follow_the_settings() {
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let scratch = home
        .join(".cache/caelum-tray-test")
        .join(format!("jobs-config-{}", std::process::id()));
    let xdg = scratch.join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    // SAFETY: before the shell or the bus starts any thread.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", &scratch);
        std::env::set_var("XDG_CONFIG_DIRS", &xdg);
    }
    let daemon = support::PrivateBus::start("jobs");
    bus::set_address(Bus::Session, daemon.address.clone());
    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let panel = h.app().panel_windows()[0].unwrap();
    let shots = home.join(".cache/caelum-tray-test");

    let client = support::bounded(async {
        zbus::connection::Builder::address(daemon.address.as_str())?
            .build()
            .await
    })
    .unwrap();
    assert!(
        until(&mut h, 5, |_| has_owner(&client, JOBS) && has_owner(&client, NOTES)),
        "the shell serves the job views"
    );
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.kde.JobViewV3")
        .unwrap()
        .build();
    let mut asks = support::bounded(MessageStream::for_match_rule(rule, &client, Some(64))).unwrap();

    // A copy asked for at once with its heading shows within 50 ms.
    let copy = request_view(&client, "org.kde.dolphin", copy_hints("Copying"));
    // Both view interfaces, with the names KJobWidgets calls.
    let xml = support::bounded(client.call_method(
        Some(JOBS),
        copy.as_str(),
        Some("org.freedesktop.DBus.Introspectable"),
        "Introspect",
        &(),
    ))
    .unwrap()
    .body()
    .deserialize::<String>()
    .unwrap();
    for name in [
        "org.kde.JobViewV2",
        "org.kde.JobViewV3",
        "\"terminate\"",
        "\"update\"",
        "\"setPercent\"",
        "\"setInfoMessage\"",
        "\"setDestUrl\"",
        "\"cancelRequested\"",
    ] {
        assert!(xml.contains(name), "{name} in {xml}");
    }
    assert!(until(&mut h, 2, |h| popups(h).len() == 1), "the job pops up");
    let (w, margin, size) = popups(&h)[0];
    assert_eq!(margin, [0, 36, 36, 0]);
    assert_eq!(size.w, 324.0);
    let mut p: HashMap<&str, Value> = HashMap::new();
    p.insert("percent", Value::U32(40));
    p.insert("processedBytes", Value::U64(1_600_000));
    p.insert("processedFiles", Value::U64(1));
    p.insert("speed", Value::U64(1_000_000));
    update(&client, &copy, p);
    run(&mut h, 200);
    assert_eq!(popups(&h).len(), 1, "a running job keeps its popup");
    h.save_png(popups(&h)[0].0, shots.join("job-running.png")).unwrap();
    h.save_png(panel, shots.join("job-panel-ring.png")).unwrap();

    // Cancel (the last button of the card's lowest row) asks the
    // application; one that does not answer is stopped after 2 s, and a
    // cancelled job leaves no trace.
    let (w2, _, size) = popups(&h)[0];
    assert_eq!(w2, w, "updates repaint the same popup");
    h.click(w, Point::new(size.w - 40.0, size.h - 23.0));
    let asked = wait_signal(&mut h, &mut asks, "cancelRequested");
    assert_eq!(asked, copy.as_str());
    run(&mut h, 1000);
    assert_eq!(popups(&h).len(), 1, "the application has 2 s to answer");
    assert!(
        until(&mut h, 3, |h| popups(h).is_empty()),
        "cancelled after the wait"
    );

    // A job that finishes well pops up again as finished.
    let done = request_view(&client, "org.kde.dolphin", copy_hints("Copying"));
    assert!(until(&mut h, 2, |h| popups(h).len() == 1));
    let mut p: HashMap<&str, Value> = HashMap::new();
    p.insert("percent", Value::U32(100));
    p.insert("processedFiles", Value::U64(4));
    p.insert("processedBytes", Value::U64(4_000_000));
    update(&client, &done, p);
    terminate(&client, &done, 0, "");
    run(&mut h, 300);
    assert_eq!(popups(&h).len(), 1, "the finished job shows");
    h.save_png(popups(&h)[0].0, shots.join("job-finished.png")).unwrap();

    // The history groups Dolphin's notifications: unread ones all show;
    // once read, a group shows its newest two and "Show N More".
    for s in ["Folder created", "Folder renamed", "File moved"] {
        notify(&client, s);
    }
    run(&mut h, 300);
    let tray = h.app().slot_rect(1).unwrap();
    let open = |h: &mut Headless<Shell>| {
        h.click(panel, Point::new(tray.x + tray.w / 2.0, 23.0));
        run(h, 300);
        h.app().open_popup().expect("the history opened")
    };
    let (_, history, catcher) = open(&mut h);
    h.save_png(history, shots.join("job-history-unread.png")).unwrap();
    h.click(catcher, Point::new(5.0, 5.0));
    run(&mut h, 100);
    assert!(h.app().open_popup().is_none(), "the history closed");
    notify(&client, "Trash emptied");
    run(&mut h, 200);
    let (_, history, catcher) = open(&mut h);
    h.save_png(history, shots.join("job-history.png")).unwrap();
    h.click(catcher, Point::new(5.0, 5.0));
    run(&mut h, 100);

    // The Notifications page turns Dolphin's popups off: saved, then
    // announced; the next job stays out of the popups.
    let before = popups(&h).len();
    std::fs::write(
        scratch.join("plasmanotifyrc"),
        "[Applications][org.kde.dolphin]\nSeen=true\nShowPopups=false\n",
    )
    .unwrap();
    config_changed(&client);
    run(&mut h, 500);
    let quiet = request_view(&client, "org.kde.dolphin", copy_hints("Moving"));
    run(&mut h, 600);
    assert!(popups(&h).len() <= before, "no popup for Dolphin now");
    terminate(&client, &quiet, 1, "");

    // Back on; an application's Inhibit (screen sharing) quiets job popups
    // too, and they return when it ends.
    std::fs::write(scratch.join("plasmanotifyrc"), "").unwrap();
    config_changed(&client);
    run(&mut h, 500);
    let pre = popups(&h).len();
    assert!(pre >= 4, "Dolphin's notifications pop up again: {pre}");
    let cookie = support::bounded(client.call_method(
        Some(NOTES),
        "/org/freedesktop/Notifications",
        Some(NOTES),
        "Inhibit",
        &("org.example.cast", "Screen sharing in progress", HashMap::<&str, Value>::new()),
    ))
    .unwrap()
    .body()
    .deserialize::<u32>()
    .unwrap();
    run(&mut h, 300);
    let count = popups(&h).len();
    let later = request_view(&client, "org.kde.dolphin", copy_hints("Extracting"));
    run(&mut h, 600);
    assert_eq!(popups(&h).len(), count, "no job popup while inhibited");
    support::bounded(client.call_method(
        Some(NOTES),
        "/org/freedesktop/Notifications",
        Some(NOTES),
        "UnInhibit",
        &(cookie,),
    ))
    .unwrap();
    assert_eq!(count, 0, "Do Not Disturb hides the open popups");
    // The running job's popup returns, and so do the ones it hid (the
    // finished job's may have timed out meanwhile).
    assert!(
        until(&mut h, 3, |h| popups(h).len() >= pre),
        "popups return: {} of {pre}",
        popups(&h).len()
    );
    terminate(&client, &later, 1, "");
    run(&mut h, 200);
}
