//! The `caelum-polkit` binary itself, in a nested compositor, against a mock
//! polkitd on a private bus. Needs a Wayland display that is not the live
//! session, so it is ignored by default. Run it with a headless compositor:
//!
//! ```sh
//! rt=~/.cache/caelum-aux/rt; mkdir -p -m 700 $rt
//! env -i HOME=$HOME PATH=/usr/bin XDG_RUNTIME_DIR=$rt WLR_BACKENDS=headless \
//!     WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c /dev/null &
//! CAELUM_TEST_RUNTIME=$rt CAELUM_TEST_WAYLAND=wayland-1 CAELUM_TEST_SWAYSOCK=$(ls $rt/sway-ipc.*) \
//!     <test binary> --ignored --nocapture
//! ```
//!
//! It prints the agent's idle memory, threads and wakeups.

mod common;

use caelum_polkit::helper::Launch;
use caelum_sysui::testbus::PrivateBus;
use common::{Cmd, Seen, helper, mock_authority, scratch};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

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

#[test]
#[ignore = "needs a nested Wayland display: CAELUM_TEST_RUNTIME and CAELUM_TEST_WAYLAND"]
fn binary_registers_idles_and_answers() {
    let runtime = std::env::var("CAELUM_TEST_RUNTIME").expect("CAELUM_TEST_RUNTIME");
    let display = std::env::var("CAELUM_TEST_WAYLAND").expect("CAELUM_TEST_WAYLAND");
    let bus = PrivateBus::start(&scratch()).unwrap();
    let (cmd, seen, mock) = mock_authority(bus.address.clone());
    // Both buses are the private one: nothing the agent or wisp asks for can
    // reach or activate a real service.
    // The stand-in helper: the real setuid one would start a PAM conversation.
    let Launch::Spawn(stand_in) = helper() else {
        unreachable!()
    };
    let child = Command::new(env!("CARGO_BIN_EXE_caelum-polkit"))
        .env_clear()
        .env("CAELUM_POLKIT_HELPER", stand_in)
        .env("HOME", std::env::var("HOME").unwrap())
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("WAYLAND_DISPLAY", &display)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("XDG_SESSION_ID", "test-session")
        .env("LANG", "C.UTF-8")
        .spawn()
        .unwrap();
    let pid = child.id();
    let child = Kill(child);
    match seen.recv_timeout(Duration::from_secs(10)).unwrap() {
        Seen::Registered { session, .. } => assert_eq!(session, "test-session"),
        other => panic!("{other:?}"),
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
    assert!(wakeups <= 2, "the idle agent sleeps");

    // A request opens a window; polkitd's cancel closes it and answers the call.
    cmd.send(Cmd::Begin {
        cookie: "cookie-bin".into(),
        uids: vec![unsafe { libc::getuid() }],
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    println!(
        "with a dialog open: VmRSS {} kB, threads {}",
        status(pid, "VmRSS:"),
        status(pid, "Threads:")
    );
    // With sway as the nested compositor, check that the dialog is a mapped window.
    if let Ok(sock) = std::env::var("CAELUM_TEST_SWAYSOCK") {
        let tree = Command::new("swaymsg")
            .args(["-s", &sock, "-t", "get_tree"])
            .output()
            .unwrap();
        let tree = String::from_utf8_lossy(&tree.stdout);
        assert!(
            tree.contains("\"app_id\": \"caelum-polkit\""),
            "the dialog is mapped"
        );
        assert!(tree.contains("Authentication Required"));
        println!("sway shows the dialog window");
    }
    cmd.send(Cmd::Cancel {
        cookie: "cookie-bin".into(),
    })
    .unwrap();
    match seen.recv_timeout(Duration::from_secs(10)).unwrap() {
        Seen::Answered { cookie, error } => {
            assert_eq!(cookie, "cookie-bin");
            assert_eq!(
                error.as_deref(),
                Some(caelum_polkit::agent::ERROR_CANCELLED)
            );
        }
        other => panic!("{other:?}"),
    }
    drop(child);
    let _ = cmd.send(Cmd::Quit);
    mock.join().unwrap();
}
