//! The user's tray headless on a private bus: every built-in item, the
//! user's `shown` and `hidden` lists, an application's StatusNotifierItem
//! in the panel with its DBusMenu opened by a right click, and the hidden
//! items behind the arrow. Screenshots go to `~/.cache/caelum-tray-test/`.

mod support;

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use caelum_shell::bus::{self, Bus};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::event::{MouseButton, PointerKind};
use wisp::{Headless, Point};
use zbus::zvariant::{ObjectPath, OwnedValue, Type, Value};

const ITEMS: [&str; 13] = [
    "notifications",
    "clipboard",
    "volume",
    "display",
    "devices",
    "network",
    "input_method",
    "dwell_clicker",
    "media",
    "kdeconnect",
    "vault",
    "nordvpn",
    "weather",
];

fn config() -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![
                WidgetConfig::new("spacer").with("expand", true),
                WidgetConfig::new("system_tray")
                    .with("items", ITEMS)
                    .with("hidden", ["volume"])
                    .with(
                        "shown",
                        ["Xwayland Video Bridge_pipewireToXProxy", "clipboard"],
                    ),
            ],
            ..Panel::default()
        }],
        ..Config::default()
    }
}

struct App;

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl App {
    #[zbus(property)]
    fn id(&self) -> String {
        "org.kde.discover".into()
    }
    #[zbus(property)]
    fn title(&self) -> String {
        "Discover".into()
    }
    #[zbus(property)]
    fn status(&self) -> String {
        "Active".into()
    }
    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".into()
    }
    #[zbus(property)]
    fn icon_name(&self) -> String {
        "plasmadiscover".into()
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked("/MenuBar")
    }
}

#[derive(Serialize, Type)]
struct Layout(i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn child(id: i32, kv: &[(&str, Value<'static>)]) -> OwnedValue {
    let props: HashMap<String, OwnedValue> = kv
        .iter()
        .map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap()))
        .collect();
    let s = zbus::zvariant::StructureBuilder::new()
        .add_field(id)
        .add_field(props)
        .add_field(Vec::<OwnedValue>::new())
        .build()
        .unwrap();
    OwnedValue::try_from(Value::Structure(s)).unwrap()
}

struct Menu;

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }
    fn get_layout(&self, _parent: i32, _depth: i32, _props: Vec<String>) -> (u32, Layout) {
        let items = vec![
            child(
                1,
                &[
                    ("label", Value::from("_Check for Updates")),
                    ("icon-name", Value::from("view-refresh")),
                ],
            ),
            child(
                2,
                &[
                    ("label", Value::from("Show _Notifications")),
                    ("toggle-type", Value::from("checkmark")),
                    ("toggle-state", Value::I32(1)),
                ],
            ),
            child(3, &[("type", Value::from("separator"))]),
            child(
                4,
                &[
                    ("label", Value::from("_Quit")),
                    ("icon-name", Value::from("application-exit")),
                ],
            ),
        ];
        (1, Layout(0, HashMap::new(), items))
    }
    fn event(&self, _id: i32, _kind: String, _data: OwnedValue, _timestamp: u32) {}
}

fn run_for(h: &mut Headless<Shell>, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end {
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_tray_with_an_application_item_and_its_menu() {
    let daemon = support::PrivateBus::start("tray");
    bus::set_address(Bus::Session, daemon.address.clone());
    let shots = PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/caelum-tray-test");
    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let panel = h.app().panel_windows()[0].unwrap();
    run_for(&mut h, Duration::from_millis(200));

    let app = support::bounded(async {
        let conn = zbus::connection::Builder::address(daemon.address.as_str())?
            .serve_at("/StatusNotifierItem", App)?
            .serve_at("/MenuBar", Menu)?
            .build()
            .await?;
        conn.call_method(
            Some("org.kde.StatusNotifierWatcher"),
            "/StatusNotifierWatcher",
            Some("org.kde.StatusNotifierWatcher"),
            "RegisterStatusNotifierItem",
            &("/StatusNotifierItem",),
        )
        .await?;
        zbus::Result::Ok(conn)
    })
    .unwrap();
    run_for(&mut h, Duration::from_millis(300));
    h.save_png(panel, shots.join("tray-panel.png")).unwrap();

    // Panel: the application (ApplicationStatus) first, then clipboard
    // (shown), networks (always active, as Plasma's applet sets no status),
    // then the arrow; everything else is passive and hidden.
    let tray = h.app().slot_rect(1).unwrap();
    assert!(
        (tray.w - 120.0).abs() < 1.0,
        "three cells and the arrow: {tray:?}"
    );
    let first = Point::new(tray.x + 15.0, 23.0);
    h.pointer(panel, PointerKind::Down(MouseButton::Right), first);
    h.pointer(panel, PointerKind::Up(MouseButton::Right), first);
    let end = Instant::now() + Duration::from_secs(5);
    while h.app().open_popup().is_none() {
        assert!(Instant::now() < end, "the menu opened");
        run_for(&mut h, Duration::from_millis(10));
    }
    let (_, menu, catcher) = h.app().open_popup().unwrap();
    h.save_png(menu, shots.join("tray-sni-menu.png")).unwrap();
    h.click(catcher, Point::new(5.0, 5.0));

    // The arrow lists the hidden items.
    h.click(panel, Point::new(tray.x + tray.w - 15.0, 23.0));
    let (_, hidden, catcher) = h.app().open_popup().expect("the hidden items");
    h.save_png(hidden, shots.join("tray-hidden.png")).unwrap();
    h.click(catcher, Point::new(5.0, 5.0));
    run_for(&mut h, Duration::from_millis(20));
    assert!(h.app().open_popup().is_none(), "the hidden items closed");

    // Clipboard's popup, then a click on networks: the popup switches to
    // networks (a different size, so it reopens) instead of closing.
    h.click(panel, Point::new(tray.x + 45.0, 23.0));
    run_for(&mut h, Duration::from_millis(20));
    let (_, clip, _) = h.app().open_popup().expect("the clipboard popup");
    let clip_size = h.pixmap(clip).map(|p| (p.width, p.height));
    h.click(panel, Point::new(tray.x + 75.0, 23.0));
    run_for(&mut h, Duration::from_millis(20));
    let (_, net, _) = h.app().open_popup().expect("switched to networks, not closed");
    let net_size = h.pixmap(net).map(|p| (p.width, p.height));
    assert_ne!(clip_size, net_size, "the two popups differ in size");
    drop(app);
}
