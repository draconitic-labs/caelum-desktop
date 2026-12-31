//! What the service-backed tray items share (volume, media, network,
//! devices, KDE Connect, NordVPN): message makers for `'static` closures,
//! D-Bus property helpers over the shell's bus (`crate::bus`), desktop
//! notifications, the on-screen display from an item, and test support (a
//! headless host for one item and a private bus daemon).
//!
//! It lives under `volume/` because the tray's `mod.rs` is not ours to
//! edit; the other items reach it as `super::volume::services`.

use super::super::{ItemCx, ItemView, Routed};
use crate::bus::{self, Bus};
use crate::widget::Msg;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use zbus::Connection;
use zbus::zvariant::OwnedValue;

/// Makes [`Msg`]s for one item inside `'static` closures (slider
/// callbacks), where [`ItemView::msg`] cannot be borrowed.
#[derive(Clone, Copy)]
pub struct Emit {
    slot: usize,
    key: super::super::ItemKey,
}

impl Emit {
    pub fn of(v: &ItemView) -> Emit {
        Emit {
            slot: v.v.slot,
            key: v.key,
        }
    }

    pub fn msg<T: Any + Send + Sync>(self, m: T) -> Msg {
        Msg::Widget(
            self.slot,
            Arc::new(Routed {
                key: self.key,
                payload: Arc::new(m),
            }),
        )
    }
}

/// Shows the on-screen display from an item (what `WidgetCx::show_osd`
/// does for a widget).
pub fn show_osd(cx: &mut ItemCx, osd: crate::osd::Osd) {
    cx.cx.show_osd(osd);
}

/// A desktop notification (`org.freedesktop.Notifications.Notify`), sent
/// from the bus thread; the UI thread never waits on it. In a Caelum
/// session the tray's own notification server answers.
pub fn notify(summary: String, body: String, icon: &'static str) {
    bus::spawn(async move {
        let Ok(conn) = bus::connection(Bus::Session).await else {
            return;
        };
        let hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
        let r = conn
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "Caelum",
                    0u32,
                    icon,
                    summary,
                    body,
                    Vec::<&str>::new(),
                    hints,
                    -1i32,
                ),
            )
            .await;
        if let Err(e) = r {
            eprintln!("caelum-shell: notification: {e}");
        }
    })
    .detach();
}

/// `org.freedesktop.DBus.Properties.GetAll`.
pub async fn get_all(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
) -> zbus::Result<HashMap<String, OwnedValue>> {
    conn.call_method(
        Some(dest),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &(iface,),
    )
    .await?
    .body()
    .deserialize()
}

/// `org.freedesktop.DBus.Properties.Set`.
pub async fn set_prop<'a>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    name: &str,
    value: impl Into<zbus::zvariant::Value<'a>>,
) -> zbus::Result<()> {
    conn.call_method(
        Some(dest),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &(iface, name, value.into()),
    )
    .await
    .map(drop)
}

/// A typed property out of a `GetAll` map or a `PropertiesChanged` dict.
pub fn prop<T>(map: &HashMap<String, OwnedValue>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    map.get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| T::try_from(v).ok())
}

/// The string property `key`, or empty.
pub fn prop_str(map: &HashMap<String, OwnedValue>, key: &str) -> String {
    prop::<String>(map, key).unwrap_or_default()
}

/// A signal match rule from its text form.
pub fn rule(s: &str) -> zbus::MatchRule<'static> {
    zbus::MatchRule::try_from(s)
        .map(|r| r.to_owned())
        .unwrap_or_else(|e| panic!("match rule {s:?}: {e}"))
}

/// Human-readable byte counts with binary units, as Plasma shows them
/// (`1.4 GiB`, `14.4 GiB`, `512 KiB`).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v < 100.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

/// A filesystem path percent-encoded for a `file://` URI.
pub fn uri_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for &b in p.as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Milliseconds to the next whole wall-clock second, so a once-a-second
/// popup refresh lands on the same instants as the shell's 1 s sensor tick
/// (one wakeup for both, `chain_union_is_one_progression`).
pub fn to_next_second() -> std::time::Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    std::time::Duration::from_millis(1000 - (now.as_millis() % 1000) as u64)
}

/// A test host: renders one item's popup in a headless wisp window the size
/// the item asks for, routing its messages back to it.
#[cfg(test)]
pub mod host {
    use super::super::super::{ItemKey, PopupAsk, TrayItem};
    use super::*;
    use crate::desktop::Desktop;
    use crate::ipc::Outbox;
    use crate::widget::{Effects, ViewCx, WidgetCx};
    use std::sync::Mutex;
    use wisp::prelude::*;
    use wisp::{Headless, WindowId, WindowOptions};

    pub struct Host<I: TrayItem> {
        pub item: I,
        pub palette: caelum_config::Theme,
        pub desktop: Desktop,
        pub outbox: Outbox,
        /// OSDs the item asked for, newest last.
        pub osd: Vec<crate::osd::Osd>,
        /// Popup requests the item made, oldest first.
        pub popup_asks: Vec<&'static str>,
    }

    impl<I: TrayItem + 'static> Host<I> {
        pub fn new(item: I) -> Host<I> {
            Host {
                item,
                palette: caelum_config::Theme::default(),
                desktop: Desktop::default(),
                outbox: Outbox::default(),
                osd: Vec::new(),
                popup_asks: Vec::new(),
            }
        }

        /// A headless window showing the popup on the shell's card colours.
        pub fn headless(self) -> (Headless<Host<I>>, WindowId) {
            let (w, h) = self.item.popup_size().unwrap_or((432.0, 432.0));
            let h = Headless::new(
                self,
                WindowOptions::new("item").size(w + 16.0, h + 16.0),
                1.0,
            );
            let id = h.windows()[0];
            (h, id)
        }

        fn with_cx(&mut self, cx: &mut wisp::Ctx<Msg>, f: impl FnOnce(&mut I, &mut ItemCx)) {
            let mut effects = Effects::default();
            let mut ask = None;
            {
                let mut wcx = WidgetCx {
                    slot: 0,
                    cx,
                    outbox: &self.outbox,
                    effects: &mut effects,
                    desktop: &self.desktop,
                    panel: wisp::Rect::new(0.0, 0.0, 0.0, 0.0),
                    edge: caelum_config::Edge::Bottom,
                };
                let mut icx = ItemCx {
                    key: ItemKey(0),
                    cx: &mut wcx,
                    popup: &mut ask,
                    at: (0, 0),
                };
                f(&mut self.item, &mut icx);
            }
            self.osd.extend(effects.osd);
            if let Some(a) = ask {
                self.popup_asks.push(match a {
                    PopupAsk::Open => "open",
                    PopupAsk::Close => "close",
                    PopupAsk::Toggle => "toggle",
                });
            }
        }
    }

    impl<I: TrayItem + 'static> wisp::App for Host<I> {
        type Message = Msg;

        fn update(&mut self, msg: Msg, cx: &mut wisp::Ctx<Msg>) {
            match msg {
                Msg::Widget(usize::MAX, payload) => {
                    let call = payload.downcast_ref::<HostCall<I>>().expect("a host call");
                    let f = call.0.lock().unwrap().take().expect("called once");
                    self.with_cx(cx, f);
                }
                Msg::Widget(_, payload) => {
                    let routed = payload.downcast_ref::<Routed>().expect("routed");
                    let p = routed.payload.clone();
                    self.with_cx(cx, |item, icx| item.update(&*p, icx));
                }
                Msg::Osd(o) => self.osd.push(o),
                _ => {}
            }
        }

        fn view(&self, _w: WindowId) -> Element<Msg> {
            let v = ViewCx {
                slot: 0,
                palette: &self.palette,
                edge: caelum_config::Edge::Bottom,
                thickness: 46.0,
                desktop: &self.desktop,
                popup_open: true,
            };
            let iv = ItemView {
                v: &v,
                key: ItemKey(0),
                icon_size: 22.0,
            };
            let bg = crate::theme::color(self.palette.window);
            let body = self.item.popup(&iv).unwrap_or_else(|| gap(0.0));
            container(body).padding(8.0).background(bg).into()
        }

        fn theme(&self) -> wisp::ui::Theme {
            crate::theme::wisp_theme(&self.palette, self.palette.window)
        }
    }

    /// Runs `f` against the hosted item with an [`ItemCx`] (actions, clicks,
    /// popup open and close).
    pub fn act<I: TrayItem + 'static>(
        h: &mut Headless<Host<I>>,
        f: impl FnOnce(&mut I, &mut ItemCx) + Send + 'static,
    ) {
        let call: HostCall<I> = HostCall(Mutex::new(Some(Box::new(f))));
        h.send(Msg::Widget(usize::MAX, Arc::new(call)));
    }

    /// Delivers one of the item's own messages, as its proxy would.
    pub fn deliver<I: TrayItem + 'static, T: Any + Send + Sync>(h: &mut Headless<Host<I>>, m: T) {
        h.send(Msg::Widget(
            0,
            Arc::new(Routed {
                key: ItemKey(0),
                payload: Arc::new(m),
            }),
        ));
    }

    /// Saves the popup when `CAELUM_TEST_SHOTS` names a directory. Views
    /// leave space while shared icons load, so it draws until a frame
    /// queues no more icons (the config's default theme, Breeze Dark).
    pub fn shot<I: TrayItem + 'static>(h: &mut Headless<Host<I>>, w: WindowId, name: &str) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static READY: AtomicU64 = AtomicU64::new(0);
        static INIT: std::sync::Once = std::sync::Once::new();
        let Some(d) = std::env::var_os("CAELUM_TEST_SHOTS") else {
            return;
        };
        INIT.call_once(|| {
            crate::icons::configure(&caelum_config::Theme::default(), 1);
            crate::icons::subscribe(|| {
                READY.fetch_add(1, Ordering::SeqCst);
            });
        });
        let path = std::path::Path::new(&d).join(name);
        for _ in 0..20 {
            let before = READY.load(Ordering::SeqCst);
            h.send(Msg::Redraw);
            h.settle();
            h.save_png(w, &path).unwrap();
            let end = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while READY.load(Ordering::SeqCst) == before && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if READY.load(Ordering::SeqCst) == before {
                break;
            }
        }
    }

    /// A closure to run against the hosted item (see [`act`]).
    #[allow(clippy::type_complexity)]
    pub struct HostCall<I>(pub Mutex<Option<Box<dyn FnOnce(&mut I, &mut ItemCx) + Send>>>);
}

/// A private `dbus-daemon` for tests: no service directories (nothing can
/// be activated), an empty environment, killed on drop, and ended with the
/// thread that started it, killed outright too (`testbus::spawn_tied`).
/// Fake services and the item under test each connect with their own
/// [`Connection`].
#[cfg(test)]
pub mod private_bus {
    /// For the read-only live checks (run alone, `--ignored`): the shell's
    /// connections go to the desktop's real buses, which unit tests
    /// otherwise refuse (`bus::connection`).
    pub fn real_buses() {
        if let Ok(a) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            crate::bus::set_address(crate::bus::Bus::Session, a);
        }
        let system = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .unwrap_or_else(|_| "unix:path=/run/dbus/system_bus_socket".into());
        crate::bus::set_address(crate::bus::Bus::System, system);
    }

    use crate::test_support::{BOUND, bounded};
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    pub struct PrivateBus {
        pub address: String,
        child: Child,
        dir: PathBuf,
    }

    impl PrivateBus {
        pub fn start(tag: &str) -> PrivateBus {
            let dir = dir(tag);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            let socket = dir.join("bus");
            let config = dir.join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                    socket.display()
                ),
            )
            .expect("bus config");
            // The daemon gets SIGTERM when the thread that started it ends
            // (with the test process at the latest), so none outlives its
            // tests. Started through `timeout`, a SIGKILLed `timeout` left
            // it running.
            let mut child = caelum_sysui::testbus::spawn_tied(
                Command::new("dbus-daemon")
                    .args(["--nofork", "--print-address=1"])
                    .arg(format!("--config-file={}", config.display()))
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit()),
            )
            .expect("dbus-daemon");
            let address = first_line(child.stdout.take().expect("stdout"));
            // Made before the check, so a failed start still stops the daemon.
            let bus = PrivateBus {
                address: address.unwrap_or_default(),
                child,
                dir,
            };
            assert!(
                !bus.address.is_empty(),
                "dbus-daemon printed no address within {BOUND:?}"
            );
            bus
        }
    }

    /// The directory (socket and config) of this process's bus `tag`.
    fn dir(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        PathBuf::from(home)
            .join(".cache/caelum-tray2-test")
            .join(format!("{tag}-{}", std::process::id()))
    }

    /// The first line `out` prints, or `None` after [`BOUND`].
    pub fn first_line(out: impl std::io::Read + Send + 'static) -> Option<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(out).read_line(&mut line);
            let _ = tx.send(line);
        });
        rx.recv_timeout(BOUND).ok().map(|l| l.trim().to_owned())
    }

    /// The one private bus of this test process, set as both the session
    /// and the system bus of `crate::bus` (whose connections are made once
    /// per process). Fake services connect to it with [`connect`]; each
    /// test uses names of its own.
    pub fn shared() -> &'static str {
        static BUS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        BUS.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            // The daemon lives as long as this thread, which waits for it
            // until the process exits (should it die first, it is reaped,
            // not left defunct).
            std::thread::Builder::new()
                .name("test-bus".into())
                .spawn(move || {
                    let mut bus = PrivateBus::start("lib");
                    tx.send(bus.address.clone()).unwrap();
                    let _ = bus.child.wait();
                })
                .unwrap();
            let address = rx.recv_timeout(BOUND).expect("private bus");
            crate::bus::set_address(crate::bus::Bus::Session, address.clone());
            crate::bus::set_address(crate::bus::Bus::System, address.clone());
            // The shell's connections are made once per process: if any
            // test reached them before this, they are the user's real
            // buses, and no fake service may go there.
            let id = |c: &zbus::Connection| {
                let c = c.clone();
                async move {
                    c.call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "GetId",
                        &(),
                    )
                    .await
                    .ok()?
                    .body()
                    .deserialize::<String>()
                    .ok()
                }
            };
            let direct = bounded(async {
                let c = zbus::connection::Builder::address(address.as_str())
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                id(&c).await
            })
            .expect("private bus id");
            for which in [crate::bus::Bus::Session, crate::bus::Bus::System] {
                let (tx, rx) = std::sync::mpsc::channel();
                crate::bus::run(
                    async move {
                        let c = crate::bus::connection(which).await.ok()?;
                        id(&c).await
                    },
                    move |got| tx.send(got).unwrap(),
                )
                .detach();
                let got = rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .ok()
                    .flatten();
                assert_eq!(
                    got.as_deref(),
                    Some(direct.as_str()),
                    "the shell's {which:?} bus is not the test bus"
                );
            }
            address
        })
    }

    /// A connection of its own to the shared bus, for a fake service.
    pub fn connect() -> zbus::Connection {
        bounded(
            zbus::connection::Builder::address(shared())
                .unwrap()
                .build(),
        )
        .unwrap()
    }

    /// Settles `h` until `f` holds, for at most five seconds.
    #[track_caller]
    pub fn wait_for<A: wisp::App>(h: &mut wisp::Headless<A>, f: impl Fn(&A) -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f(h.app()) {
            assert!(std::time::Instant::now() < end, "timed out");
            std::thread::sleep(std::time::Duration::from_millis(10));
            h.settle();
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            // `Child::kill` signals nothing once the daemon was reaped, so
            // a reused PID is safe.
            let _ = self.child.kill();
            let _ = self.child.wait();
            for f in ["bus", "bus.conf"] {
                let _ = std::fs::remove_file(self.dir.join(f));
            }
            let _ = std::fs::remove_dir(&self.dir);
        }
    }

    /// Run by `a_killed_test_leaves_no_bus` only.
    #[test]
    fn bus_victim() {
        if let Some(how) = caelum_sysui::testbus::victim() {
            shared();
            caelum_sysui::testbus::victim_ready(&how, &[&dir("lib")]);
        }
    }

    /// The shared bus ends with the test process however it ends: a panic,
    /// or killed outright.
    #[test]
    fn a_killed_test_leaves_no_bus() {
        for how in ["panic", "kill"] {
            let left = caelum_sysui::testbus::left_after_killing(
                concat!(module_path!(), "::bus_victim"),
                how,
            );
            assert!(left.is_empty(), "{how}: left {left:?}");
        }
    }
}
