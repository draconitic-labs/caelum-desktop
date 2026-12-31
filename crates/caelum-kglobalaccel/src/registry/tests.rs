use super::*;
use crate::qtkeys;
use caelum_ipc::KeyPhase as P;
use std::path::Path;

const META: u32 = qtkeys::META;
const ALT: u32 = qtkeys::ALT;
const CTRL: u32 = qtkeys::CTRL;
const F4: u32 = 0x0100_0033;
const K: u32 = 0x4b;
const Q: u32 = 0x51;
const X: u32 = 0x58;
const Y: u32 = 0x59;
const VOLUME_MUTE: u32 = 0x0100_0071;

fn sources(name: &str) -> Sources {
    let d = std::env::temp_dir().join(format!("caelum-kga-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(d.join("data")).unwrap();
    Sources {
        home: d.clone(),
        config_home: d.join("config"),
        data_home: d.join("data"),
    }
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

const RC: &str = "[KDE Keyboard Layout Switcher]\n\
Switch to Next Keyboard Layout=Meta+Alt+K,Meta+Alt+K,\n\
_k_friendly_name=Keyboard Layout Switcher\n\
\n\
[kmix]\n\
_k_friendly_name=Audio Volume\n\
mic_mute=Microphone Mute\\tMeta+Volume Mute,Microphone Mute\\tMeta+Volume Mute,Mute Microphone\n\
push_to_talk=none,none,Push to talk\n\
\n\
[kwin]\n\
View Zoom In=Meta++\\tMeta+=,Meta++\\tMeta+=,Zoom In\n\
View Zoom Out=Meta+-,Meta+-,Zoom Out\n\
Window Close=Alt+F4,Alt+F4,Close Window\n\
_k_friendly_name=KWin\n\
\n\
[kwin][$InverseAction]\n\
View Zoom In=View Zoom Out\n\
\n\
[org.kde.obs]\n\
_k_friendly_name=OBS\n\
record=Ctrl+X\\\\, Ctrl+Y\\tMeta+Shift+R,none,Record\n";

const STATE: &str =
    "[$General]\nLastSerial=40\n\n[kmix]\nmic_mute=3\npush_to_talk=4\n\n[org.kde.obs]\nrecord=9\n";

fn loaded(name: &str) -> (Registry, Ini, Ini) {
    let mut r = Registry::new(sources(name));
    let (rc, state) = (Ini::parse(RC), Ini::parse(STATE));
    r.load(&rc, &state, &[]);
    (r, rc, state)
}

fn table(entries: &[(&str, Action, Option<&str>)]) -> Vec<caelum_config::Shortcut> {
    entries
        .iter()
        .map(|(k, a, o)| caelum_config::Shortcut {
            keys: vec![(*k).to_owned()],
            action: a.clone(),
            kde: o.map(str::to_owned),
        })
        .collect()
}

#[test]
fn files_round_trip_unchanged() {
    let (mut r, mut rc, mut state) = loaded("round-trip");
    // Four shortcuts had no serial: they get the next ones, as kglobalacceld
    // gives them.
    assert_eq!(r.last_serial, 40 + 4);
    let before = rc.to_text();
    r.save(&mut rc, &mut state);
    assert_eq!(rc.to_text(), before);
    assert_eq!(state.get(&["kmix"], "mic_mute"), Some("3"));
    assert_eq!(state.get(&["$General"], "LastSerial"), Some("44"));
    let obs = r.find_action("org.kde.obs", "record").unwrap();
    assert_eq!(
        r.shortcut(&obs).unwrap().keys,
        [vec![CTRL | X, CTRL | Y], vec![META | qtkeys::SHIFT | 0x52]]
    );
    assert_eq!(
        r.shortcut(&("kwin".into(), "default".into(), "View Zoom In".into()))
            .unwrap()
            .inverse,
        "View Zoom Out"
    );
}

/// A KF6 application registers: defaults, then its keys with autoloading.
fn register(r: &mut Registry, comp: &str, name: &str, keys: &[Seq]) -> Vec<Seq> {
    let id = ids(&[comp, name, "App", "Action"]);
    r.do_register(&id);
    r.set_shortcut_keys(&id, keys, IS_DEFAULT);
    r.set_shortcut_keys(&id, keys, SET_PRESENT)
}

#[test]
fn application_shortcut_registers_grabs_and_signals() {
    let (mut r, ..) = loaded("app");
    assert!(r.grabs().is_empty(), "nothing registered yet");
    // A fresh shortcut takes the application's keys.
    assert_eq!(
        register(&mut r, "org.kde.app", "go", &[vec![META | K]]),
        [vec![META | K]]
    );
    // A stored one keeps the stored keys and becomes present.
    assert_eq!(
        register(&mut r, "org.kde.obs", "record", &[vec![META | Q]]).len(),
        2
    );
    let grabs = r.grabs();
    // The lower serial first; the sequence becomes chords.
    let keys: Vec<Vec<String>> = grabs.iter().map(|g| g.keys.clone()).collect();
    assert_eq!(
        keys,
        [
            ids(&["Ctrl+x", "Ctrl+y"]),
            ids(&["Super+Shift+r"]),
            ids(&["Super+k"])
        ]
    );
    let go = grabs[2].id;
    assert_eq!(grabs[0].id, grabs[1].id);
    r.key_event(go, P::Pressed, 5);
    r.key_event(go, P::Pressed, 6);
    r.key_event(go, P::Repeated, 7);
    r.key_event(go, P::Released, 8);
    r.key_event(go, P::Released, 9);
    let phases: Vec<(P, u32)> = r
        .effects
        .drain(..)
        .map(|e| match e {
            Effect::Signal {
                component,
                name,
                phase,
                time_ms,
            } => {
                assert_eq!((component.as_str(), name.as_str()), ("org.kde.app", "go"));
                (phase, time_ms)
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        phases,
        [(P::Pressed, 5), (P::Repeated, 7), (P::Released, 8)]
    );
}

#[test]
fn every_press_is_released() {
    let (mut r, ..) = loaded("pairing");
    register(&mut r, "org.kde.app", "talk", &[vec![META | K]]);
    let id = r.grabs()[0].id;
    let signals = |r: &mut Registry| -> Vec<P> {
        r.effects
            .drain(..)
            .filter_map(|e| match e {
                Effect::Signal { phase, .. } => Some(phase),
                _ => None,
            })
            .collect()
    };
    // Deactivated while held.
    r.key_event(id, P::Pressed, 1);
    r.set_inactive(&ids(&["org.kde.app", "talk"]));
    assert_eq!(signals(&mut r), [P::Pressed, P::Released]);
    assert!(r.grabs().is_empty());
    r.key_event(id, P::Pressed, 1);
    assert!(
        signals(&mut r).is_empty(),
        "an inactive shortcut does not fire"
    );
    // Keys changed while held.
    register(&mut r, "org.kde.app", "talk", &[]);
    r.key_event(id, P::Pressed, 1);
    r.set_foreign_shortcut_keys(&ids(&["org.kde.app", "talk"]), &[vec![META | Q]]);
    assert_eq!(signals(&mut r), [P::Pressed, P::Released]);
    // The compositor went away while held.
    let id = r.grabs()[0].id;
    r.key_event(id, P::Pressed, 1);
    r.release_all();
    assert_eq!(signals(&mut r), [P::Pressed, P::Released]);
    // Blocked while held, then unregistered.
    r.key_event(id, P::Pressed, 1);
    r.block(true);
    assert!(r.grabs().is_empty());
    r.block(false);
    r.key_event(id, P::Pressed, 1);
    assert!(r.unregister("org.kde.app", "talk"));
    assert_eq!(
        signals(&mut r),
        [P::Pressed, P::Released, P::Pressed, P::Released]
    );
    // invokeShortcut pairs too (kglobalacceld sends only Pressed).
    register(&mut r, "org.kde.app", "other", &[vec![META | X]]);
    r.invoke("org.kde.app", "other", None);
    assert_eq!(signals(&mut r), [P::Pressed, P::Released]);
}

#[test]
fn caelum_table_is_shown_and_edited_as_plasma_shortcuts() {
    let (mut r, mut rc, mut state) = loaded("caelum");
    r.set_table(table(&[
        ("Alt+F4", Action::CloseWindow, Some("kwin/Window Close")),
        (
            "Super+Alt+t",
            Action::Spawn {
                command: ids(&["foot"]),
            },
            None,
        ),
    ]));
    let close = r.find_action("kwin", "Window Close").unwrap();
    let s = r.shortcut(&close).unwrap().clone();
    assert_eq!(r.keys(&s), [vec![ALT | F4]]);
    assert!(s.present, "Caelum implements it");
    // Never grabbed: the compositor's own table runs it.
    assert!(r.grabs().is_empty());
    // System Settings sets other keys: caelum.toml changes, not the rc file.
    let id = ids(&["kwin", "Window Close", "KWin", "Close Window"]);
    assert_eq!(
        r.set_foreign_shortcut_keys(&id, &[vec![META | Q]]),
        Some(vec![vec![META | Q]])
    );
    assert_eq!(
        r.effects.drain(..).collect::<Vec<_>>(),
        [Effect::SetCaelumKeys {
            owner: Owner {
                action: Action::CloseWindow,
                kde: Some("kwin/Window Close".into())
            },
            keys: ids(&["Super+q"])
        }]
    );
    let s = r.shortcut(&close).unwrap().clone();
    assert_eq!(r.keys(&s), [vec![META | Q]]);
    let before = rc.to_text();
    r.save(&mut rc, &mut state);
    assert_eq!(rc.to_text(), before, "the rc file keeps Plasma's keys");
    // Caelum's keys count when another application asks.
    assert!(!r.available(&[META | Q], "org.kde.app"));
    assert!(r.available(&[ALT | F4], "org.kde.app"));
    let by_key = r
        .action_for_key(&[META | Q])
        .map(|(c, _, s)| (c.unique.clone(), s.unique.clone()));
    assert_eq!(by_key, Some(("kwin".into(), "Window Close".into())));
    // An entry without an origin shows under `caelum`; invoking runs it.
    let caelum = r.component(CAELUM).unwrap();
    let name = caelum.contexts[0].shortcuts[0].unique.clone();
    assert_eq!(
        caelum.contexts[0].shortcuts[0].friendly,
        "Spawn command=[\"foot\"]"
    );
    r.invoke(CAELUM, &name, None);
    assert_eq!(
        r.effects.drain(..).collect::<Vec<_>>(),
        [Effect::Run(Action::Spawn {
            command: ids(&["foot"])
        })]
    );
    // An application registering Caelum's action leaves the table alone.
    let id = ids(&["kwin", "Window Close", "KWin", "Close Window"]);
    r.set_shortcut_keys(&id, &[vec![ALT | F4]], SET_PRESENT);
    assert!(r.effects.is_empty());
}

#[test]
fn sequences_overlap_as_kglobalacceld_checks() {
    assert!(contains(&[CTRL | X, CTRL | Y], &[CTRL | X]));
    assert!(contains(&[CTRL | X, CTRL | Y], &[CTRL | Y]));
    assert!(!contains(&[CTRL | X], &[CTRL | X]));
    assert!(!contains(&[CTRL | X, CTRL | Y], &[CTRL | Q]));
    let (r, ..) = loaded("overlap");
    // OBS holds Ctrl+X, Ctrl+Y.
    assert!(!r.available(&[CTRL | X], "org.kde.app"));
    assert!(r.available(&[CTRL | X], "org.kde.obs|other"));
    assert!(!r.available(&[CTRL | X], "org.kde.obs"));
    assert_eq!(r.shortcuts_by_key(&[CTRL | X], 0).len(), 0);
    assert_eq!(r.shortcuts_by_key(&[CTRL | X], 2).len(), 1);
    assert_eq!(
        r.shortcuts_by_key(&[CTRL | X, CTRL | Y, CTRL | Q], 1).len(),
        1
    );
}

#[test]
fn lock_screen_allow_list() {
    assert!(allowed_while_locked("kmix", "mute"));
    assert!(
        allowed_while_locked("kmix", "mic_mute"),
        "the patterns are unanchored"
    );
    assert!(allowed_while_locked(
        "KDE Keyboard Layout Switcher",
        "Switch keyboard layout to English"
    ));
    assert!(!allowed_while_locked("kmix", "push_to_talk"));
    assert!(!allowed_while_locked("org.kde.obs", "record"));
    let (mut r, ..) = loaded("locked");
    // The stored `none` wins over what the application asks for.
    assert!(register(&mut r, "kmix", "push_to_talk", &[vec![VOLUME_MUTE | META]]).is_empty());
    r.set_foreign_shortcut_keys(&ids(&["kmix", "push_to_talk"]), &[vec![VOLUME_MUTE | META]]);
    register(&mut r, "kmix", "increase_volume_custom", &[vec![META | K]]);
    // Caelum runs mic_mute itself: not grabbed.
    register(&mut r, "kmix", "mic_mute", &[]);
    let grabs: Vec<(Vec<String>, bool)> = r
        .grabs()
        .into_iter()
        .map(|g| (g.keys, g.while_locked))
        .collect();
    assert_eq!(
        grabs,
        [
            (ids(&["Super+XF86AudioMute"]), false),
            (ids(&["Super+k"]), true)
        ]
    );
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn desktop_file_shortcuts_launch() {
    let src = sources("services");
    write(
        &src.data_home.join("kglobalaccel/org.kde.spectacle.desktop"),
        "[Desktop Entry]\nName=Spectacle\nExec=spectacle\nX-KDE-Shortcuts=Print\nActions=Region;\n\
         [Desktop Action Region]\nName=Region\nExec=spectacle -r \"--title=A b\" %U\nX-KDE-Shortcuts=Meta+Shift+Print\n",
    );
    let services = caelum_config::plasma::kde_services(&src);
    let mut r = Registry::new(src);
    let rc = Ini::parse("[services][org.kde.spectacle.desktop]\nRegion=Meta+Ctrl+Print\n");
    r.load(&rc, &Ini::default(), &services);
    let c = r.component("org.kde.spectacle.desktop").unwrap();
    assert!(c.service.is_some() && c.is_active());
    // Without an entry in Caelum's table both follow kglobalacceld (the
    // file's key, or the rc's) and are grabbed; a press runs the action's
    // command or launches.
    let grabs = r.grabs();
    assert_eq!(
        grabs.iter().map(|g| g.keys.clone()).collect::<Vec<_>>(),
        [ids(&["Super+Ctrl+Print"]), ids(&["Print"])]
    );
    for g in &grabs {
        r.key_event(g.id, P::Pressed, 1);
        r.key_event(g.id, P::Released, 2);
    }
    let launch = Action::Launch {
        desktop_id: "org.kde.spectacle.desktop".into(),
    };
    assert_eq!(
        std::mem::take(&mut r.effects),
        [
            Effect::Run(Action::Spawn {
                command: ids(&["spectacle", "-r", "--title=A b"])
            }),
            Effect::Run(launch.clone())
        ]
    );
    // With an imported entry `_launch` is Caelum's: the compositor's own
    // table has its keys, the service no longer grabs them (R4).
    r.set_table(vec![caelum_config::Shortcut {
        keys: ids(&["Super+Print"]),
        action: launch,
        kde: Some("org.kde.spectacle.desktop/_launch".into()),
    }]);
    let grabs = r.grabs();
    assert_eq!(
        grabs.iter().map(|g| g.keys.clone()).collect::<Vec<_>>(),
        [ids(&["Super+Ctrl+Print"])]
    );
    let a = r
        .find_action("org.kde.spectacle.desktop", "_launch")
        .unwrap();
    assert_eq!(r.keys(r.shortcut(&a).unwrap()), [vec![META | 0x0100_0009]]);
    // Saved as kglobalacceld saves desktop files: changed keys only.
    let (mut rc2, mut state) = (rc.clone(), Ini::default());
    r.dirty = true;
    r.save(&mut rc2, &mut state);
    assert_eq!(rc2.to_text(), rc.to_text());
    assert!(
        state
            .get(&["services", "org.kde.spectacle.desktop"], "_launch")
            .is_some()
    );
    // System Settings removes it.
    assert!(r.clean_up("org.kde.spectacle.desktop"));
    assert!(r.component("org.kde.spectacle.desktop").is_none());
    r.save(&mut rc2, &mut state);
    assert_eq!(rc2.to_text(), "");
}

#[test]
fn clean_up_keeps_present_shortcuts() {
    let (mut r, mut rc, mut state) = loaded("cleanup");
    register(&mut r, "org.kde.obs", "record", &[]);
    register(&mut r, "org.kde.obs", "stream", &[vec![META | K]]);
    r.set_inactive(&ids(&["org.kde.obs", "stream"]));
    assert!(r.clean_up("org.kde.obs"));
    let names: Vec<&str> = r.component("org.kde.obs").unwrap().contexts[0]
        .shortcuts
        .iter()
        .map(|s| s.unique.as_str())
        .collect();
    assert_eq!(names, ["record"]);
    r.save(&mut rc, &mut state);
    assert!(rc.get(&["org.kde.obs"], "stream").is_none());
    assert!(rc.get(&["org.kde.obs"], "record").is_some());
}

/// An application's shortcut that Caelum runs itself (Krusader's Meta+K, in
/// `caelum.toml` since the import) can be removed like any other. It stayed,
/// in the list and on the key. (Here an application no system has, as
/// installed ones go by their desktop file.)
#[test]
fn an_apps_shortcut_that_caelum_runs_can_be_removed() {
    const NAME: &str = "bring_main_window_to_top";
    let mut r = Registry::new(sources("removed"));
    let mut rc = Ini::parse(
        "[filer]\n_k_friendly_name=Filer\nbring_main_window_to_top=Meta+K,none,Bring to top\n",
    );
    let mut state = Ini::parse("");
    r.load(&rc, &state, &[]);
    let action = Action::ActivateApp {
        app_id: "filer".into(),
    };
    let kde = Some("filer/bring_main_window_to_top");
    r.set_table(table(&[("Super+k", action.clone(), kde)]));
    let a = r.find_action("filer", NAME).unwrap();
    assert_eq!(r.keys(r.shortcut(&a).unwrap()), [vec![META | K]]);

    assert!(r.clean_up("filer"));
    let owner = Owner {
        action: action.clone(),
        kde: kde.map(str::to_owned),
    };
    assert_eq!(
        std::mem::take(&mut r.effects),
        [Effect::SetCaelumKeys {
            owner,
            keys: vec![]
        }]
    );
    assert!(r.component("filer").is_none());
    r.save(&mut rc, &mut state);
    assert_eq!(rc.to_text(), "");
    // The file is read again, with the entry that has no keys left.
    let mut left = table(&[("", action, kde)]);
    left[0].keys.clear();
    r.set_table(left);
    assert!(r.component("filer").is_none());
    // KWin's own actions stay, whatever is removed.
    r.set_table(table(&[(
        "Alt+F4",
        Action::CloseWindow,
        Some("kwin/Window Close"),
    )]));
    r.clean_up("kwin");
    assert!(r.find_action("kwin", "Window Close").is_some());
}

#[test]
fn exec_lines() {
    assert_eq!(exec_argv("konsole"), ["konsole"]);
    assert_eq!(exec_argv("spectacle -r %U"), ["spectacle", "-r"]);
    assert_eq!(
        exec_argv("sh -c \"echo \\\"hi\\\" 100%%\""),
        ["sh", "-c", "echo \"hi\" 100%"]
    );
}

/// `KGA_RC=… KGA_STATE=… cargo test -- --ignored real_files`: loading and
/// saving a real pair of files changes neither.
#[test]
#[ignore]
fn real_files_round_trip() {
    let (Ok(rc_path), Ok(state_path)) = (std::env::var("KGA_RC"), std::env::var("KGA_STATE"))
    else {
        return;
    };
    let rc_text = std::fs::read_to_string(&rc_path).unwrap();
    let state_text = std::fs::read_to_string(&state_path).unwrap();
    let mut r = Registry::new(sources("real"));
    let (mut rc, mut state) = (Ini::parse(&rc_text), Ini::parse(&state_text));
    r.load(&rc, &state, &[]);
    r.save(&mut rc, &mut state);
    let first_difference = |a: &str, b: &str| {
        a.lines()
            .zip(b.lines())
            .find(|(x, y)| x != y)
            .map(|(x, y)| format!("{x:?} != {y:?}"))
    };
    assert_eq!(first_difference(&rc.to_text(), &rc_text), None);
    assert_eq!(rc.to_text(), rc_text);
    assert_eq!(first_difference(&state.to_text(), &state_text), None);
    assert_eq!(state.to_text(), state_text);
}

/// KRunner's keys open Caelum's launcher, and Alt+Shift+F2 searches the
/// clipboard, whether or not the table was imported with them (R4).
#[test]
fn krunner_keys_open_the_launcher() {
    let src = sources("krunner");
    write(
        &src.data_home.join("kglobalaccel/org.kde.krunner.desktop"),
        "[Desktop Entry]\nName=KRunner\nExec=krunner\nX-KDE-Shortcuts=Alt+Space,Alt+F2,Search\nActions=RunClipboard\n\
         [Desktop Action RunClipboard]\nName=Run command on clipboard contents\nExec=krunner -c\nX-KDE-Shortcuts=Alt+Shift+F2\n",
    );
    let services = caelum_config::plasma::kde_services(&src);
    let mut r = Registry::new(src);
    r.load(&Ini::default(), &Ini::default(), &services);
    let grabs = r.grabs();
    let keys: Vec<Vec<String>> = grabs.iter().map(|g| g.keys.clone()).collect();
    assert_eq!(
        keys,
        [
            ids(&["Alt+Shift+F2"]),
            // Qt's Space is also the keypad's, as KWin matches it.
            ids(&["Alt+space"]),
            ids(&["Alt+KP_Space"]),
            ids(&["Alt+F2"]),
            ids(&["XF86Search"])
        ]
    );
    for g in [&grabs[0], &grabs[1]] {
        r.key_event(g.id, P::Pressed, 1);
        r.key_event(g.id, P::Released, 2);
    }
    assert_eq!(
        r.effects,
        [
            Effect::Run(Action::SearchClipboard),
            Effect::Run(Action::ToggleLauncher)
        ]
    );
}
