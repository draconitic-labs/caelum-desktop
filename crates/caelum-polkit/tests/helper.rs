//! The helper protocol against stand-ins for polkit-agent-helper-1: a script
//! that speaks the setuid helper's stdin/stdout protocol, and a socket that
//! speaks the socket-activated one. The real helper is never run here.

use caelum_polkit::helper::{Helper, Launch, Line};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("caelum-polkit");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// Every stand-in script, written once before any test spawns one: a file
/// still open for writing while another thread forks would make `exec` fail
/// with "text file busy".
fn script(name: &str) -> PathBuf {
    static WRITTEN: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    WRITTEN.get_or_init(|| {
        for (name, body) in SCRIPTS {
            let path = scratch(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    });
    scratch(name)
}

const SCRIPTS: &[(&str, &str)] = &[
    ("helper.sh", FAKE_HELPER),
    ("dies.sh", "read cookie\nexit 3\n"),
    ("stuck.sh", "read cookie\nexec sleep 30\n"),
    ("never.sh", "exit 0\n"),
];

/// Behaves like the setuid helper with a PAM stack that wants one password.
const FAKE_HELPER: &str = r#"
read cookie
[ "$cookie" = "cookie-1" ] || { echo FAILURE; exit 1; }
printf 'PAM_TEXT_INFO Hello\\040%s\n' "$1"
printf 'PAM_PROMPT_ECHO_OFF Password: \n'
read pw
if [ "$pw" = "hunter2" ]; then echo SUCCESS; else printf 'PAM_ERROR_MSG Wrong\\npassword\n'; echo FAILURE; fi
"#;

/// Reads until the helper has produced `n` lines or finished.
fn lines(h: &mut Helper, n: usize) -> Vec<Line> {
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while out.len() < n && !h.finished() {
        assert!(Instant::now() < deadline, "helper went quiet after {out:?}");
        let got = h.read_lines().unwrap();
        if got.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        out.extend(got);
    }
    out
}

#[test]
fn spawned_helper_success() {
    let launch = Launch::Spawn(script("helper.sh"));
    let mut h = Helper::start(&launch, "alice", "cookie-1").unwrap();
    assert_eq!(
        lines(&mut h, 2),
        [
            Line::Info("Hello alice".into()),
            Line::Prompt {
                echo: false,
                text: "Password: ".into()
            }
        ]
    );
    h.answer("hunter2").unwrap();
    assert_eq!(lines(&mut h, 1), [Line::Success]);
    assert!(h.finished());
}

#[test]
fn spawned_helper_failure_and_bad_cookie() {
    let launch = Launch::Spawn(script("helper.sh"));
    let mut h = Helper::start(&launch, "alice", "cookie-1").unwrap();
    lines(&mut h, 2);
    h.answer("wrong").unwrap();
    assert_eq!(
        lines(&mut h, 2),
        [Line::Error("Wrong\npassword".into()), Line::Failure]
    );

    let mut h = Helper::start(&launch, "alice", "other-cookie").unwrap();
    assert_eq!(lines(&mut h, 1), [Line::Failure]);
}

#[test]
fn helper_that_dies_silently_is_a_failure() {
    let launch = Launch::Spawn(script("dies.sh"));
    let mut h = Helper::start(&launch, "alice", "c").unwrap();
    assert_eq!(lines(&mut h, 1), [Line::Failure]);
}

#[test]
fn dropping_a_stuck_helper_ends_it() {
    let launch = Launch::Spawn(script("stuck.sh"));
    let h = Helper::start(&launch, "alice", "c").unwrap();
    let start = Instant::now();
    drop(h);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "drop waited for the helper"
    );
}

#[test]
fn rejects_line_breaks_in_arguments() {
    let launch = Launch::Spawn(script("never.sh"));
    assert!(Helper::start(&launch, "al\nice", "c").is_err());
    assert!(Helper::start(&launch, "alice", "c\nx").is_err());
}

#[test]
fn socket_activated_helper() {
    // A long Cargo target path can exceed the Unix socket path limit
    // (SUN_LEN), so the socket lives in a short private directory.
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("helper.socket");
    let listener = UnixListener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut w = s;
        let (mut user, mut cookie, mut pw) = (String::new(), String::new(), String::new());
        r.read_line(&mut user).unwrap();
        r.read_line(&mut cookie).unwrap();
        writeln!(w, "PAM_PROMPT_ECHO_OFF Password for {}: ", user.trim()).unwrap();
        r.read_line(&mut pw).unwrap();
        let ok = cookie.trim() == "cookie-9" && pw.trim_end_matches('\n') == "s3cret";
        writeln!(w, "{}", if ok { "SUCCESS" } else { "FAILURE" }).unwrap();
    });
    let mut h = Helper::start(&Launch::Socket(path.clone()), "bob", "cookie-9").unwrap();
    assert_eq!(
        lines(&mut h, 1),
        [Line::Prompt {
            echo: false,
            text: "Password for bob: ".into()
        }]
    );
    h.answer("s3cret").unwrap();
    assert_eq!(lines(&mut h, 1), [Line::Success]);
    server.join().unwrap();
}
