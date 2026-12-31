//! What a session of many days needs: the watchdogs (`watchdog.rs`), with
//! the faults of its `fault` module (a frame whose end gets lost, a loop
//! that stands still), and nothing kept of apps that ended.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::dialog::v1::client::{xdg_dialog_v1, xdg_wm_dialog_v1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1, xdg_toplevel_icon_v1,
};

/// A private headless compositor without Xwayland.
struct Comp {
    child: Child,
    dir: PathBuf,
}

impl Comp {
    /// `None` without a GPU to render on.
    fn start(name: &str, fault: &str) -> Option<Comp> {
        // A short path: the sockets in it must fit sun_path.
        let dir = PathBuf::from(format!("/tmp/cwd-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for sub in ["run", "bin"] {
            std::fs::create_dir(dir.join(sub)).unwrap();
        }
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(dir.join("run"), mode).unwrap();
        std::fs::write(dir.join("caelum.toml"), "").unwrap();
        let log = std::fs::File::create(dir.join("comp.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_caelum-comp"))
            .args(["--backend", "headless", "--socket", "cwd", "--config"])
            .arg(dir.join("caelum.toml"))
            .env_clear()
            .env("PATH", dir.join("bin"))
            .env("HOME", &dir)
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("CAELUM_FAULT", fault)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut comp = Comp { child, dir };
        let up = comp.wait(30, |c| {
            c.dir.join("run/caelum-cwd.sock").exists() || c.child.try_wait().unwrap().is_some()
        });
        assert!(up, "not ready in 30 s:\n{}", comp.log());
        if comp.child.try_wait().unwrap().is_some() {
            eprintln!("skipped, no GPU? {}", comp.log());
            return None;
        }
        Some(comp)
    }

    fn open_files(&self) -> usize {
        std::fs::read_dir(format!("/proc/{}/fd", self.child.id()))
            .unwrap()
            .count()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("comp.log")).unwrap_or_default()
    }

    fn wait(&mut self, secs: u64, mut f: impl FnMut(&mut Comp) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if f(self) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        f(self)
    }

    /// Something new to draw: the overview opens or closes. A loop that
    /// stands still does not answer.
    fn change(&self) {
        let mut s = UnixStream::connect(self.dir.join("run/caelum-cwd.sock")).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        s.write_all(b"{\"request\":\"run_action\",\"action\":{\"action\":\"overview\"}}\n")
            .unwrap();
        let mut reply = String::new();
        if BufReader::new(s).read_line(&mut reply).is_ok() {
            assert!(reply.contains("\"ok\":true"), "{reply}");
        }
    }
}

impl Drop for Comp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn an_output_goes_on_after_a_lost_frame() {
    // Frames go on after each: the next can only get lost if they do.
    let Some(mut c) = Comp::start("flip", "flip:3,flip:6,flip:9") else {
        return;
    };
    let frozen = |c: &Comp| c.log().matches("frozen: a frame never ended").count();
    let ok = c.wait(30, |c| {
        c.change();
        frozen(c) >= 3
    });
    assert!(ok, "{} recovered of 3:\n{}", frozen(&c), c.log());
    // And no more than those: an output that works is left alone.
    for _ in 0..30 {
        c.change();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(frozen(&c), 3, "{}", c.log());
}

#[test]
fn a_loop_that_stands_still_says_where() {
    let Some(mut c) = Comp::start("stall", "stall:3:11") else {
        return;
    };
    let ok = c.wait(40, |c| {
        c.change();
        c.log().contains("the event loop runs again")
    });
    let log = c.log();
    assert!(ok, "{log}");
    assert!(
        log.contains("the event loop has not turned for 5 s"),
        "{log}"
    );
    // The backtrace reaches into the C library's sleep.
    assert!(log.contains("clock_nanosleep"), "{log}");
}

struct App;
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore xdg_dialog_v1::XdgDialogV1);
delegate_noop!(App: ignore xdg_surface::XdgSurface);
delegate_noop!(App: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(App: ignore xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1);
delegate_noop!(App: ignore xdg_toplevel_icon_v1::XdgToplevelIconV1);
delegate_noop!(App: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(App: ignore xdg_wm_dialog_v1::XdgWmDialogV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut App,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

/// An app with a dialog window and an icon, which ends without tidying up.
fn dialog_app(c: &Comp) {
    let socket = UnixStream::connect(c.dir.join("run/cwd")).unwrap();
    let conn = Connection::from_socket(socket).unwrap();
    let (globals, mut queue) = registry_queue_init::<App>(&conn).unwrap();
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=4, ()).unwrap();
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).unwrap();
    let dialogs: xdg_wm_dialog_v1::XdgWmDialogV1 = globals.bind(&qh, 1..=1, ()).unwrap();
    let icons: xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1 =
        globals.bind(&qh, 1..=1, ()).unwrap();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).unwrap();

    let surface = compositor.create_surface(&qh, ());
    let toplevel = base
        .get_xdg_surface(&surface, &qh, ())
        .get_toplevel(&qh, ());
    dialogs.get_xdg_dialog(&toplevel, &qh, ());
    let pixels = std::fs::File::create_new(c.dir.join("icon")).unwrap();
    pixels.set_len(32 * 32 * 4).unwrap();
    let buffer = shm
        .create_pool(pixels.as_fd(), 32 * 32 * 4, &qh, ())
        .create_buffer(0, 32, 32, 32 * 4, wl_shm::Format::Argb8888, &qh, ());
    std::fs::remove_file(c.dir.join("icon")).unwrap();
    let icon = icons.create_icon(&qh, ());
    icon.add_buffer(&buffer, 1);
    icons.set_icon(&toplevel, Some(&icon));
    surface.commit();
    queue.roundtrip(&mut App).unwrap();
}

#[test]
fn a_dialog_goes_with_its_app() {
    let Some(mut c) = Comp::start("dialog", "") else {
        return;
    };
    dialog_app(&c);
    std::thread::sleep(Duration::from_millis(500));
    let before = c.open_files();
    for _ in 0..10 {
        dialog_app(&c);
    }
    let ok = c.wait(5, |c| c.open_files() <= before);
    assert!(ok, "{before} open files, then {}", c.open_files());
}
