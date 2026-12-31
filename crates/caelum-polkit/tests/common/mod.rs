//! A mock polkitd for the tests: a thread that owns
//! `org.freedesktop.PolicyKit1` on a private bus, and a stand-in helper.
#![allow(dead_code)] // Each test binary uses part of it.

use caelum_polkit::agent::{AGENT_IFACE, AGENT_PATH, AUTHORITY};
use caelum_polkit::helper::Launch;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use wisp::dbus::{Connection, Kind, Message, Value};

/// A directory of this test binary's own (so no binary rewrites a script
/// another one is running).
pub fn scratch() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("caelum-polkit-{}", env!("CARGO_CRATE_NAME")));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stand-in helper: says hello to the user it was started for, wants
/// "hunter2", accepts any cookie starting with "cookie-".
pub fn helper() -> Launch {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let path = PATH.get_or_init(|| {
        let p = scratch().join("helper.sh");
        std::fs::write(
            &p,
            r#"#!/bin/sh
read cookie
case "$cookie" in cookie-*) ;; *) echo FAILURE; exit 1;; esac
printf 'PAM_TEXT_INFO Hello\040%s\n' "$1"
printf 'PAM_PROMPT_ECHO_OFF Password: \n'
read pw
if [ "$pw" = "hunter2" ]; then echo SUCCESS; else printf 'PAM_ERROR_MSG Wrong\n'; echo FAILURE; fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    });
    Launch::Spawn(path.clone())
}

pub enum Cmd {
    Begin { cookie: String, uids: Vec<u32> },
    Cancel { cookie: String },
    Quit,
}

/// What the mock polkitd saw.
#[derive(Debug, PartialEq)]
pub enum Seen {
    Registered {
        session: String,
        locale: String,
        path: String,
    },
    /// The agent's answer to BeginAuthentication: `None` for success, else the error name.
    Answered {
        cookie: String,
        error: Option<String>,
    },
}

/// A thread owning `org.freedesktop.PolicyKit1` on the private bus.
pub fn mock_authority(
    address: String,
) -> (Sender<Cmd>, Receiver<Seen>, std::thread::JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let (seen_tx, seen_rx) = channel::<Seen>();
    let (ready_tx, ready_rx) = channel::<()>();
    let t = std::thread::spawn(move || {
        let mut conn = Connection::open(&address).unwrap();
        let r = conn
            .call(
                Message::call(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "RequestName",
                    vec![Value::str(AUTHORITY), Value::U32(4)],
                ),
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            r.body.first().and_then(Value::as_u32),
            Some(1),
            "became the primary owner"
        );
        ready_tx.send(()).unwrap();
        let mut agent_name = String::new();
        let mut pending: Vec<(u32, String)> = Vec::new();
        loop {
            match cmd_rx.try_recv() {
                Ok(Cmd::Quit) => return,
                Ok(Cmd::Begin { cookie, uids }) => {
                    let ids = uids
                        .into_iter()
                        .map(|u| {
                            Value::Struct(vec![
                                Value::str("unix-user"),
                                Value::dict_sv(vec![("uid", Value::U32(u))]),
                            ])
                        })
                        .collect();
                    let details = Value::Dict(
                        "s".into(),
                        "s".into(),
                        vec![(Value::str("program"), Value::str("/usr/bin/true"))],
                    );
                    let m = Message::call(
                        &agent_name,
                        AGENT_PATH,
                        AGENT_IFACE,
                        "BeginAuthentication",
                        vec![
                            Value::str("org.freedesktop.policykit.exec"),
                            Value::str(
                                "Authentication is needed to run `/usr/bin/true' as the super user",
                            ),
                            Value::str("audio-x-generic"),
                            details,
                            Value::str(cookie.clone()),
                            Value::Array("(sa{sv})".into(), ids),
                        ],
                    );
                    let serial = conn.send(&m).unwrap();
                    pending.push((serial, cookie));
                }
                Ok(Cmd::Cancel { cookie }) => {
                    conn.send(&Message::call(
                        &agent_name,
                        AGENT_PATH,
                        AGENT_IFACE,
                        "CancelAuthentication",
                        vec![Value::str(cookie)],
                    ))
                    .unwrap();
                }
                Err(_) => {}
            }
            let Some(m) = conn.recv(Duration::from_millis(5)).unwrap() else {
                continue;
            };
            match m.kind {
                Kind::Call if m.member.as_deref() == Some("RegisterAuthenticationAgent") => {
                    agent_name = m.sender.clone().unwrap();
                    let subject = &m.body[0];
                    assert_eq!(subject.items()[0].as_str(), Some("unix-session"));
                    seen_tx
                        .send(Seen::Registered {
                            session: subject.items()[1]
                                .get("session-id")
                                .and_then(Value::as_str)
                                .unwrap()
                                .to_owned(),
                            locale: m.body[1].as_str().unwrap().to_owned(),
                            path: m.body[2].as_str().unwrap().to_owned(),
                        })
                        .unwrap();
                    conn.send(&Message::reply_to(&m, vec![])).unwrap();
                }
                Kind::Call => {
                    conn.send(&Message::error(
                        &m,
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "mock",
                    ))
                    .unwrap();
                }
                Kind::Return | Kind::Error => {
                    if let Some(i) = pending.iter().position(|(s, _)| Some(*s) == m.reply_serial) {
                        let (_, cookie) = pending.remove(i);
                        seen_tx
                            .send(Seen::Answered {
                                cookie,
                                error: m.error_name.clone(),
                            })
                            .unwrap();
                    }
                }
                _ => {}
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    (cmd_tx, seen_rx, t)
}
