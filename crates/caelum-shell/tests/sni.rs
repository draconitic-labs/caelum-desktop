//! StatusNotifierItem on a private bus: the shell's watcher takes the name,
//! the host sees an application's item come and go, its properties and
//! pixmap arrive, and its DBusMenu is fetched and clicked.

mod support;

use caelum_shell::bus::{self, Bus};
use caelum_shell::widgets::system_tray::sni::{self, HostEvent, menu, watcher};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;
use zbus::zvariant::{ObjectPath, OwnedValue, Type, Value};

struct FakeItem;

/// `(sa(iiay)ss)`: icon name, pixmaps, title, text.
type ToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl FakeItem {
    #[zbus(property)]
    fn id(&self) -> String {
        "fake-app".into()
    }
    #[zbus(property)]
    fn title(&self) -> String {
        "Fake App".into()
    }
    #[zbus(property)]
    fn status(&self) -> String {
        "NeedsAttention".into()
    }
    #[zbus(property)]
    fn category(&self) -> String {
        "Communications".into()
    }
    #[zbus(property)]
    fn icon_name(&self) -> String {
        String::new()
    }
    /// Two frames: 16 px and 48 px; the host wants the smallest ≥ 32.
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        vec![
            (16, 16, vec![0xff; 16 * 16 * 4]),
            (48, 48, vec![0x80; 48 * 48 * 4]),
        ]
    }
    #[zbus(property)]
    fn tool_tip(&self) -> ToolTip {
        (
            String::new(),
            vec![],
            "Fake".into(),
            "<b>3</b> new &amp; unread".into(),
        )
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked("/MenuBar")
    }
}

#[derive(Serialize, Type)]
struct Layout(i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn props(kv: &[(&str, Value<'static>)]) -> HashMap<String, OwnedValue> {
    kv.iter()
        .map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap()))
        .collect()
}

fn child(id: i32, kv: &[(&str, Value<'static>)]) -> OwnedValue {
    let s = zbus::zvariant::StructureBuilder::new()
        .add_field(id)
        .add_field(props(kv))
        .add_field(Vec::<OwnedValue>::new())
        .build()
        .unwrap();
    OwnedValue::try_from(Value::Structure(s)).unwrap()
}

struct FakeMenu {
    clicked: mpsc::Sender<i32>,
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl FakeMenu {
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }
    fn get_layout(&self, _parent: i32, _depth: i32, _props: Vec<String>) -> (u32, Layout) {
        let root = Layout(
            0,
            props(&[("children-display", Value::from("submenu"))]),
            vec![
                child(
                    1,
                    &[
                        ("label", Value::from("_Open")),
                        ("icon-name", Value::from("document-open")),
                    ],
                ),
                child(2, &[("type", Value::from("separator"))]),
                child(3, &[("label", Value::from("_Quit"))]),
            ],
        );
        (7, root)
    }
    fn event(&self, id: i32, kind: String, _data: OwnedValue, _timestamp: u32) {
        if kind == "clicked" {
            let _ = self.clicked.send(id);
        }
    }
}

#[test]
fn items_register_show_their_properties_and_menus_and_leave() {
    let daemon = support::PrivateBus::start("sni");
    bus::set_address(Bus::Session, daemon.address.clone());
    let wait = Duration::from_secs(5);

    // The shell: watcher and host.
    let (tx, events) = mpsc::channel();
    let mut host = sni::Host::default();
    host.start(move |e| tx.send(e).unwrap(), true);
    let (tx, owners) = mpsc::channel();
    let _w = bus::watch_name(Bus::Session, watcher::NAME, move |o| {
        let _ = tx.send(o);
    });
    while owners.recv_timeout(wait).unwrap().is_none() {}

    // An application on its own connection registers its item by path.
    let (clicked_tx, clicked) = mpsc::channel();
    let app = support::bounded(async {
        let conn = zbus::connection::Builder::address(daemon.address.as_str())?
            .serve_at("/StatusNotifierItem", FakeItem)?
            .serve_at(
                "/MenuBar",
                FakeMenu {
                    clicked: clicked_tx,
                },
            )?
            .build()
            .await?;
        conn.call_method(
            Some(watcher::NAME),
            watcher::PATH,
            Some(watcher::IFACE),
            "RegisterStatusNotifierItem",
            &("/StatusNotifierItem",),
        )
        .await?;
        zbus::Result::Ok(conn)
    })
    .unwrap();
    let unique = app.unique_name().unwrap().to_string();
    let id = match events.recv_timeout(wait).unwrap() {
        HostEvent::Added(id) => id,
        HostEvent::Removed(id) => panic!("removed {id}"),
    };
    assert_eq!(id, format!("{unique}/StatusNotifierItem"));
    let (service, path) = watcher::split_id(&id);

    // Its properties, with the 48 px frame chosen for 32 px and hashed.
    let (tx, rx) = mpsc::channel();
    let (s, p) = (service.to_owned(), path.to_owned());
    bus::run(
        async move { sni::fetch(&s, &p, None, None).await },
        move |r| tx.send(r).unwrap(),
    )
    .detach();
    let (iface, props) = rx.recv_timeout(wait).unwrap().expect("properties");
    assert_eq!(iface, "org.kde.StatusNotifierItem");
    assert_eq!(props.title.as_deref(), Some("Fake App"));
    assert_eq!(props.status.as_deref(), Some("NeedsAttention"));
    assert_eq!(props.menu.as_deref(), Some("/MenuBar"));
    let frame = props.icon.and_then(|i| i.frame).expect("pixmap");
    assert_eq!(
        (frame.width, frame.height, frame.argb.len()),
        (48, 48, 48 * 48 * 4)
    );
    assert_eq!(
        props.tooltip,
        Some(("Fake".into(), "3 new & unread".into()))
    );

    // Only what a signal names is refetched.
    let (tx, rx) = mpsc::channel();
    let (s, p) = (service.to_owned(), path.to_owned());
    bus::run(
        async move { sni::fetch(&s, &p, None, Some(&["ToolTip"])).await },
        move |r| tx.send(r).unwrap(),
    )
    .detach();
    let (_, only) = rx.recv_timeout(wait).unwrap().unwrap();
    assert!(only.tooltip.is_some() && only.title.is_none() && only.icon.is_none());

    // Its menu, then a click on Quit.
    let (tx, rx) = mpsc::channel();
    bus::run(
        menu::fetch(service.to_owned(), "/MenuBar".into(), 0),
        move |n| tx.send(n).unwrap(),
    )
    .detach();
    let root = rx.recv_timeout(wait).unwrap().expect("menu");
    let shown: Vec<String> = root.shown().iter().map(|n| n.label.clone()).collect();
    assert_eq!(shown, ["Open", "", "Quit"]);
    menu::event(service, "/MenuBar", 3, "clicked");
    assert_eq!(clicked.recv_timeout(wait).unwrap(), 3);

    // The application quits: its item goes.
    drop(app);
    match events.recv_timeout(wait).unwrap() {
        HostEvent::Removed(gone) => assert_eq!(gone, id),
        HostEvent::Added(other) => panic!("added {other}"),
    }
}
