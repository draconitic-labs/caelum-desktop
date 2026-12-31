//! Plasma's session names on a private bus: what calls
//! `org.kde.LogoutPrompt` or `org.kde.Shutdown` (libkworkspace's
//! `SessionManagement`, as powerdevil does) reaches the shell's prompt and
//! end of the session. One test in its own process, so no other shell
//! serves the names on the same bus.

mod support;

use caelum_config::{Action, Config};
use caelum_ipc::{Event, OutputInfo, Rect as R, Request, WindowInfo};
use caelum_shell::bus::{self, Bus};
use caelum_shell::ending::SessionFiles;
use caelum_shell::leave::Prompt;
use caelum_shell::session_bus::{PROMPT, PROMPT_PATH, SHUTDOWN, SHUTDOWN_PATH};
use caelum_shell::wm::{Choice, WmMsg};
use caelum_shell::{Msg, Shell};
use std::time::{Duration, Instant};
use wisp::Headless;

fn until(h: &mut Headless<Shell>, done: impl Fn(&Headless<Shell>) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.settle();
        if done(h) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn sent(h: &Headless<Shell>) -> Vec<Request> {
    h.app().outbox().borrow_mut().drain(..).collect()
}

#[test]
fn plasmas_session_names_reach_the_prompt_and_the_end() {
    let daemon = support::PrivateBus::start("session-names");
    bus::set_address(Bus::Session, daemon.address.clone());
    let client = support::bounded(async {
        zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
    })
    .unwrap();
    let call = |name: &str, path: &str, member: &str| {
        support::bounded(client.call_method(Some(name), path, Some(name), member, &()))
            .unwrap_or_else(|e| panic!("{name}.{member}: {e}"));
    };
    let owner = |name: &str| {
        let dbus = support::bounded(zbus::fdo::DBusProxy::new(&client)).unwrap();
        support::bounded(dbus.name_has_owner(name.try_into().unwrap())).unwrap()
    };

    let root = caelum_config::paths::cache_home()
        .join(format!("caelum-test/session-names-{}", std::process::id()));
    std::fs::create_dir_all(root.join("config")).unwrap();
    let files = SessionFiles {
        state: root.join("state/plasmasessionrestorestaterc"),
        config_dirs: vec![root.join("config")],
    };
    let mut h = Headless::without_window(
        Shell::new(Config::default(), None).with_session_files(files.clone()),
        1.0,
    );
    h.set_outputs(vec![wisp::OutputInfo {
        name: "DP-1".into(),
        width: 1920,
        height: 1080,
        ..Default::default()
    }]);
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
    let win = |id, app: &str| WindowInfo {
        id,
        app_id: app.into(),
        title: app.into(),
        ..Default::default()
    };
    h.send(Msg::Ipc(vec![
        Event::OutputsChanged { outputs: vec![out] },
        Event::WindowAdded {
            window: win(1, "org.kde.dolphin"),
        },
        Event::WindowAdded {
            window: win(2, "org.kde.konsole"),
        },
    ]));
    let end = Instant::now() + Duration::from_secs(5);
    while !(owner(PROMPT) && owner(SHUTDOWN)) {
        assert!(Instant::now() < end, "the shell never took both names");
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }

    // The greeter's four prompts.
    for (member, want) in [
        ("promptLogout", Prompt::Only(Choice::LogOut)),
        ("promptReboot", Prompt::Only(Choice::Restart)),
        ("promptShutDown", Prompt::Only(Choice::ShutDown)),
        ("promptAll", Prompt::All),
    ] {
        call(PROMPT, PROMPT_PATH, member);
        assert!(
            until(&mut h, |h| h.app().wm().logout_prompt().map(|p| p.0)
                == Some(want)),
            "{member}: {:?}",
            h.app().wm().logout_prompt()
        );
        h.send(Msg::Wm(WmMsg::LogoutCancel));
        assert_eq!(h.app().wm().logout_prompt(), None);
    }
    assert!(sent(&h).is_empty(), "a prompt alone acts on nothing");

    // saveSession saves only for a saved session, as Plasma's.
    call(SHUTDOWN, SHUTDOWN_PATH, "saveSession");
    h.settle();
    assert!(
        !files.state.exists(),
        "the default login mode saves at the end only"
    );
    std::fs::write(
        root.join("config/ksmserverrc"),
        "[General]\nloginMode=restoreSavedSession\n",
    )
    .unwrap();
    call(SHUTDOWN, SHUTDOWN_PATH, "saveSession");
    assert!(until(&mut h, |_| files.state.exists()));
    let index = caelum_shell::apps::index();
    let mut want = String::new();
    for (i, app) in ["org.kde.dolphin", "org.kde.konsole"].iter().enumerate() {
        if let Some(e) = index.for_app_id(app) {
            if !want.is_empty() {
                want.push('\n');
            }
            want.push_str(&format!("[{i}]\nappId={}\n", e.id));
        }
    }
    let saved = std::fs::read_to_string(&files.state).unwrap();
    assert_eq!(saved, want);

    // logoutAndReboot ends the session: the apps are asked to close, a
    // second request is ignored, and the saved session is left alone.
    call(SHUTDOWN, SHUTDOWN_PATH, "logoutAndReboot");
    assert!(until(&mut h, |h| h.app().wm().ending().is_some()));
    assert_eq!(
        sent(&h),
        vec![
            Request::CloseWindow { id: 1 },
            Request::CloseWindow { id: 2 }
        ]
    );
    call(SHUTDOWN, SHUTDOWN_PATH, "logout");
    call(PROMPT, PROMPT_PATH, "promptAll");
    h.settle();
    assert_eq!(h.app().wm().ending().unwrap().choice, Choice::Restart);
    assert_eq!(h.app().wm().logout_prompt(), None);
    h.send(Msg::Ipc(vec![
        Event::WindowRemoved { id: 1 },
        Event::WindowRemoved { id: 2 },
    ]));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::Reboot
        }]
    );
    assert_eq!(std::fs::read_to_string(&files.state).unwrap(), saved);

    // No windows: logoutAndShutdown and logout act at once.
    call(SHUTDOWN, SHUTDOWN_PATH, "logoutAndShutdown");
    assert!(until(&mut h, |h| !h.app().outbox().borrow().is_empty()));
    assert_eq!(
        sent(&h),
        vec![Request::RunAction {
            action: Action::PowerOff
        }]
    );
    call(SHUTDOWN, SHUTDOWN_PATH, "logout");
    assert!(until(&mut h, |h| !h.app().outbox().borrow().is_empty()));
    assert_eq!(sent(&h), vec![Request::Quit]);

    std::fs::remove_dir_all(&root).unwrap();
}
