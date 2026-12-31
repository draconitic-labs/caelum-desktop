//! The input method item against a stand-in Fcitx 5 controller on a
//! private bus (signatures from fcitx5's `src/modules/dbus/dbusmodule.cpp`):
//! the item appears when `org.fcitx.Fcitx5` is owned, its popup lists the
//! current group's input methods by name, a click switches with
//! `SetCurrentIM`, and the item goes passive when Fcitx leaves.

mod support;

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use caelum_shell::bus::{self, Bus};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wisp::event::PointerKind;
use wisp::{Headless, Point};

struct Fcitx {
    current: Arc<Mutex<String>>,
}

#[zbus::interface(name = "org.fcitx.Fcitx.Controller1")]
impl Fcitx {
    fn current_input_method_group(&self) -> String {
        "Default".into()
    }
    fn input_method_group_info(&self, group: String) -> (String, Vec<(String, String)>) {
        assert_eq!(group, "Default");
        (
            "us".into(),
            vec![
                ("keyboard-us".into(), String::new()),
                ("mozc".into(), String::new()),
            ],
        )
    }
    fn available_input_methods(
        &self,
    ) -> Vec<(String, String, String, String, String, String, bool)> {
        let e = |id: &str, name: &str| {
            (
                id.into(),
                name.into(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                false,
            )
        };
        vec![
            e("keyboard-us", "English (US)"),
            e("mozc", "Mozc"),
            e("pinyin", "Pinyin"),
        ]
    }
    fn current_input_method(&self) -> String {
        self.current.lock().unwrap().clone()
    }
    #[zbus(name = "SetCurrentIM")]
    fn set_current_im(&self, im: String) {
        *self.current.lock().unwrap() = im;
    }
}

fn config() -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![
                WidgetConfig::new("spacer").with("expand", true),
                WidgetConfig::new("system_tray").with("items", ["input_method"]),
            ],
            ..Panel::default()
        }],
        ..Config::default()
    }
}

fn run_until(
    h: &mut Headless<Shell>,
    what: &str,
    mut done: impl FnMut(&mut Headless<Shell>) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn fcitx_input_methods_are_listed_and_switched() {
    let daemon = support::PrivateBus::start("im");
    bus::set_address(Bus::Session, daemon.address.clone());
    let shots = PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/caelum-tray-test");
    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let panel = h.app().panel_windows()[0].unwrap();
    h.settle();
    // No Fcitx: the item is passive, so only the arrow shows.
    let tray = h.app().slot_rect(1).unwrap();
    assert!((tray.w - 30.0).abs() < 1.0, "the arrow alone: {tray:?}");
    run_until(&mut h, "the arrow's icon", |h| {
        cell(h, panel).iter().any(|&a| a > 0)
    });
    std::thread::sleep(Duration::from_millis(100));
    h.settle();
    let arrow = cell(&h, panel);

    let current = Arc::new(Mutex::new("keyboard-us".to_owned()));
    let fcitx = support::bounded(async {
        zbus::connection::Builder::address(daemon.address.as_str())?
            .serve_at(
                "/controller",
                Fcitx {
                    current: current.clone(),
                },
            )?
            .name("org.fcitx.Fcitx5")?
            .build()
            .await
    })
    .unwrap();
    run_until(&mut h, "the keyboard icon in place of the arrow", |h| {
        cell(h, panel) != arrow
    });
    let tray = h.app().slot_rect(1).unwrap();
    h.click(panel, Point::new(tray.x + 15.0, 23.0));
    run_until(&mut h, "the popup", |h| h.app().open_popup().is_some());
    let (_, popup, _) = h.app().open_popup().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    h.settle();
    h.save_png(popup, shots.join("input-method-popup.png"))
        .unwrap();

    // Rows: the title, then one button per input method.
    let row_y = |i: f32| 12.0 + 26.0 * (i + 1.0) + 12.0;
    h.click(popup, Point::new(60.0, row_y(1.0)));
    run_until(&mut h, "SetCurrentIM", |_| {
        *current.lock().unwrap() == "mozc"
    });

    drop(fcitx);
    h.send(caelum_shell::widget::Msg::ClosePopup);
    // The pointer left on the cell would draw it highlighted.
    h.pointer(panel, PointerKind::Move, Point::new(5.0, 5.0));
    std::thread::sleep(Duration::from_millis(300));
    h.settle();
    h.save_png(panel, shots.join("input-method-panel-after.png"))
        .unwrap();
    run_until(&mut h, "the arrow again", |h| cell(h, panel) == arrow);
}

/// The tray cell's red channel, quantized, row by row: tells the arrow from the
/// keyboard icon.
fn cell(h: &Headless<Shell>, panel: wisp::WindowId) -> Vec<u8> {
    let r = h.app().slot_rect(1).unwrap();
    let mut v = Vec::new();
    for y in 8..38 {
        for x in r.x as i32..(r.x + r.w) as i32 {
            v.push(h.pixel(panel, x, y).map_or(0, |c| c.r / 32));
        }
    }
    v
}
