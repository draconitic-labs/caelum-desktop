//! The `caelum-portal` binary itself, in a nested compositor, against a mock
//! xdg-desktop-portal on a private bus and a mock caelum-comp socket. Needs a
//! Wayland display that is not the live session, so it is ignored by
//! default. Run it with a headless compositor:
//!
//! ```sh
//! rt=~/.cache/caelum-aux/rt; mkdir -p -m 700 $rt
//! env -i HOME=$HOME PATH=/usr/bin XDG_RUNTIME_DIR=$rt WLR_BACKENDS=headless \
//!     WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c /dev/null &
//! CAELUM_TEST_RUNTIME=$rt CAELUM_TEST_WAYLAND=wayland-1 CAELUM_TEST_SWAYSOCK=$(ls $rt/sway-ipc.*) \
//!     <test binary> --ignored --nocapture
//! ```
//!
//! It prints the portal's idle memory, threads and wakeups.

mod common;

use caelum_portal::portal::{BUS_NAME, FRONTEND, PORTAL_PATH, REQUEST, SCREENCAST, SCREENSHOT};
use caelum_sysui::testbus::PrivateBus;
use common::{MockComp, request_name, scratch};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use wisp::dbus::{Connection, Message, Value};

fn status(pid: u32, key: &str) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = s
        .lines()
        .find(|l| l.starts_with(key))
        .unwrap_or_else(|| panic!("{key} in status"));
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(fe: &mut Connection, path: &str, iface: &str, member: &str, body: Vec<Value>) -> Message {
    fe.call(
        Message::call(BUS_NAME, path, iface, member, body),
        Duration::from_secs(10),
    )
    .unwrap()
}

fn sway_tree() -> Option<String> {
    let sock = std::env::var("CAELUM_TEST_SWAYSOCK").ok()?;
    let out = Command::new("swaymsg")
        .args(["-s", &sock, "-t", "get_tree"])
        .output()
        .unwrap();
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
#[ignore = "needs a nested Wayland display: CAELUM_TEST_RUNTIME and CAELUM_TEST_WAYLAND"]
fn binary_serves_idles_and_shows_a_chooser() {
    let runtime = std::env::var("CAELUM_TEST_RUNTIME").expect("CAELUM_TEST_RUNTIME");
    let display = std::env::var("CAELUM_TEST_WAYLAND").expect("CAELUM_TEST_WAYLAND");
    let dir = scratch("binary");
    let bus = PrivateBus::start(&dir).unwrap();
    let mut fe = Connection::open(&bus.address).unwrap();
    request_name(&mut fe, FRONTEND);
    let comp = MockComp::start();
    // A home of its own, so screenshots land in scratch and no real config is read.
    let home = dir.join("home");
    std::fs::create_dir_all(home.join(".config")).unwrap();
    std::fs::write(
        home.join(".config/user-dirs.dirs"),
        "XDG_PICTURES_DIR=\"$HOME/Shots\"\n",
    )
    .unwrap();
    // Both buses are the private one: nothing the portal or wisp asks for can
    // reach or activate a real service.
    let child = Command::new(env!("CARGO_BIN_EXE_caelum-portal"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("WAYLAND_DISPLAY", &display)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
        .env("CAELUM_SOCKET", &comp.socket)
        .env("LANG", "C.UTF-8")
        .spawn()
        .unwrap();
    let pid = child.id();
    let child = Kill(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    while fe
        .call(
            caelum_sysui::bus::bus_call("GetNameOwner", vec![Value::str(BUS_NAME)]),
            Duration::from_secs(1),
        )
        .is_err()
    {
        assert!(Instant::now() < deadline, "the portal took its name");
        std::thread::sleep(Duration::from_millis(20));
    }

    std::thread::sleep(Duration::from_secs(1));
    let switches =
        |p| status(p, "voluntary_ctxt_switches:") + status(p, "nonvoluntary_ctxt_switches:");
    let before = switches(pid);
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(10));
    let wakeups = switches(pid) - before;
    println!(
        "idle: VmRSS {} kB, RssAnon {} kB, threads {}, {} context switches in {:.1} s",
        status(pid, "VmRSS:"),
        status(pid, "RssAnon:"),
        status(pid, "Threads:"),
        wakeups,
        t.elapsed().as_secs_f64()
    );
    assert!(wakeups <= 2, "the idle portal sleeps");

    // A screenshot goes to the pictures directory from user-dirs.dirs.
    let r = call(
        &mut fe,
        PORTAL_PATH,
        SCREENSHOT,
        "Screenshot",
        vec![
            Value::Path("/r/shot".into()),
            Value::str(""),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(r.body[0].as_u32(), Some(0));
    let uri = r.body[1]
        .get("uri")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    println!("screenshot: {uri}");
    assert!(uri.contains("/home/Shots/Screenshot_"), "{uri}");

    // A screen cast's chooser is a mapped window; closing the request closes it.
    let session = format!("{PORTAL_PATH}/session/bin/s");
    let r = call(
        &mut fe,
        PORTAL_PATH,
        SCREENCAST,
        "CreateSession",
        vec![
            Value::Path("/r/c".into()),
            Value::Path(session.clone()),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    assert_eq!(r.body[0].as_u32(), Some(0));
    let start = Message::call(
        BUS_NAME,
        PORTAL_PATH,
        SCREENCAST,
        "Start",
        vec![
            Value::Path("/r/start".into()),
            Value::Path(session),
            Value::str(""),
            Value::str(""),
            Value::dict_sv(vec![]),
        ],
    );
    let start_serial = fe.send(&start).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    println!(
        "with a chooser open: VmRSS {} kB, threads {}",
        status(pid, "VmRSS:"),
        status(pid, "Threads:")
    );
    if let Some(tree) = sway_tree() {
        assert!(
            tree.contains("\"app_id\": \"caelum-portal\""),
            "the chooser is mapped"
        );
        assert!(tree.contains("Screen Sharing"));
        println!("sway shows the chooser window");
    }
    call(&mut fe, "/r/start", REQUEST, "Close", vec![]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let answer = loop {
        assert!(Instant::now() < deadline, "Start was answered");
        if let Some(m) = fe.recv(Duration::from_millis(100)).unwrap()
            && m.reply_serial == Some(start_serial)
        {
            break m;
        }
    };
    assert_eq!(answer.body[0].as_u32(), Some(2));
    std::thread::sleep(Duration::from_millis(300));
    if let Some(tree) = sway_tree() {
        assert!(
            !tree.contains("\"app_id\": \"caelum-portal\""),
            "the chooser closed"
        );
    }
    drop(child);
}
