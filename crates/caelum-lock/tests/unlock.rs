//! The lock screen against a throwaway PAM stack: a private PAM directory
//! (read through `pam_start_confdir`) whose only check is this test binary,
//! run by pam_exec with the typed password on its standard input. The
//! user's account and /etc/pam.d are never used.

use caelum_lock::pam::{self, Password};
use caelum_lock::ui::{self, Lock, Msg, Settings};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use wisp::Headless;

const SECRET: &str = "caelum-test-secret";
const MARKER: &str = "caelum_pam_checker_marker";

/// Run by pam_exec: succeed only for SECRET (pam_exec sends it with a
/// trailing NUL). Does nothing in a normal test run.
#[test]
fn checker() {
    if !std::env::args().any(|a| a == MARKER) {
        return;
    }
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin(), &mut got).ok();
    while got.last() == Some(&0) {
        got.pop();
    }
    std::process::exit(if got == SECRET.as_bytes() { 0 } else { 1 });
}

/// A private PAM directory with the service `caelum-test`.
fn confdir(name: &str) -> PathBuf {
    let home = std::env::var("HOME").expect("HOME");
    let dir = PathBuf::from(home).join(format!(
        ".cache/caelum-test/pam-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let me = std::env::current_exe().unwrap();
    let stack = format!(
        // Brackets keep a path with spaces one argument (pam.conf(5)).
        "auth optional pam_echo.so Checking for %u\nauth required pam_exec.so expose_authtok quiet [{}] checker --exact {MARKER} --test-threads=1 -q\n",
        me.display()
    );
    std::fs::write(dir.join("caelum-test"), stack).unwrap();
    dir
}

fn user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "nobody".into())
}

fn password(s: &str) -> Password {
    let mut p = Password::default();
    assert!(p.push_str(s));
    p
}

#[test]
fn pam_accepts_only_the_right_password() {
    let dir = confdir("pam");
    let good = pam::authenticate("caelum-test", &user(), Some(&dir), password(SECRET));
    assert!(good.ok, "{good:?}");
    assert_eq!(
        good.notes,
        vec![format!("Checking for {}", user())],
        "module messages reach the screen"
    );
    let bad = pam::authenticate("caelum-test", &user(), Some(&dir), password("wrong"));
    assert!(!bad.ok, "{bad:?}");
    let empty = pam::authenticate("caelum-test", &user(), Some(&dir), Password::default());
    assert!(!empty.ok, "{empty:?}");
    let missing = pam::authenticate(
        "caelum-no-such-service",
        &user(),
        Some(&dir),
        password(SECRET),
    );
    assert!(
        !missing.ok,
        "an unknown service must not unlock: {missing:?}"
    );
    std::fs::remove_file(dir.join("caelum-test")).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

fn settle_until(h: &mut Headless<Lock>, what: &str, f: impl Fn(&Headless<Lock>) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
        h.settle();
    }
}

/// One process-wide exit status, so the screen tests run one after another.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn wrong_then_right_password_unlocks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = confdir("ui");
    let s = Settings {
        service: "caelum-test".into(),
        confdir: Some(dir.clone()),
        login: user(),
        display_name: "Test User".into(),
        theme: wisp::ui::Theme::dark(),
        ready: None,
        look: ui::Look::default(),
        grace: None,
    };
    ui::EXIT.store(1, Ordering::SeqCst);
    let mut h = Headless::without_window(Lock::new(s), 1.0);
    assert!(h.locked(), "a lock surface per output locks the session");
    let w = h.windows()[0];
    h.save_png(w, dir.join("locked.png")).unwrap();

    h.type_text(w, "nope");
    h.key(w, enter());
    settle_until(&mut h, "the failed check", |h| {
        h.access_tree(w)
            .is_some_and(|t| format!("{t:?}").contains("Unlocking failed"))
    });
    assert!(h.locked(), "a wrong password keeps it locked");
    h.save_png(w, dir.join("failed.png")).unwrap();

    h.type_text(w, SECRET);
    h.key(w, enter());
    settle_until(&mut h, "the unlock", |h| !h.locked());
    assert_eq!(ui::EXIT.load(Ordering::SeqCst), ui::EXIT_UNLOCKED);
    assert!(h.windows().is_empty(), "unlocking closes the lock surfaces");
    eprintln!("screens in {}", dir.display());
}

#[test]
fn compositor_refusal_is_not_an_unlock() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let s = Settings {
        service: "caelum-test".into(),
        confdir: None,
        login: user(),
        display_name: "x".into(),
        theme: wisp::ui::Theme::dark(),
        ready: None,
        look: ui::Look::default(),
        grace: None,
    };
    ui::EXIT.store(1, Ordering::SeqCst);
    let mut h = Headless::without_window(Lock::new(s), 1.0);
    let w = h.windows()[0];
    h.send(Msg::Key(w));
    h.compositor_ends_lock();
    // The headless backend reports `locked` at once, so this is the
    // compositor ending a granted lock: the screen is no longer locked.
    assert_eq!(ui::EXIT.load(Ordering::SeqCst), ui::EXIT_UNLOCKED);
}

/// Plasma's greeter: the prompt starts hidden, shows on the output the
/// pointer moves on (the second motion) or a key, and only there.
#[test]
fn prompt_follows_the_pointer() {
    use wisp::event::PointerKind;
    use wisp::prelude::{OutputInfo, Point};
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = confdir("prompt");
    let s = Settings {
        service: "caelum-test".into(),
        confdir: None,
        login: user(),
        display_name: "Test User".into(),
        theme: wisp::ui::Theme::dark(),
        ready: None,
        look: ui::Look::default(),
        grace: None,
    };
    ui::EXIT.store(1, Ordering::SeqCst);
    let mut h = Headless::without_window(Lock::new(s), 1.0);
    let out = |name: &str, x| OutputInfo {
        name: name.into(),
        x,
        width: 1920,
        height: 1080,
        scale: 1,
        ..Default::default()
    };
    h.set_outputs(vec![out("A", 0), out("B", 1920)]);
    let ws = h.windows();
    assert_eq!(ws.len(), 2, "a lock surface per output");
    let has = |h: &Headless<Lock>, w, what: &str| {
        h.access_tree(w)
            .is_some_and(|t| format!("{t:?}").contains(what))
    };
    assert!(
        ws.iter().all(|&w| !has(&h, w, "Password")),
        "the prompt starts hidden"
    );
    assert!(ws.iter().all(|&w| !has(&h, w, "Test User")));

    // The first motion only arms it (`seenPositionChange`).
    h.pointer(ws[1], PointerKind::Move, Point::new(100.0, 100.0));
    assert_eq!(h.app().prompt_on(), None);
    h.pointer(ws[1], PointerKind::Move, Point::new(110.0, 100.0));
    assert_eq!(h.app().prompt_on(), Some(ws[1]));
    settle_until(&mut h, "the prompt", |h| has(h, ws[1], "Password"));
    assert!(
        !has(&h, ws[0], "Password"),
        "only the active output shows the field"
    );
    assert!(has(&h, ws[1], "Test User"));
    h.save_png(ws[1], dir.join("prompt.png")).unwrap();
    h.save_png(ws[0], dir.join("other.png")).unwrap();

    // A key on the other output moves the prompt there.
    h.type_text(ws[0], "x");
    assert_eq!(h.app().prompt_on(), Some(ws[0]));
    // Escape hides it and clears the password.
    h.key(ws[0], key(wisp::prelude::Key::Escape));
    assert_eq!(h.app().prompt_on(), None);
    eprintln!("screens in {}", dir.display());
}

/// No buses, no wallpaper (`Look::default`).
fn grace_settings(grace: Option<Duration>) -> Settings {
    Settings {
        service: "caelum-test".into(),
        confdir: None,
        login: user(),
        display_name: "x".into(),
        theme: wisp::ui::Theme::dark(),
        ready: None,
        look: ui::Look::default(),
        grace,
    }
}

/// Plasma's `LockGrace`, as `KSldApp::userActivity` applies it: during an
/// idle lock's grace period input unlocks without the password. The
/// first motion on a surface only arms (it may be the pointer entering as
/// the surface maps); a later one, a key, a button or the wheel unlocks.
#[test]
fn input_within_the_grace_period_unlocks() {
    use wisp::event::{MouseButton, PointerKind};
    use wisp::prelude::Point;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let start = |grace| {
        ui::EXIT.store(1, Ordering::SeqCst);
        let h = Headless::without_window(Lock::new(grace_settings(grace)), 1.0);
        assert!(h.locked());
        h
    };
    let at = Point::new(100.0, 100.0);
    let grace = Some(Duration::from_secs(30));

    let mut h = start(grace);
    let w = h.windows()[0];
    h.pointer(w, PointerKind::Move, at);
    assert!(h.locked(), "the first motion only arms");
    h.pointer(w, PointerKind::Move, Point::new(105.0, 100.0));
    assert!(!h.locked(), "a second motion within the grace unlocks");
    assert_eq!(ui::EXIT.load(Ordering::SeqCst), ui::EXIT_UNLOCKED);

    for input in ["key", "button", "wheel"] {
        let mut h = start(grace);
        let w = h.windows()[0];
        match input {
            "key" => h.type_text(w, "a"),
            "button" => h.pointer(w, PointerKind::Down(MouseButton::Left), at),
            _ => h.pointer(w, PointerKind::Wheel { dx: 0.0, dy: 3.0 }, at),
        }
        assert!(!h.locked(), "{input} within the grace unlocks");
        assert_eq!(ui::EXIT.load(Ordering::SeqCst), ui::EXIT_UNLOCKED);
    }

    // No grace (a lock on request), or the session ended it: the password.
    for ended in [false, true] {
        let mut h = start(if ended { grace } else { None });
        if ended {
            h.send(Msg::EndGrace);
        }
        let w = h.windows()[0];
        h.type_text(w, "a");
        h.pointer(w, PointerKind::Down(MouseButton::Left), at);
        h.pointer(w, PointerKind::Move, at);
        h.pointer(w, PointerKind::Move, Point::new(105.0, 100.0));
        assert!(h.locked(), "ended {ended}: input needs the password");
        assert_eq!(h.app().prompt_on(), Some(w), "it shows the prompt instead");
    }

    // After the grace period.
    let mut h = start(Some(Duration::from_millis(200)));
    std::thread::sleep(Duration::from_millis(300));
    let w = h.windows()[0];
    h.type_text(w, "a");
    assert!(h.locked(), "input after the grace needs the password");
}

/// Plasma hides Switch User when kdeglobals restricts `start_new_session`.
#[test]
fn switch_user_follows_the_restriction() {
    use caelum_lock::ui::Actions;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for allow in [true, false] {
        let mut s = grace_settings(None);
        s.look.lock.allow_switch_user = allow;
        ui::EXIT.store(1, Ordering::SeqCst);
        let mut h = Headless::without_window(Lock::new(s), 1.0);
        let w = h.windows()[0];
        h.send(Msg::Actions(Actions {
            suspend: true,
            hibernate: false,
            switch_user: true,
        }));
        h.type_text(w, "x");
        settle_until(&mut h, "the prompt", |h| {
            h.access_tree(w)
                .is_some_and(|t| format!("{t:?}").contains("Sleep"))
        });
        let tree = format!("{:?}", h.access_tree(w).unwrap());
        assert_eq!(tree.contains("Switch User"), allow, "allowed {allow}");
    }
}

/// The greeter as someone would see it: this machine's lock-screen
/// wallpaper, the user's buttons (Sleep, Switch User) and a player. Writes
/// the idle and the prompt screens under ~/.cache/caelum-test. Reads the
/// desktop's configuration and wallpaper; touches no bus.
#[test]
#[ignore = "reads this machine's wallpaper; run with --ignored to draw the screens"]
fn greeter_screens() {
    use caelum_lock::media::Player;
    use wisp::event::PointerKind;
    use wisp::prelude::Point;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = confdir("screens");
    let cache = dir.join("cache");
    let open = |what: &str| {
        let mut look = ui::Look::from_config(&caelum_config::Config::default());
        look.system_bus = None;
        look.session_bus = None;
        look.screens_off = false;
        look.cache = Some(cache.clone());
        let s = Settings {
            service: "caelum-test".into(),
            confdir: None,
            login: user(),
            display_name: "Test User".into(),
            theme: wisp::ui::Theme::dark(),
            ready: None,
            look,
            grace: None,
        };
        let t = Instant::now();
        let mut h = Headless::without_window(Lock::new(s), 1.0);
        let end = Instant::now() + Duration::from_secs(120);
        while !h.app().backdrops_ready() {
            assert!(Instant::now() < end, "the wallpaper never came");
            std::thread::sleep(Duration::from_millis(5));
            h.settle();
        }
        eprintln!("{what}: blurred backdrop ready after {:?}", t.elapsed());
        h
    };
    let cached = |c: &std::path::Path| {
        std::fs::read_dir(c)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "frames"))
                    .count()
            })
            .unwrap_or(0)
    };
    {
        let mut first = open("first lock (decode)");
        let end = Instant::now() + Duration::from_secs(20);
        while cached(&cache) == 0 {
            assert!(Instant::now() < end, "the keyframes were never cached");
            std::thread::sleep(Duration::from_millis(10));
            first.settle();
        }
    }
    let mut h = open("second lock (cache)");
    let w = h.windows()[0];
    let wait = |h: &mut Headless<Lock>, ms| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            h.settle();
        }
    };
    wait(&mut h, 900);
    h.save_png(w, dir.join("idle.png")).unwrap();
    h.send(Msg::Actions(ui::Actions {
        suspend: true,
        hibernate: false,
        switch_user: true,
    }));
    h.send(Msg::MediaNow(Some(Player {
        bus_name: "org.mpris.MediaPlayer2.test".into(),
        identity: "Test Player".into(),
        title: "A Song".into(),
        artist: "An Artist".into(),
        status: "Playing".into(),
        can_control: true,
        can_prev: true,
        can_next: true,
        art: None,
    })));
    h.pointer(w, PointerKind::Move, Point::new(10.0, 10.0));
    h.pointer(w, PointerKind::Move, Point::new(12.0, 10.0));
    wait(&mut h, 400);
    h.save_png(w, dir.join("half.png")).unwrap();
    wait(&mut h, 600);
    h.type_text(w, "secret");
    wait(&mut h, 100);
    h.save_png(w, dir.join("prompt.png")).unwrap();
    eprintln!("screens in {}", dir.display());
}

fn key(k: wisp::prelude::Key) -> wisp::prelude::KeyEvent {
    wisp::prelude::KeyEvent {
        key: k,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}

fn enter() -> wisp::prelude::KeyEvent {
    wisp::prelude::KeyEvent {
        key: wisp::prelude::Key::Enter,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}
