//! systemd readiness against a stand-in `NOTIFY_SOCKET` (no systemd unit is
//! involved): the variable leaves the environment children inherit, and
//! `READY=1` arrives once, after the shell owns its notification, tray
//! watcher and Plasma session names on a private bus and has drawn its
//! panel.

mod support;

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::Shell;
use caelum_shell::bus::{self, Bus};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::Headless;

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

#[test]
fn ready_follows_the_names_and_the_panel() {
    let daemon = support::PrivateBus::start("ready");
    bus::set_address(Bus::Session, daemon.address.clone());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(std::env::var("HOME").unwrap()).join(".cache/caelum-tray-test");
    let path = dir.join(format!("notify-{}-{nanos}", std::process::id()));
    let rx = UnixDatagram::bind(&path).unwrap();
    rx.set_nonblocking(true).unwrap();
    // SAFETY: this test is the only one in its process and has started no
    // threads yet (the private bus is a child process).
    unsafe {
        std::env::set_var("NOTIFY_SOCKET", &path);
        caelum_shell::ready::take_env();
    }
    assert!(
        std::env::var_os("NOTIFY_SOCKET").is_none(),
        "children must not inherit it"
    );

    let mut h = Headless::without_window(Shell::new(config(), None), 1.0);
    let mut buf = [0u8; 64];
    let end = Instant::now() + Duration::from_secs(5);
    let n = loop {
        h.settle();
        if let Ok(n) = rx.recv(&mut buf) {
            break n;
        }
        assert!(Instant::now() < end, "no READY=1");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(&buf[..n], b"READY=1");

    let owners = support::bounded(async {
        let conn = zbus::connection::Builder::address(daemon.address.as_str())?
            .build()
            .await?;
        let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
        let mut out = Vec::new();
        for name in [
            "org.freedesktop.Notifications",
            "org.kde.StatusNotifierWatcher",
            "org.kde.LogoutPrompt",
            "org.kde.Shutdown",
        ] {
            out.push(dbus.get_name_owner(name.try_into()?).await.is_ok());
        }
        zbus::Result::Ok(out)
    })
    .unwrap();
    assert_eq!(owners, [true; 4], "every name owned when READY came");

    // Once only.
    for _ in 0..20 {
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rx.recv(&mut buf).is_err(), "a second datagram");
}
