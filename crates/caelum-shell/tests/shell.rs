//! The shell driven headless through wisp: the panel window, the layout in
//! config order, popups, compositor events and the sensor hub's gating.

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_ipc::{DesktopInfo, Event, WindowInfo};
use caelum_shell::{Msg, Shell};
use wisp::event::{Key, KeyEvent};
use wisp::{Anchor, Headless, Layer, Point, SurfaceRole, WindowId};

fn config() -> Config {
    let widgets = vec![
        WidgetConfig::new("launcher"),
        WidgetConfig::new("spacer").with("expand", true),
        WidgetConfig::new("pager"),
        WidgetConfig::new("separator"),
        WidgetConfig::new("clock").with("show_seconds", false),
        WidgetConfig::new("spacer").with("expand", true),
        WidgetConfig::new("no_such_widget"),
    ];
    Config {
        panels: vec![Panel {
            thickness: 46,
            background: caelum_config::Color::rgb(0, 0, 0),
            widgets,
            ..Panel::default()
        }],
        ..Config::default()
    }
}

fn shell() -> (Headless<Shell>, WindowId) {
    let h = Headless::without_window(Shell::new(config(), None), 1.0);
    let w = h.app().panel_windows()[0].expect("the panel opens once the outputs are known");
    (h, w)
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
fn the_panel_is_a_layer_surface_along_the_bottom_reserving_its_thickness() {
    let (h, w) = shell();
    let o = h.window_options(w).unwrap();
    let SurfaceRole::Layer(l) = &o.role else {
        panic!("not a layer surface")
    };
    assert_eq!(
        (l.layer, l.anchor, l.exclusive_zone, l.namespace.as_str()),
        (
            Layer::Top,
            Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            46,
            "caelum-panel"
        )
    );
    let px = h.pixmap(w).unwrap();
    assert_eq!((px.width, px.height), (1920, 46));
    assert_eq!(
        h.pixel(w, 400, 10).unwrap(),
        wisp::Color::BLACK,
        "the configured background, inside the first spacer"
    );
}

#[test]
fn widgets_keep_config_order_and_spacers_share_the_spare_length() {
    let (h, _) = shell();
    let r: Vec<_> = (0..7).map(|i| h.app().slot_rect(i).unwrap()).collect();
    // One desktop: the pager takes no room, as Plasma hides it.
    assert_eq!(r[2].w, 0.0, "{r:?}");
    let shown: Vec<_> = r
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 2)
        .map(|(_, r)| r)
        .collect();
    for pair in shown.windows(2) {
        assert!(pair[0].x + pair[0].w <= pair[1].x + 0.5, "in order: {r:?}");
    }
    assert!(
        (r[1].w - r[5].w).abs() <= 1.0 && r[1].w > 300.0,
        "the two spacers split the spare length: {r:?}"
    );
    assert!(r[3].w < 20.0, "a separator is a thin rule");
    let last = r[6];
    assert!(
        (last.x + last.w - 1920.0).abs() < 1.0,
        "the last widget ends at the panel's end"
    );
    assert!(
        shown.iter().all(|s| s.h == 46.0),
        "every widget spans the thickness"
    );
}

#[test]
fn a_popup_opens_against_its_widget_and_closes_on_escape_or_an_outside_click() {
    let (mut h, w) = shell();
    let clock = h.app().slot_rect(4).unwrap();
    h.click(w, Point::new(clock.x + clock.w / 2.0, 23.0));
    let (slot, popup, catcher) = h
        .app()
        .open_popup()
        .expect("the clock's placeholder opened its popup");
    assert_eq!(slot, 4);
    let SurfaceRole::Layer(l) = &h.window_options(popup).unwrap().role else {
        panic!()
    };
    assert_eq!(
        (l.layer, l.anchor),
        (Layer::Overlay, Anchor::BOTTOM | Anchor::LEFT)
    );
    let left = l.margin[3] as f32;
    assert!(
        left <= clock.x + clock.w / 2.0 && clock.x + clock.w / 2.0 <= left + 360.0,
        "covers its widget"
    );
    let opts = h.window_options(catcher).unwrap();
    assert!(opts.invisible);
    h.key(popup, key(Key::Escape));
    assert!(h.app().open_popup().is_none());
    assert!(
        !h.windows().contains(&popup) && !h.windows().contains(&catcher),
        "both windows closed"
    );

    h.click(w, Point::new(clock.x + clock.w / 2.0, 23.0));
    let (_, popup, catcher) = h.app().open_popup().unwrap();
    h.click(catcher, Point::new(100.0, 100.0));
    assert!(h.app().open_popup().is_none() && !h.windows().contains(&popup));

    // Clicking another widget swaps popups; clicking the same one closes it.
    let launcher = h.app().slot_rect(0).unwrap();
    h.click(w, Point::new(clock.x + 5.0, 23.0));
    h.click(w, Point::new(launcher.x + 5.0, 23.0));
    assert_eq!(h.app().open_popup().map(|p| p.0), Some(0));
    h.click(w, Point::new(launcher.x + 5.0, 23.0));
    assert!(h.app().open_popup().is_none());
}

#[test]
fn compositor_events_update_the_model_and_a_lock_pauses_the_sensors() {
    let (mut h, _) = shell();
    assert!(
        h.app().sensors_running(),
        "the clock asked for minute ticks"
    );
    let win = WindowInfo {
        id: 7,
        title: "Konsole".into(),
        ..WindowInfo::default()
    };
    h.send(Msg::Ipc(vec![Event::Snapshot {
        version: 1,
        windows: vec![win],
        desktops: vec![DesktopInfo {
            index: 0,
            name: "Desktop 2".into(),
        }],
        current_desktop: 0,
        active_window: Some(7),
        outputs: vec![],
        show_desktop: false,
        locked: false,
    }]));
    assert_eq!(h.app().desktop().window(7).unwrap().title, "Konsole");
    h.send(Msg::Ipc(vec![Event::Locked { locked: true }]));
    assert!(!h.app().sensors_running());
    h.send(Msg::Ipc(vec![Event::Locked { locked: false }]));
    assert!(h.app().sensors_running());
    h.send(Msg::IpcDown);
    assert!(!h.app().desktop().connected);
}

#[test]
fn a_panel_the_compositor_closes_comes_back_with_its_output() {
    let (mut h, w) = shell();
    h.compositor_closes(w);
    assert_eq!(h.app().panel_windows(), vec![None]);
    assert!(!h.app().sensors_running(), "nothing shown, nothing sampled");
    let outputs = h.outputs().to_vec();
    h.set_outputs(vec![]);
    assert_eq!(h.app().panel_windows(), vec![None], "no output, no panel");
    h.set_outputs(outputs);
    let again = h.app().panel_windows()[0].expect("reopened");
    assert_ne!(again, w);
    assert!(h.app().sensors_running());
}

#[test]
fn the_osd_is_replaced_in_place_and_hides_after_its_last_change() {
    use caelum_shell::osd::Osd;
    let (mut h, _) = shell();
    h.send(Msg::Osd(Osd::level("audio-volume-medium", 40)));
    let (w, _) = h.app().osd().expect("shown");
    let o = h.window_options(w).unwrap();
    let SurfaceRole::Layer(l) = &o.role else {
        panic!()
    };
    assert_eq!(
        (l.layer, l.anchor, l.namespace.as_str()),
        (Layer::Overlay, Anchor::BOTTOM, "caelum-osd")
    );
    assert!(o.click_through);
    let first = h.pixmap(w).unwrap().data.clone();

    h.send(Msg::Osd(Osd::level("audio-volume-high", 75)));
    let (again, osd) = h.app().osd().unwrap();
    assert_eq!(again, w, "a repeated key press reuses the surface");
    assert_eq!(osd, &Osd::level("audio-volume-high", 75));
    assert_ne!(h.pixmap(w).unwrap().data, first, "and redraws it");
    let png = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("osd.png");
    h.save_png(w, &png).unwrap();

    // The timeouts of earlier changes are stale; only the last one hides it.
    h.send(Msg::OsdHide(1));
    assert!(h.app().osd().is_some());
    h.send(Msg::OsdHide(2));
    assert!(h.app().osd().is_none() && !h.windows().contains(&w));

    h.send(Msg::Osd(Osd::level("display-brightness", 10)));
    let (w, _) = h.app().osd().unwrap();
    h.send(Msg::Osd(Osd::text(
        "media-playback-start",
        "A long track title by an artist with a long name",
    )));
    let (wide, _) = h.app().osd().unwrap();
    assert_ne!(wide, w, "longer content needs a wider surface");
    assert!(!h.windows().contains(&w));
}

/// Hovering a panel widget shows its tooltip after Plasma's 700 ms, in a
/// click-through strip along the panel; leaving hides it.
#[test]
fn a_panel_tooltip_shows_beside_the_panel_after_the_delay() {
    use wisp::event::PointerKind;
    let (mut h, w) = shell();
    let tips = |h: &Headless<Shell>| {
        h.windows()
            .into_iter()
            .filter(|&id| {
                h.window_options(id).is_some_and(
                    |o| matches!(&o.role, SurfaceRole::Layer(l) if l.namespace == "caelum-tooltip"),
                )
            })
            .collect::<Vec<_>>()
    };
    let launcher = h.app().slot_rect(0).unwrap();
    let at = Point::new(launcher.x + launcher.w / 2.0, 23.0);
    h.pointer(w, PointerKind::Move, at);
    assert!(tips(&h).is_empty(), "not before the delay");
    std::thread::sleep(std::time::Duration::from_millis(800));
    h.settle();
    let shown = tips(&h);
    assert_eq!(shown.len(), 1, "shown after the delay");
    let o = h.window_options(shown[0]).unwrap();
    let SurfaceRole::Layer(l) = &o.role else {
        panic!()
    };
    assert_eq!(
        (l.layer, l.anchor, l.exclusive_zone),
        (
            Layer::Overlay,
            Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            0
        ),
        "beside the panel, which keeps its exclusive zone"
    );
    assert!(o.click_through);
    let tip = h.tooltip(w).unwrap().tooltip;
    assert_eq!(tip.title, "Application Launcher");
    // A press hides it, as Plasma's does.
    h.pointer(w, PointerKind::Down(wisp::event::MouseButton::Left), at);
    assert!(tips(&h).is_empty());
    h.pointer(w, PointerKind::Up(wisp::event::MouseButton::Left), at);
    assert!(h.app().open_popup().is_some(), "and the click opens the popup");
    std::thread::sleep(std::time::Duration::from_millis(800));
    h.settle();
    assert!(tips(&h).is_empty(), "none while its popup is open");
}

/// A right click on a system monitor opens Plasma's context menu ("Open
/// System Monitor…") in its popup; a left click shows the chart instead.
#[test]
fn a_right_click_on_a_monitor_opens_its_menu() {
    use wisp::event::{MouseButton, PointerKind};
    let config = Config {
        panels: vec![Panel {
            thickness: 46,
            widgets: vec![
                WidgetConfig::new("system_monitor")
                    .with("face", "pie")
                    .with("sensors", vec!["cpu/all/usage"]),
            ],
            ..Panel::default()
        }],
        ..Config::default()
    };
    let mut h = Headless::without_window(Shell::new(config, None), 1.0);
    let w = h.app().panel_windows()[0].unwrap();
    let r = h.app().slot_rect(0).unwrap();
    let at = Point::new(r.x + r.w / 2.0, 23.0);
    let right = |h: &mut Headless<Shell>| {
        h.pointer(w, PointerKind::Down(MouseButton::Right), at);
        h.pointer(w, PointerKind::Up(MouseButton::Right), at);
    };
    let size = |h: &Headless<Shell>| {
        let (_, popup, _) = h.app().open_popup().expect("a popup is open");
        let px = h.pixmap(popup).unwrap();
        (px.width, px.height)
    };
    right(&mut h);
    assert_eq!(size(&h), (230, 48), "the menu");
    // From the chart too, and again while the menu is open.
    h.key(h.app().open_popup().unwrap().1, key(Key::Escape));
    h.click(w, at);
    assert_eq!(size(&h), (238, 235), "the pie's popup");
    right(&mut h);
    assert_eq!(size(&h), (230, 48));
    right(&mut h);
    assert_eq!(size(&h), (230, 48));
    h.click(w, at);
    assert_eq!(size(&h), (238, 235), "a left click shows the chart");
}
