//! The service on a private bus (no service directories: nothing real is
//! activated) against a mock compositor socket: an application registers,
//! the compositor reports its key, the application gets the signals;
//! System Settings edits one of Caelum's shortcuts; the files are saved.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use caelum_config::Action;
use caelum_config::plasma::Sources;
use caelum_ipc::{Event, KeyPhase, Request, encode};
use caelum_kglobalaccel::daemon::{Daemon, Paths};
use caelum_sysui::testbus::PrivateBus;
use wisp::dbus::{Connection, Message, Value};

const NAME: &str = "org.kde.kglobalaccel";
const META: i32 = 0x1000_0000;
const SHIFT: i32 = 0x0200_0000;
const ALT: i32 = 0x0800_0000;

fn scratch(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("caelum-kglobalaccel")
        .join(format!("{test}-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("config/caelum")).unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    dir
}

/// Socket paths must fit `sun_path` (108 bytes); target directories
/// may not, so sockets live under `~/.cache`, named after the scratch dir.
fn sock(dir: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let d = home.join(".cache/caelum-kglobalaccel-test");
    std::fs::create_dir_all(&d).unwrap();
    d.join(format!(
        "{}.sock",
        dir.file_name().unwrap().to_string_lossy()
    ))
}

fn strs(v: &[&str]) -> Value {
    Value::Array("s".into(), v.iter().map(|s| Value::str(*s)).collect())
}

fn seqs(keys: &[i32]) -> Value {
    Value::Array(
        "(ai)".into(),
        keys.iter()
            .map(|k| {
                Value::Struct(vec![Value::Array(
                    "i".into(),
                    vec![Value::I32(*k), Value::I32(0), Value::I32(0), Value::I32(0)],
                )])
            })
            .collect(),
    )
}

fn call(
    c: &mut Connection,
    path: &str,
    iface: &str,
    member: &str,
    body: Vec<Value>,
) -> std::io::Result<Message> {
    c.call(
        Message::call(NAME, path, iface, member, body),
        Duration::from_secs(5),
    )
}

/// The mock compositor's side of the connection.
struct Comp {
    reader: BufReader<UnixStream>,
    stream: UnixStream,
}

impl Comp {
    fn accept(listener: &UnixListener) -> Comp {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((s, _)) => {
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    return Comp {
                        reader: BufReader::new(s.try_clone().unwrap()),
                        stream: s,
                    };
                }
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("no connection from the service: {e}"),
            }
        }
    }

    /// The next request matching `pick`, answering each with a reply.
    fn wait<T>(&mut self, mut pick: impl FnMut(Request) -> Option<T>) -> T {
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "service closed the socket"
            );
            let req: Request = serde_json::from_str(&line).unwrap();
            self.stream
                .write_all(&encode(&Event::Reply {
                    ok: true,
                    message: None,
                }))
                .unwrap();
            if let Some(t) = pick(req) {
                return t;
            }
        }
    }

    fn key(&mut self, id: u32, phase: KeyPhase, time_ms: u32) {
        self.stream
            .write_all(&encode(&Event::GlobalShortcut { id, phase, time_ms }))
            .unwrap();
    }
}

fn signal(c: &mut Connection, path: &str, member: &str) -> Message {
    c.wait_signal(path, member, Duration::from_secs(5))
        .unwrap()
        .unwrap_or_else(|| panic!("no {member} on {path}"))
}

fn run(dir: &Path, bus: &str, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let paths = Paths {
        rc: dir.join("config/kglobalshortcutsrc"),
        state: dir.join("state/kglobalshortcutsstaterc"),
        caelum_toml: dir.join("config/caelum/caelum.toml"),
        socket: sock(dir),
    };
    let src = Sources {
        home: dir.to_owned(),
        config_home: dir.join("config"),
        data_home: dir.join("data"),
    };
    let bus = bus.to_owned();
    std::thread::spawn(move || {
        let mut d = Daemon::start(paths, src, &bus).unwrap();
        while !stop.load(Ordering::Relaxed) {
            d.step(Duration::from_millis(20), None).unwrap();
        }
        d.finish();
    })
}

#[test]
fn registers_fires_and_edits() {
    let dir = scratch("serve");
    std::fs::write(
        dir.join("config/kglobalshortcutsrc"),
        "[kwin]\nWindow Close=Alt+F4,Alt+F4,Close Window\n_k_friendly_name=KWin\n\n[org.kde.obs]\n_k_friendly_name=OBS\nrecord=Meta+Shift+R,none,Record\n",
    )
    .unwrap();
    let toml = "# mine\n[[shortcut]]\nkeys = [\"Alt+F4\"]\naction = \"close_window\"\nkde = \"kwin/Window Close\"\n";
    std::fs::write(dir.join("config/caelum/caelum.toml"), toml).unwrap();
    let listener = UnixListener::bind(sock(&dir)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let bus = PrivateBus::start(&dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = run(&dir, &bus.address, stop.clone());
    let mut comp = Comp::accept(&listener);
    // Nothing is present yet: no grabs.
    assert_eq!(
        comp.wait(|r| if let Request::SetGlobalShortcuts { grabs } = r {
            Some(grabs)
        } else {
            None
        }),
        []
    );

    let mut app = Connection::open(&bus.address).unwrap();
    app.add_match("type='signal'").unwrap();
    let id = ["org.kde.obs", "record", "OBS", "Record"];
    call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "doRegister",
        vec![strs(&id)],
    )
    .unwrap();
    call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "setShortcutKeys",
        vec![strs(&id), seqs(&[META | SHIFT | 0x52]), Value::U32(8)],
    )
    .unwrap();
    let r = call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "setShortcutKeys",
        vec![strs(&id), seqs(&[META | 0x51]), Value::U32(2)],
    )
    .unwrap();
    // The stored keys win over the application's.
    assert_eq!(r.body, vec![seqs(&[META | SHIFT | 0x52])]);
    let grabs = comp.wait(|r| {
        if let Request::SetGlobalShortcuts { grabs } = r {
            Some(grabs)
        } else {
            None
        }
    });
    assert_eq!(grabs.len(), 1);
    assert_eq!(grabs[0].keys, ["Super+Shift+r"]);
    let gid = grabs[0].id;

    comp.key(gid, KeyPhase::Pressed, 42);
    let s = signal(&mut app, "/component/org_kde_obs", "globalShortcutPressed");
    assert_eq!(
        s.body,
        vec![
            Value::str("org.kde.obs"),
            Value::str("record"),
            Value::I64(42)
        ]
    );
    comp.key(gid, KeyPhase::Released, 50);
    signal(&mut app, "/component/org_kde_obs", "globalShortcutReleased");

    // System Settings: one of Caelum's own shortcuts.
    let close = ["kwin", "Window Close", "KWin", "Close Window"];
    call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "setForeignShortcutKeys",
        vec![strs(&close), seqs(&[META | 0x51])],
    )
    .unwrap();
    let s = signal(&mut app, "/kglobalaccel", "yourShortcutsChanged");
    assert_eq!(s.body[1], seqs(&[META | 0x51]));
    comp.wait(|r| (r == Request::ReloadConfig).then_some(()));
    let text = std::fs::read_to_string(dir.join("config/caelum/caelum.toml")).unwrap();
    assert!(
        text.starts_with("# mine\n[[shortcut]]\nkeys = [\"Super+q\"]"),
        "{text}"
    );
    let r = call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "getComponent",
        vec![Value::str("kwin")],
    )
    .unwrap();
    assert_eq!(r.body, vec![Value::Path("/component/kwin".into())]);
    let infos = call(
        &mut app,
        "/component/kwin",
        "org.kde.kglobalaccel.Component",
        "allShortcutInfos",
        vec![],
    )
    .unwrap();
    let info = &infos.body[0].items()[0];
    assert_eq!(info.items()[0], Value::str("Window Close"));
    assert_eq!(
        info.items()[6],
        Value::Array("i".into(), vec![Value::I32(META | 0x51)])
    );
    assert_eq!(
        info.items()[7],
        Value::Array("i".into(), vec![Value::I32(ALT | 0x0100_0033)])
    );
    let e = call(
        &mut app,
        "/kglobalaccel",
        "org.kde.KGlobalAccel",
        "getComponent",
        vec![Value::str("nope")],
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("org.kde.kglobalaccel.NoSuchComponent"),
        "{e}"
    );
    // Scripts invoke KWin's shortcuts: Caelum runs its action.
    call(
        &mut app,
        "/component/kwin",
        "org.kde.kglobalaccel.Component",
        "invokeShortcut",
        vec![Value::str("Window Close")],
    )
    .unwrap();
    comp.wait(|r| {
        (r == Request::RunAction {
            action: Action::CloseWindow,
        })
        .then_some(())
    });
    let props = call(
        &mut app,
        "/component/kwin",
        "org.freedesktop.DBus.Properties",
        "Get",
        vec![
            Value::str("org.kde.kglobalaccel.Component"),
            Value::str("friendlyName"),
        ],
    )
    .unwrap();
    assert_eq!(props.body, vec![Value::variant(Value::str("KWin"))]);

    // The compositor goes away while the key is held: released.
    comp.key(gid, KeyPhase::Pressed, 60);
    signal(&mut app, "/component/org_kde_obs", "globalShortcutPressed");
    drop(comp);
    signal(&mut app, "/component/org_kde_obs", "globalShortcutReleased");

    stop.store(true, Ordering::Relaxed);
    daemon.join().unwrap();
    let rc = std::fs::read_to_string(dir.join("config/kglobalshortcutsrc")).unwrap();
    assert!(
        rc.contains("[kwin]\nWindow Close=Alt+F4,Alt+F4,Close Window\n"),
        "{rc}"
    );
    assert!(
        rc.contains(
            "[org.kde.obs]\n_k_friendly_name=OBS\nrecord=Meta+Shift+R,Meta+Shift+R,Record\n"
        ),
        "{rc}"
    );
    let state = std::fs::read_to_string(dir.join("state/kglobalshortcutsstaterc")).unwrap();
    assert!(state.contains("[$General]\nLastSerial="), "{state}");
    std::fs::remove_file(sock(&dir)).unwrap();
}

/// System Settings' "Add New > Command": it writes a desktop file with
/// `NoDisplay`, registers it and asks for its component. The daemon knew no
/// such component, so the page showed an error and no row to set a key in.
#[test]
fn a_command_added_in_system_settings_gets_a_component() {
    let dir = scratch("command");
    let apps = dir.join("data/applications");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::write(
        apps.join("net.local.notes.sh.desktop"),
        "[Desktop Entry]\nExec=/bin/true\nName=notes.sh\nNoDisplay=true\nStartupNotify=false\nType=Application\nX-KDE-GlobalAccel-CommandShortcut=true\n",
    )
    .unwrap();
    let bus = PrivateBus::start(&dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = run(&dir, &bus.address, stop.clone());
    let mut app = Connection::open(&bus.address).unwrap();
    let id = [
        "net.local.notes.sh.desktop",
        "_launch",
        "notes.sh",
        "notes.sh",
    ];
    let mut ask = |member: &str, args: Vec<Value>| {
        call(
            &mut app,
            "/kglobalaccel",
            "org.kde.KGlobalAccel",
            member,
            args,
        )
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while ask("doRegister", vec![strs(&id)]).is_err() {
        assert!(std::time::Instant::now() < deadline, "no daemon");
        std::thread::sleep(Duration::from_millis(50));
    }
    ask("getComponent", vec![Value::str(id[0])]).expect("its component");
    ask(
        "setShortcutKeys",
        vec![strs(&id), seqs(&[META | 0x4e]), Value::U32(4)],
    )
    .unwrap();
    let keys = ask("shortcutKeys", vec![strs(&id)]).unwrap();
    assert_eq!(keys.body, vec![seqs(&[META | 0x4e])]);
    stop.store(true, Ordering::Relaxed);
    daemon.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An application installed while the session runs gets its default
/// shortcut at once, and one that is removed loses it. Both waited for the
/// next login.
#[test]
fn an_installed_application_gets_its_shortcut() {
    let dir = scratch("install");
    let apps = dir.join("data/applications");
    std::fs::create_dir_all(&apps).unwrap();
    let listener = UnixListener::bind(sock(&dir)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let bus = PrivateBus::start(&dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let daemon = run(&dir, &bus.address, stop.clone());
    let mut comp = Comp::accept(&listener);
    let grabs = |r| match r {
        Request::SetGlobalShortcuts { grabs } => Some(grabs),
        _ => None,
    };
    assert_eq!(comp.wait(grabs), []);

    // As a package manager does: another name first, then a rename.
    let (new, file) = (apps.join(".new"), apps.join("org.kde.notes.desktop"));
    std::fs::write(
        &new,
        "[Desktop Entry]\nType=Application\nName=Notes\nExec=/bin/true\nX-KDE-Shortcuts=Meta+N\n",
    )
    .unwrap();
    std::fs::rename(&new, &file).unwrap();
    let got = comp.wait(grabs);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].keys, ["Super+n"]);

    std::fs::remove_file(&file).unwrap();
    assert_eq!(comp.wait(grabs), []);
    stop.store(true, Ordering::Relaxed);
    daemon.join().unwrap();
    std::fs::remove_file(sock(&dir)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn second_instance_refuses() {
    let dir = scratch("twice");
    let bus = PrivateBus::start(&dir).unwrap();
    let mut other = Connection::open(&bus.address).unwrap();
    let r = other
        .call(
            Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                vec![Value::str(NAME), Value::U32(4)],
            ),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(r.body, vec![Value::U32(1)]);
    let paths = Paths {
        rc: dir.join("config/kglobalshortcutsrc"),
        state: dir.join("state/kglobalshortcutsstaterc"),
        caelum_toml: dir.join("config/caelum/caelum.toml"),
        socket: sock(&dir),
    };
    let src = Sources {
        home: dir.clone(),
        config_home: dir.join("config"),
        data_home: dir.join("data"),
    };
    let e = Daemon::start(paths, src, &bus.address)
        .err()
        .expect("must refuse");
    assert!(e.contains("owned by another program"), "{e}");
}
