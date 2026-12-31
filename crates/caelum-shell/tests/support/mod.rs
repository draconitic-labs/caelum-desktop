//! A private D-Bus daemon for tests. Its config lists no service
//! directories, so nothing on it can be activated: no portal, notification
//! daemon or kio worker starts because a test called a name (BRIEF-COMMON,
//! D-Bus tests). The daemon runs with an empty environment, is killed when
//! the guard drops, and ends with the test thread that started it, killed
//! outright too (`testbus::spawn_tied`).

#![allow(dead_code)]

use std::future::Future;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// The longest any one wait in a test may take (on a bus, a socket or a
/// child): a failure fails instead of hanging the test binary.
pub const BOUND: Duration = Duration::from_secs(10);

/// Runs `fut` to completion on this thread, or panics after [`BOUND`].
#[track_caller]
pub fn bounded<T>(fut: impl Future<Output = T>) -> T {
    let at = std::panic::Location::caller();
    async_io::block_on(futures_lite::future::or(async { Some(fut.await) }, async {
        async_io::Timer::after(BOUND).await;
        None
    }))
    .unwrap_or_else(|| panic!("{at}: no answer within {BOUND:?}"))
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

pub struct PrivateBus {
    pub address: String,
    child: Child,
    dir: PathBuf,
}

impl PrivateBus {
    pub fn start(tag: &str) -> PrivateBus {
        let home = std::env::var_os("HOME").expect("HOME");
        let dir = PathBuf::from(home)
            .join(".cache/caelum-tray-test")
            .join(format!("{tag}-{}", std::process::id()));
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

impl PrivateBus {
    /// Its directory (socket and config).
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        // `Child::kill` signals nothing once the daemon was reaped, so a
        // reused PID is safe.
        let _ = self.child.kill();
        let _ = self.child.wait();
        for f in ["bus", "bus.conf"] {
            let _ = std::fs::remove_file(self.dir.join(f));
        }
        let _ = std::fs::remove_dir(&self.dir);
    }
}
