//! The desktop widgets driven headless: what they draw from the compositor
//! model and what they ask of the compositor when clicked.

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_ipc::{DesktopInfo, Event, OutputInfo, Rect as R, Request, WindowInfo};
use caelum_shell::{Msg, Shell};
use wisp::{Headless, Point, WindowId};

const KINDS: [&str; 5] = [
    "show_desktop",
    "pager",
    "activity_pager",
    "window_list",
    "clock",
];

fn shell() -> (Headless<Shell>, WindowId) {
    let widgets = KINDS.iter().map(|k| WidgetConfig::new(k)).collect();
    let config = Config {
        panels: vec![Panel {
            thickness: 46,
            widgets,
            ..Panel::default()
        }],
        ..Config::default()
    };
    let mut h = Headless::without_window(Shell::new(config, None), 1.0);
    let w = h.app().panel_windows()[0].unwrap();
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
    let desktops = vec![
        DesktopInfo {
            index: 0,
            name: "One".into(),
        },
        DesktopInfo {
            index: 1,
            name: "Two".into(),
        },
    ];
    let win = |id, app: &str, title: &str, desktop| WindowInfo {
        id,
        app_id: app.into(),
        title: title.into(),
        desktop: Some(desktop),
        geometry: R {
            x: 200,
            y: 100,
            w: 900,
            h: 700,
        },
        ..Default::default()
    };
    h.send(Msg::Ipc(vec![
        Event::OutputsChanged { outputs: vec![out] },
        Event::DesktopsChanged {
            desktops,
            current: 0,
        },
        Event::WindowAdded {
            window: win(1, "org.kde.dolphin", "Home — Dolphin", 0),
        },
        Event::WindowAdded {
            window: win(2, "org.mozilla.firefox", "Caelum", 0),
        },
        Event::WindowAdded {
            window: win(3, "org.kde.konsole", "~", 1),
        },
        Event::ActiveWindow { id: Some(2) },
    ]));
    (h, w)
}

fn sent(h: &Headless<Shell>) -> Vec<Request> {
    h.app().outbox().borrow_mut().drain(..).collect()
}

fn centre(h: &Headless<Shell>, slot: usize) -> Point {
    let r = h.app().slot_rect(slot).unwrap();
    Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0)
}

#[test]
fn show_desktop_toggles_and_follows_the_compositor() {
    let (mut h, w) = shell();
    sent(&h);
    h.click(w, centre(&h, 0));
    assert_eq!(sent(&h), vec![Request::ShowDesktop { show: None }]);
    let before = h.pixmap(w).unwrap().data.clone();
    h.send(Msg::Ipc(vec![Event::ShowDesktopChanged { shown: true }]));
    assert_ne!(
        h.pixmap(w).unwrap().data,
        before,
        "drawn pressed while the desktop shows"
    );
}

#[test]
fn the_pager_switches_to_another_desktop_but_not_the_current_one() {
    let (mut h, w) = shell();
    sent(&h);
    let r = h.app().slot_rect(1).unwrap();
    // Two cells side by side: the first is the current desktop.
    h.click(w, Point::new(r.x + r.w * 0.25, r.y + r.h / 2.0));
    assert_eq!(sent(&h), vec![]);
    h.click(w, Point::new(r.x + r.w * 0.75, r.y + r.h / 2.0));
    assert_eq!(sent(&h), vec![Request::SwitchDesktop { index: 1 }]);
    assert!(r.w > 2.0 * r.h, "cells keep the screen's aspect ratio");
    let png = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("widgets-panel.png");
    h.save_png(w, &png).unwrap();
}

#[test]
fn the_window_list_activates_the_chosen_window_and_closes() {
    let (mut h, w) = shell();
    sent(&h);
    h.click(w, centre(&h, 3));
    let (slot, popup, _) = h.app().open_popup().expect("the list opens");
    assert_eq!(slot, 3);
    let png = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("window_list.png");
    h.save_png(popup, &png).unwrap();
    // Sorted by application: Dolphin's row comes first, below the
    // desktop's name (popup padding 8, the name's line, half a row).
    let pw = h.pixmap(popup).unwrap().width as f32;
    h.click(popup, Point::new(pw / 2.0, 8.0 + 22.0 + 15.0));
    assert_eq!(sent(&h), vec![Request::ActivateWindow { id: 1 }]);
    assert!(h.app().open_popup().is_none());
}

/// The pixels of slot `slot`'s rectangle.
fn slot_pixels(h: &Headless<Shell>, w: WindowId, slot: usize) -> Vec<u32> {
    let r = h.app().slot_rect(slot).unwrap();
    let p = h.pixmap(w).unwrap();
    let (x0, y0) = (r.x.max(0.0) as i32, r.y.max(0.0) as i32);
    let x1 = ((r.x + r.w) as i32).min(p.width);
    let y1 = ((r.y + r.h) as i32).min(p.height);
    (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| p.data[(y * p.width + x) as usize]))
        .collect()
}

#[test]
fn windows_that_skip_the_taskbar_stay_out_of_the_pager_and_window_list() {
    let (mut h, w) = shell();
    sent(&h);
    let pager = slot_pixels(&h, w, 1);
    // A drop-down terminal on the current desktop, named to sort first.
    let drop_down = |skip_taskbar| WindowInfo {
        id: 9,
        app_id: "org.example.aaa".into(),
        title: "Drop-down".into(),
        desktop: Some(0),
        geometry: R {
            x: 0,
            y: 0,
            w: 1920,
            h: 500,
        },
        skip_taskbar,
        ..Default::default()
    };
    h.send(Msg::Ipc(vec![Event::WindowAdded {
        window: drop_down(true),
    }]));
    assert_eq!(
        slot_pixels(&h, w, 1),
        pager,
        "no window in the pager's cell"
    );
    h.click(w, centre(&h, 3));
    let (_, popup, _) = h.app().open_popup().expect("the list opens");
    let pw = h.pixmap(popup).unwrap().width as f32;
    h.click(popup, Point::new(pw / 2.0, 8.0 + 22.0 + 15.0));
    assert_eq!(
        sent(&h),
        vec![Request::ActivateWindow { id: 1 }],
        "Dolphin's row is still the first"
    );
    // Once it stops skipping the taskbar, the pager draws it.
    h.send(Msg::Ipc(vec![Event::WindowChanged {
        window: drop_down(false),
    }]));
    assert_ne!(slot_pixels(&h, w, 1), pager, "now in the pager's cell");
    h.click(w, centre(&h, 3));
    let (_, popup, _) = h.app().open_popup().expect("the list opens");
    h.click(popup, Point::new(pw / 2.0, 8.0 + 22.0 + 15.0));
    assert_eq!(
        sent(&h),
        vec![Request::ActivateWindow { id: 9 }],
        "and its row comes first in the list"
    );
}

/// What clicking the window list's first row asks for.
fn first_row(h: &mut Headless<Shell>, w: WindowId) -> Vec<Request> {
    h.click(w, centre(h, 3));
    let (_, popup, _) = h.app().open_popup().expect("the list opens");
    let pw = h.pixmap(popup).unwrap().width as f32;
    h.click(popup, Point::new(pw / 2.0, 8.0 + 22.0 + 15.0));
    sent(h)
}

#[test]
fn the_pager_keeps_skip_pager_windows_and_both_leave_out_transients() {
    let (mut h, w) = shell();
    sent(&h);
    let pager = slot_pixels(&h, w, 1);
    let big = |id, app: &str| WindowInfo {
        id,
        app_id: app.into(),
        title: "Big".into(),
        desktop: Some(0),
        geometry: R {
            x: 0,
            y: 0,
            w: 1920,
            h: 500,
        },
        ..Default::default()
    };
    // X11's _NET_WM_STATE_SKIP_PAGER: in the list and, as in Plasma (whose
    // Wayland task model never reports the flag), in the pager.
    h.send(Msg::Ipc(vec![Event::WindowAdded {
        window: WindowInfo {
            skip_pager: true,
            ..big(9, "org.example.aaa")
        },
    }]));
    let with_nine = slot_pixels(&h, w, 1);
    assert_ne!(with_nine, pager, "in the pager's cell");
    assert_eq!(
        first_row(&mut h, w),
        vec![Request::ActivateWindow { id: 9 }]
    );
    // A transient of Dolphin (named to sort first), somewhere else on the
    // screen: in neither.
    h.send(Msg::Ipc(vec![Event::WindowAdded {
        window: WindowInfo {
            parent: Some(1),
            geometry: R {
                x: 0,
                y: 600,
                w: 960,
                h: 300,
            },
            ..big(10, "org.example.aa")
        },
    }]));
    assert_eq!(slot_pixels(&h, w, 1), with_nine, "not in the pager's cell");
    assert_eq!(
        first_row(&mut h, w),
        vec![Request::ActivateWindow { id: 9 }],
        "not in the list"
    );
}
