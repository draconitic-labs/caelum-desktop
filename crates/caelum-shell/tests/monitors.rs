//! The monitor widgets on the user's panel, driven headless with the
//! machine's real sensors: sizes, colours, popups, and the redraw area of
//! an idle tick. Frames are written to `~/.cache/caelum-mon-test/` to be
//! looked at.

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wisp::{Color, Headless, Point, WindowId};

fn out_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME is set");
    let d = PathBuf::from(home).join(".cache/caelum-mon-test");
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn colors(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// The user's monitors as the importer writes them.
fn widgets() -> Vec<WidgetConfig> {
    let core_colors = [
        "#6c53a6", "#9553a6", "#a6538d", "#a65364", "#a66c53", "#a69553", "#8da653", "#64a653",
        "#53a66c", "#53a695", "#538da6", "#5364a6",
    ];
    let mut cores: Vec<(String, String)> = core_colors
        .iter()
        .enumerate()
        .map(|(i, c)| (format!("cpu/cpu{i}/usage"), (*c).to_owned()))
        .collect();
    cores.push(("cpu/cpu.*/usage".into(), "#6c53a6".into()));
    vec![
        WidgetConfig::new("system_monitor")
            .with("face", "pie")
            .with("title", "Memory Usage")
            .with("sensors", ["memory/physical/used"])
            .with("total_sensors", ["memory/physical/usedPercent"])
            .with("low_priority_sensors", ["memory/physical/total"])
            .with("colors", colors(&[("memory/physical/used", "#6c53a6")])),
        WidgetConfig::new("system_monitor")
            .with("face", "bar")
            .with("title", "Individual Core Usage")
            .with("sensors", ["cpu/cpu.*/usage"])
            .with("total_sensors", ["cpu/all/usage"])
            .with("colors", cores.into_iter().collect::<BTreeMap<_, _>>()),
        WidgetConfig::new("system_monitor")
            .with("face", "line")
            .with("title", "Network Speed")
            .with("sensors", ["network/all/download", "network/all/upload"])
            .with(
                "colors",
                colors(&[
                    ("network/all/download", "#6c53a6"),
                    ("network/all/upload", "#8da653"),
                ]),
            ),
        WidgetConfig::new("spacer").with("expand", true),
        WidgetConfig::new("thermal_monitor").with(
            "sensors",
            [
                ("Average CPU Temperature", "cpu/all/averageTemperature"),
                ("Maximum CPU Temperature", "cpu/all/maximumTemperature"),
                ("Minimum CPU Temperature", "cpu/all/minimumTemperature"),
                ("GPU 1 Temperature", "gpu/gpu0/temperature"),
            ]
            .map(|(name, sensor)| colors(&[("name", name), ("sensor", sensor)])),
        ),
        WidgetConfig::new("catwalk").with("plasma_plugin", "org.kde.plasma.catwalkEnhanced"),
    ]
}

fn config() -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            background: caelum_config::Color::rgb(0, 0, 0),
            widgets: widgets(),
            ..Panel::default()
        }],
        ..Config::default()
    }
}

/// Sleeps past the next 500 ms boundary of the wall clock, then lets the
/// shell run its due timers (the sensor hub's tick among them).
fn next_tick(h: &mut Headless<Shell>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let due = (now / 500 + 1) * 500;
    std::thread::sleep(Duration::from_millis(due - now + 20));
    h.settle();
}

fn shell() -> (Headless<Shell>, WindowId) {
    shell_with(config())
}

fn shell_with(config: Config) -> (Headless<Shell>, WindowId) {
    let h = Headless::without_window(Shell::new(config, None), 1.0);
    let w = h.app().panel_windows()[0].expect("the panel opens");
    (h, w)
}

/// Whether any pixel of the panel inside `x0..x1` is `c`.
fn has_color(h: &Headless<Shell>, w: WindowId, x0: i32, x1: i32, c: Color) -> bool {
    (x0..x1).any(|x| (0..46).any(|y| h.pixel(w, x, y) == Some(c)))
}

#[test]
fn system_monitors_draw_their_faces_and_open_their_popups() {
    let (mut h, w) = shell();
    assert!(h.app().sensors_running());
    for _ in 0..4 {
        next_tick(&mut h);
    }
    let dir = out_dir();
    h.save_png(w, dir.join("monitors-panel.png")).unwrap();

    // Compact sizes: KDE's faces plus 4 px around each.
    let r: Vec<_> = (0..3).map(|i| h.app().slot_rect(i).unwrap()).collect();
    assert_eq!((r[0].w, r[0].h), (46.0, 46.0), "pie: square: {r:?}");
    assert_eq!(r[1].w, 118.0 + 8.0, "12 bars: {r:?}");
    assert_eq!(r[2].w, 61.0 + 8.0, "line: golden ratio of 38: {r:?}");

    // Memory is in use: the ring shows the configured colour.
    let purple = Color::hex(0x6c53a6);
    assert!(has_color(
        &h,
        w,
        r[0].x as i32,
        (r[0].x + r[0].w) as i32,
        purple
    ));

    for (slot, name, size) in [
        (0, "memory", (238.0, 235.0)),
        (1, "cores", (228.0, 469.0)),
        (2, "network", (204.0, 195.0)),
    ] {
        let rect = h.app().slot_rect(slot).unwrap();
        h.click(w, Point::new(rect.x + rect.w / 2.0, 23.0));
        let (open, popup, _) = h.app().open_popup().expect("the popup opens");
        assert_eq!(open, slot);
        let o = h.window_options(popup).unwrap();
        assert_eq!((o.size.w, o.size.h), size, "{name}");
        next_tick(&mut h);
        h.save_png(popup, dir.join(format!("monitors-popup-{name}.png")))
            .unwrap();
        h.click(w, Point::new(rect.x + rect.w / 2.0, 23.0));
        assert!(h.app().open_popup().is_none(), "a second click closes it");
    }
}

#[test]
fn thermal_monitor_opens_on_the_clicked_sensor() {
    let (mut h, w) = shell();
    for _ in 0..3 {
        next_tick(&mut h);
    }
    let dir = out_dir();
    h.save_png(w, dir.join("thermal-panel.png")).unwrap();
    let r = h.app().slot_rect(4).unwrap();
    assert!(r.w > 200.0, "four labelled values: {r:?}");
    // The cells split the widget; click the first and the second.
    let first = Point::new(r.x + 20.0, 23.0);
    let second = Point::new(r.x + r.w * 0.375, 23.0);
    h.click(w, first);
    let (slot, popup, _) = h.app().open_popup().expect("opens");
    assert_eq!(slot, 4);
    let o = h.window_options(popup).unwrap();
    assert_eq!((o.size.w, o.size.h), (288.0, 181.0));
    next_tick(&mut h);
    next_tick(&mut h);
    h.save_png(popup, dir.join("thermal-popup-avg.png"))
        .unwrap();
    h.click(w, second);
    assert!(
        h.app().open_popup().is_some(),
        "another sensor switches the page"
    );
    h.save_png(popup, dir.join("thermal-popup-max.png"))
        .unwrap();
    h.click(w, second);
    assert!(h.app().open_popup().is_none(), "the same sensor closes it");
}

fn cat_only(plugin: &str) -> Config {
    Config {
        panels: vec![Panel {
            thickness: 46,
            background: caelum_config::Color::rgb(0, 0, 0),
            widgets: vec![WidgetConfig::new("catwalk").with("plasma_plugin", plugin)],
            ..Panel::default()
        }],
        ..Config::default()
    }
}

/// The cat steps on the sensor ticks and redraws only its own box: the
/// frame on a step, the label too once a second.
#[test]
fn catwalk_redraws_only_its_box() {
    let dir = out_dir();
    for (plugin, name) in [
        ("org.kde.plasma.catwalkEnhanced", "applet"),
        ("none", "fallback"),
    ] {
        let (mut h, w) = shell_with(cat_only(plugin));
        let r = h.app().slot_rect(0).unwrap();
        // 44.8 cat + 4 + the label box, 4 px each side.
        assert!(r.w > 44.8 + 4.0 + 60.0 && r.w < 200.0, "{r:?}");
        // The first frames are whole-window paints.
        next_tick(&mut h);
        for i in 0..6 {
            next_tick(&mut h);
            for d in h.last_damage(w) {
                assert!(
                    d.x as f32 >= r.x - 1.0 && (d.x + d.w) as f32 <= r.x + r.w + 1.0 && d.h <= 46,
                    "tick {i}: damage {d:?} outside the cat {r:?}"
                );
            }
            h.save_png(w, dir.join(format!("cat-{name}-{i}.png")))
                .unwrap();
        }
    }
}

/// Every pixel of the panel left of `x1`.
fn panel_pixels(h: &Headless<Shell>, w: WindowId, x1: i32) -> Vec<Option<Color>> {
    (0..x1)
        .flat_map(|x| (0..46).map(move |y| (x, y)))
        .map(|(x, y)| h.pixel(w, x, y))
        .collect()
}

#[test]
fn a_locked_session_stops_the_monitors_and_the_cat() {
    use caelum_ipc::Event;
    use caelum_shell::Msg;
    let (mut h, w) = shell();
    next_tick(&mut h);
    next_tick(&mut h);
    let cat = h.app().slot_rect(5).unwrap();
    let x1 = (cat.x + cat.w) as i32;
    let before = panel_pixels(&h, w, x1);
    next_tick(&mut h);
    next_tick(&mut h);
    assert_ne!(before, panel_pixels(&h, w, x1), "the panel moves unlocked");

    h.send(Msg::Ipc(vec![Event::Locked { locked: true }]));
    assert!(!h.app().sensors_running());
    // The cat may finish the steps of the second it is in, no more. Each
    // overdue step is its own timer, and `settle` runs one round of them.
    std::thread::sleep(Duration::from_millis(1100));
    for _ in 0..40 {
        h.settle();
    }
    let locked = panel_pixels(&h, w, x1);
    for _ in 0..3 {
        next_tick(&mut h);
    }
    assert!(
        locked == panel_pixels(&h, w, x1),
        "nothing is drawn while locked"
    );
}

/// `cargo test -p caelum-shell --test monitors measure_damage -- --ignored --nocapture`:
/// the damage rectangles of each tick, against where each widget sits.
#[test]
#[ignore = "measurement, prints damage"]
fn measure_damage() {
    let (mut h, w) = shell();
    let slots: Vec<_> = (0..6).filter_map(|i| h.app().slot_rect(i)).collect();
    eprintln!("slots {slots:?}");
    next_tick(&mut h);
    for i in 0..8 {
        next_tick(&mut h);
        let d = h.last_damage(w);
        let px: i32 = d.iter().map(|r| r.w * r.h).sum();
        eprintln!("tick {i}: {px} px {d:?}");
    }
}
