//! The session's environment: what every process of the session sees.
//!
//! Computed once, from the environment the login manager passed (already
//! run through the user's login shell) and the config. Pure apart from
//! [`Facts::probe`], so the whole decision is testable.

use caelum_config::kconfig::KConfig;
use caelum_config::{Session, Theme};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The session's variables, in name order.
pub type Env = BTreeMap<String, String>;

/// What the environment depends on besides the config.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub uid: u32,
    pub config_home: PathBuf,
    pub runtime_dir: PathBuf,
    /// `/etc/xdg/menus/plasma-applications.menu` exists: KService (Dolphin's
    /// "Open with", KRunner) needs `XDG_MENU_PREFIX=plasma-` to find it.
    pub plasma_menu: bool,
    /// `$XDG_CONFIG_HOME/kdedefaults` exists (the global theme's defaults,
    /// which Plasma puts first in `XDG_CONFIG_DIRS`).
    pub kdedefaults: bool,
    /// `$XDG_RUNTIME_DIR/ssh-agent.socket` exists, or will: its user unit is
    /// installed and `caelum-session.target` wants `ssh-agent.service`, as
    /// Fedora's `plasma-core.target.d/ssh-agent.conf` does for Plasma.
    pub ssh_agent_socket: bool,
    /// `/usr/bin/ksshaskpass` exists.
    pub ksshaskpass: bool,
    /// `plasma-localerc`: `LANG` and `LC_*` from `[Formats]`, `LANGUAGE`
    /// from `[Translations]`, as System Settings' Region & Language wrote
    /// them (`startplasma`'s `runStartupConfig` exports them).
    pub plasma_locale: Vec<(String, String)>,
}

impl Facts {
    pub fn probe() -> Facts {
        let config_home = caelum_config::paths::config_home();
        let runtime_dir = caelum_config::paths::runtime_dir();
        Facts {
            uid: rustix::process::getuid().as_raw(),
            plasma_menu: Path::new("/etc/xdg/menus/plasma-applications.menu").exists(),
            kdedefaults: config_home.join("kdedefaults").is_dir(),
            ssh_agent_socket: runtime_dir.join("ssh-agent.socket").exists()
                || [
                    config_home.join("systemd/user"),
                    PathBuf::from("/etc/systemd/user"),
                    PathBuf::from("/usr/lib/systemd/user"),
                ]
                .iter()
                .any(|d| d.join("ssh-agent.socket").exists()),
            ksshaskpass: Path::new("/usr/bin/ksshaskpass").exists(),
            plasma_locale: plasma_locale(&KConfig::open(&config_home.join("plasma-localerc"))),
            config_home,
            runtime_dir,
        }
    }
}

/// The locale variables `startplasma` exports from `plasma-localerc`.
const LOCALE_KEYS: [&str; 14] = [
    "LANG",
    "LC_ADDRESS",
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_IDENTIFICATION",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_NUMERIC",
    "LC_PAPER",
    "LC_TELEPHONE",
    "LC_TIME",
    "LC_ALL",
];

/// The non-empty locale settings of `plasma-localerc`.
pub fn plasma_locale(rc: &KConfig) -> Vec<(String, String)> {
    let formats = LOCALE_KEYS.iter().map(|k| (["Formats"], *k));
    let language = std::iter::once((["Translations"], "LANGUAGE"));
    formats
        .chain(language)
        .filter_map(|(g, k)| {
            let v = rc.get(&g, k)?.trim();
            (!v.is_empty()).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// Variables that name a display or a socket of the parent: a session gets
/// its own once the compositor has announced them.
const PARENT_DISPLAY: [&str; 3] = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"];

/// Variables that describe one process, not the session; never imported
/// into the user manager or the D-Bus activation environment.
const PER_PROCESS: [&str; 16] = [
    "_",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "TERM",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "MANAGERPID",
    "MANAGERPIDFDID",
    "NOTIFY_SOCKET",
    "LISTEN_PID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    "SYSTEMD_EXEC_PID",
    "MEMORY_PRESSURE_WATCH",
    "MEMORY_PRESSURE_WRITE",
];

/// The session's environment from the inherited one.
pub fn build(
    base: impl IntoIterator<Item = (String, String)>,
    session: &Session,
    theme: &Theme,
    facts: &Facts,
) -> Env {
    let mut env: Env = base
        .into_iter()
        .filter(|(k, _)| !PARENT_DISPLAY.contains(&k.as_str()))
        .collect();
    let mut set = |k: &str, v: String| {
        env.insert(k.to_owned(), v);
    };

    set("XDG_CURRENT_DESKTOP", session.desktop_names.join(":"));
    set("XDG_SESSION_TYPE", "wayland".into());
    set("XDG_SESSION_DESKTOP", "caelum".into());

    // Toolkits: native Wayland with an X11 fallback where the toolkit takes one.
    set("QT_QPA_PLATFORM", "wayland;xcb".into());
    set("QT_WAYLAND_RECONNECT", "1".into());
    set("ELECTRON_OZONE_PLATFORM_HINT", "auto".into());
    set("MOZ_ENABLE_WAYLAND", "1".into());
    set("_JAVA_AWT_WM_NONREPARENTING", "1".into());

    if !theme.cursor_theme.is_empty() {
        set("XCURSOR_THEME", theme.cursor_theme.clone());
    }
    if theme.cursor_size > 0 {
        set("XCURSOR_SIZE", theme.cursor_size.to_string());
    }

    if session.desktop_names.iter().any(|n| n == "KDE") {
        set("KDE_FULL_SESSION", "true".into());
        set("KDE_SESSION_VERSION", "6".into());
        set("KDE_SESSION_UID", facts.uid.to_string());
        set("KDE_APPLICATIONS_AS_SCOPE", "1".into());
        if facts.plasma_menu {
            set("XDG_MENU_PREFIX", "plasma-".into());
        }
        // After Plasma's own variables, as `runStartupConfig` comes after
        // `setupPlasmaEnvironment`.
        for (k, v) in &facts.plasma_locale {
            env.insert(k.clone(), v.clone());
        }
        if facts.ksshaskpass && !env_has(&env, "SSH_ASKPASS") {
            env.insert("SSH_ASKPASS".into(), "/usr/bin/ksshaskpass".into());
        }
        if facts.kdedefaults {
            let kd = facts
                .config_home
                .join("kdedefaults")
                .to_string_lossy()
                .into_owned();
            let dirs = env
                .get("XDG_CONFIG_DIRS")
                .map(String::as_str)
                .unwrap_or("/etc/xdg");
            if !dirs.split(':').any(|d| d == kd) {
                let joined = format!("{kd}:{dirs}");
                env.insert("XDG_CONFIG_DIRS".into(), joined);
            }
        }
    }
    if facts.ssh_agent_socket && !env_has(&env, "SSH_AUTH_SOCK") {
        let sock = facts
            .runtime_dir
            .join("ssh-agent.socket")
            .to_string_lossy()
            .into_owned();
        env.insert("SSH_AUTH_SOCK".into(), sock);
    }

    // The user's own variables win over everything above.
    for (k, v) in &session.environment {
        env.insert(k.clone(), v.clone());
    }
    env
}

fn env_has(env: &Env, k: &str) -> bool {
    env.get(k).is_some_and(|v| !v.is_empty())
}

/// A name systemd and the bus accept: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn valid_name(k: &str) -> bool {
    let mut b = k.bytes();
    matches!(b.next(), Some(c) if c == b'_' || c.is_ascii_alphabetic())
        && b.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

/// A value systemd accepts and every consumer can read back: no control
/// characters other than tab. (One invalid assignment fails the whole
/// `SetEnvironment` call, so the filter must be conservative.)
pub fn valid_value(v: &str) -> bool {
    v.len() < 32 * 1024 && !v.chars().any(|c| c.is_control() && c != '\t')
}

/// The assignments to import into the user manager and the activation
/// environment: the session's variables without per-process ones.
pub fn importable(env: &Env) -> Vec<(&str, &str)> {
    env.iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .filter(|(k, v)| !PER_PROCESS.contains(k) && valid_name(k) && valid_value(v))
        .collect()
}

/// How long Plasma's environment scripts may take before the login goes on
/// without them (`startplasma` waits for ever).
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Plasma's environment scripts, in the order `startplasma`'s
/// `runEnvironmentScripts` sources them: `plasma-workspace/env/*.sh` in each
/// config directory, the lowest priority first (the last of
/// `$XDG_CONFIG_DIRS`, default `/etc/xdg`), `$XDG_CONFIG_HOME` last so the
/// user's scripts win; by name within a directory.
pub fn plasma_env_scripts(config_home: &Path, config_dirs: Option<&str>) -> Vec<PathBuf> {
    let sys = config_dirs.filter(|d| !d.is_empty()).unwrap_or("/etc/xdg");
    let dirs = std::iter::once(config_home.to_owned())
        .chain(sys.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    let dirs: Vec<PathBuf> = dirs.collect();
    let mut out = Vec::new();
    for dir in dirs.iter().rev() {
        let Ok(rd) = std::fs::read_dir(dir.join("plasma-workspace/env")) else {
            continue;
        };
        let mut scripts: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "sh") && p.is_file())
            .filter(|p| std::fs::File::open(p).is_ok())
            .collect();
        scripts.sort();
        out.extend(scripts);
    }
    out
}

/// Sources `scripts` in one `/bin/sh` over `base` as `plasma-sourceenv.sh`
/// does (each `. "$f" >/dev/null`, then `env -0`) and returns the variables
/// it ends with, without the shell's own (`_`, `SHELL`, `SHLVL`). Killed with
/// its process group after `timeout`.
pub fn source_scripts(
    base: &[(String, String)],
    scripts: &[PathBuf],
    timeout: Duration,
) -> Result<Vec<(String, String)>, String> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("for f do . \"$f\" >/dev/null; done; exec env -0")
        .arg("sh")
        .args(scripts)
        .env_clear()
        .envs(base.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run /bin/sh: {e}"))?;
    let pid = child.id();
    let mut out = child.stdout.take().ok_or("no pipe")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx.send(out.read_to_end(&mut buf).map(|_| buf));
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) | Err(_) => {
                // SAFETY: kill(2) on our own child's process group.
                unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                return Err(format!("still running after {timeout:?}; stopped"));
            }
        }
    };
    // The scripts' output went to /dev/null, so only `env` holds the pipe.
    let buf = match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => return Err(format!("reading the result: {e}")),
        Err(_) => return Err("a script's process kept the result pipe open".into()),
    };
    if buf.is_empty() {
        return Err(format!("no environment came back ({status})"));
    }
    Ok(buf
        .split(|b| *b == 0)
        .filter_map(|v| {
            let v = std::str::from_utf8(v).ok()?;
            let (k, v) = v.split_once('=')?;
            let shell = k.is_empty() || k == "_" || k == "SHELL" || k.starts_with("SHLVL");
            (!shell).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect())
}

/// `base` with `vars` on top: a script sets, never unsets.
pub fn overlay(base: Vec<(String, String)>, vars: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut m: BTreeMap<String, String> = base.into_iter().collect();
    m.extend(vars);
    m.into_iter().collect()
}

/// The inherited environment as UTF-8 pairs; a variable that is not UTF-8
/// cannot be imported over D-Bus and is left to the processes that inherit it.
pub fn inherited() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            uid: 1000,
            config_home: "/home/u/.config".into(),
            runtime_dir: "/run/user/1000".into(),
            plasma_menu: true,
            kdedefaults: true,
            ssh_agent_socket: true,
            ksshaskpass: true,
            plasma_locale: Vec::new(),
        }
    }

    fn base() -> Vec<(String, String)> {
        [
            ("PATH", "/usr/bin"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":0"),
            ("XDG_CONFIG_DIRS", "/etc/xdg"),
            ("PWD", "/home/u"),
            ("XDG_CURRENT_DESKTOP", "KDE"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec()
    }

    #[test]
    fn plasma_look_and_wayland_hints() {
        let env = build(base(), &Session::default(), &Theme::default(), &facts());
        assert_eq!(env["XDG_CURRENT_DESKTOP"], "Caelum:KDE");
        assert_eq!(env["XDG_SESSION_TYPE"], "wayland");
        assert_eq!(env["XDG_SESSION_DESKTOP"], "caelum");
        assert_eq!(env["KDE_FULL_SESSION"], "true");
        assert_eq!(env["KDE_SESSION_UID"], "1000");
        assert_eq!(env["XDG_MENU_PREFIX"], "plasma-");
        assert_eq!(
            env["XDG_CONFIG_DIRS"],
            "/home/u/.config/kdedefaults:/etc/xdg"
        );
        assert_eq!(env["QT_QPA_PLATFORM"], "wayland;xcb");
        assert_eq!(env["XCURSOR_THEME"], "breeze_cursors");
        assert_eq!(env["XCURSOR_SIZE"], "24");
        assert_eq!(env["SSH_AUTH_SOCK"], "/run/user/1000/ssh-agent.socket");
        // The parent's displays are not the session's.
        assert!(!env.contains_key("WAYLAND_DISPLAY") && !env.contains_key("DISPLAY"));
    }

    #[test]
    fn without_kde_no_kde_variables() {
        let s = Session {
            desktop_names: vec!["Caelum".into()],
            ..Session::default()
        };
        let env = build(base(), &s, &Theme::default(), &facts());
        assert_eq!(env["XDG_CURRENT_DESKTOP"], "Caelum");
        assert!(!env.contains_key("KDE_FULL_SESSION") && !env.contains_key("XDG_MENU_PREFIX"));
        assert_eq!(env["XDG_CONFIG_DIRS"], "/etc/xdg");
    }

    #[test]
    fn user_variables_win_and_kdedefaults_not_doubled() {
        let mut s = Session::default();
        s.environment.insert("QT_QPA_PLATFORM".into(), "xcb".into());
        let mut b = base();
        b.push(("SSH_AUTH_SOCK".into(), "/custom".into()));
        b.retain(|(k, _)| k != "XDG_CONFIG_DIRS");
        b.push((
            "XDG_CONFIG_DIRS".into(),
            "/home/u/.config/kdedefaults:/etc/xdg".into(),
        ));
        let env = build(b, &s, &Theme::default(), &facts());
        assert_eq!(env["QT_QPA_PLATFORM"], "xcb");
        assert_eq!(env["SSH_AUTH_SOCK"], "/custom");
        assert_eq!(
            env["XDG_CONFIG_DIRS"],
            "/home/u/.config/kdedefaults:/etc/xdg"
        );
    }

    /// The session file the login screen offers (`data/caelum.desktop`,
    /// read with KConfig as Plasma Login Manager 6.8.4 reads it), and the
    /// environment that login manager starts caelum-session with.
    /// `Display::startAuth` passes `DesktopNames` unsplit, `Caelum;KDE;`,
    /// as both `XDG_CURRENT_DESKTOP` and `XDG_SESSION_DESKTOP`; PAM adds
    /// the logind session's variables. The session's own desktop values
    /// must replace the raw list before anything is imported, and they
    /// must satisfy every Caelum unit's `ConditionEnvironment`.
    #[test]
    fn from_the_login_screen() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let text = std::fs::read_to_string(data.join("caelum.desktop")).unwrap();
        let entry = KConfig::parse(&text);
        let get = |k: &str| entry.get(&["Desktop Entry"], k);
        // `/etc/plasmalogin/wayland-session` runs Exec as `exec $@`.
        let exec = get("Exec")
            .unwrap()
            .replace("@BINDIR@", "/home/u/.local/bin");
        assert_eq!(exec, "/home/u/.local/bin/caelum-session");
        assert_eq!(
            get("TryExec"),
            None,
            "greeters that run as their own user cannot look into the home"
        );
        let raw = get("DesktopNames").unwrap();
        let names: Vec<&str> = raw.split(';').filter(|n| !n.is_empty()).collect();
        assert_eq!(names, Session::default().desktop_names, "the same list");

        let mut inherited = base();
        inherited.retain(|(k, _)| k != "XDG_CURRENT_DESKTOP");
        for (k, v) in [
            ("XDG_CURRENT_DESKTOP", raw),
            ("XDG_SESSION_DESKTOP", raw),
            (
                "DESKTOP_SESSION",
                "/usr/share/wayland-sessions/caelum.desktop",
            ),
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_SESSION_CLASS", "user"),
            ("XDG_SEAT", "seat0"),
            ("XDG_VTNR", "3"),
            ("XDG_SESSION_ID", "5"),
            ("PAM_KWALLET5_LOGIN", "/run/user/1000/kwallet5.socket"),
        ] {
            inherited.push((k.to_owned(), v.to_owned()));
        }
        let env = build(inherited, &Session::default(), &Theme::default(), &facts());
        let imported: BTreeMap<&str, &str> = importable(&env).into_iter().collect();
        assert_eq!(imported["XDG_CURRENT_DESKTOP"], "Caelum:KDE");
        assert_eq!(imported["XDG_SESSION_DESKTOP"], "caelum");
        // The logind session's variables reach the units, as Plasma's
        // `dbus-update-activation-environment --systemd --all` passes them.
        for k in [
            "XDG_SESSION_ID",
            "XDG_SEAT",
            "XDG_VTNR",
            "PAM_KWALLET5_LOGIN",
        ] {
            assert!(imported.contains_key(k), "{k}");
        }
        let mut conditions = 0;
        for e in std::fs::read_dir(data.join("systemd")).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for cond in text
                .lines()
                .filter_map(|l| l.strip_prefix("ConditionEnvironment="))
            {
                // `NAME=value`, or `NAME` alone: set at all.
                match cond.split_once('=') {
                    Some((k, v)) => assert_eq!(imported.get(k), Some(&v), "{:?}", e.file_name()),
                    None => assert!(imported.contains_key(cond), "{cond}: {:?}", e.file_name()),
                }
                conditions += 1;
            }
        }
        assert!(conditions > 0);
    }

    #[test]
    fn import_filter() {
        let mut env = build(base(), &Session::default(), &Theme::default(), &facts());
        env.insert("BAD-NAME".into(), "x".into());
        env.insert("CTRL".into(), "a\u{1b}[0m".into());
        env.insert("TABS".into(), "a\tb".into());
        let names: Vec<&str> = importable(&env).iter().map(|(k, _)| *k).collect();
        assert!(names.contains(&"PATH") && names.contains(&"TABS"));
        assert!(
            !names.contains(&"PWD") && !names.contains(&"BAD-NAME") && !names.contains(&"CTRL")
        );
        assert!(valid_name("_JAVA_AWT_WM_NONREPARENTING") && !valid_name("1X") && !valid_name(""));
    }

    /// `plasma-localerc` as `runStartupConfig` exports it: after Plasma's
    /// variables, under the user's own; only in a KDE session.
    #[test]
    fn plasma_locale_settings() {
        let rc = KConfig::parse(
            "[Formats]\nLANG=en_US.UTF-8\nLC_TIME=en_GB.UTF-8\nLC_PAPER=\n\n[Translations]\nLANGUAGE=en_GB:en_US\n",
        );
        let locale = plasma_locale(&rc);
        assert_eq!(
            locale,
            [
                ("LANG".to_owned(), "en_US.UTF-8".to_owned()),
                ("LC_TIME".to_owned(), "en_GB.UTF-8".to_owned()),
                ("LANGUAGE".to_owned(), "en_GB:en_US".to_owned()),
            ]
        );
        let f = Facts {
            plasma_locale: locale,
            ..facts()
        };
        let mut s = Session::default();
        s.environment.insert("LC_TIME".into(), "C".into());
        let mut b = base();
        b.push(("LANG".into(), "C.UTF-8".into()));
        let env = build(b.clone(), &s, &Theme::default(), &f);
        assert_eq!(env["LANG"], "en_US.UTF-8");
        assert_eq!(
            env["LC_TIME"], "C",
            "the user's [session.environment] wins"
        );
        assert_eq!(env["LANGUAGE"], "en_GB:en_US");
        let bare = Session {
            desktop_names: vec!["Caelum".into()],
            ..Session::default()
        };
        assert_eq!(build(b, &bare, &Theme::default(), &f)["LANG"], "C.UTF-8");
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let p = caelum_config::paths::cache_home()
                .join(format!("caelum-test/env-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }
        fn script(&self, dir: &str, name: &str, body: &str) {
            let d = self.0.join(dir).join("plasma-workspace/env");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(name), body).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// Plasma's order and merge: the last system directory first, the
    /// user's scripts last; a script's output to stdout is dropped; every
    /// variable the shell ends with is set, its own excepted; nothing is
    /// unset. Then `build` keeps Fedora's profile directory behind
    /// `kdedefaults` (`profile_kept`) and Caelum's desktop names over a
    /// script's (`caelum_over_scripts`).
    #[test]
    fn plasma_env_scripts_as_startplasma() {
        let t = Scratch::new("order");
        t.script("sys2", "a.sh", "ORDER=\"${ORDER}2\"; export ORDER\n");
        t.script(
            "sys1",
            "env.sh",
            "if [ -z \"${XDG_CONFIG_DIRS}\" ]; then XDG_CONFIG_DIRS=/etc/xdg:/usr/share/kde-settings/kde-profile/default/xdg; export XDG_CONFIG_DIRS; fi\necho noise\nexport GDK_CORE_DEVICE_EVENTS=1\nexport XDG_CURRENT_DESKTOP=KDE\n",
        );
        t.script("sys1", "b.sh", "export ORDER=\"${ORDER}1\"; unset KEEP\n");
        t.script("sys1", "notes.txt", "export NOT_A_SCRIPT=1\n");
        t.script("home", "mine.sh", "export ORDER=\"${ORDER}h\"\n");
        let dirs = format!(
            "{}:{}",
            t.0.join("sys1").display(),
            t.0.join("sys2").display()
        );
        let scripts = plasma_env_scripts(&t.0.join("home"), Some(&dirs));
        let names: Vec<String> = scripts
            .iter()
            .map(|p| p.strip_prefix(&t.0).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "sys2/plasma-workspace/env/a.sh",
                "sys1/plasma-workspace/env/b.sh",
                "sys1/plasma-workspace/env/env.sh",
                "home/plasma-workspace/env/mine.sh",
            ]
        );
        let login = pairs(&[
            ("PATH", "/usr/bin:/bin"),
            ("KEEP", "yes"),
            ("SHELL", "/bin/bash"),
            ("XDG_CURRENT_DESKTOP", "Caelum:KDE"),
        ]);
        let vars = source_scripts(&login, &scripts, SCRIPT_TIMEOUT).unwrap();
        let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("ORDER"), Some("21h"));
        assert_eq!(get("GDK_CORE_DEVICE_EVENTS"), Some("1"));
        assert_eq!(get("KEEP"), None, "unset by b.sh");
        assert_eq!(get("SHELL"), None);
        assert_eq!(get("NOT_A_SCRIPT"), None);
        assert!(vars.iter().all(|(_, v)| !v.contains("noise")));
        let merged = overlay(login, vars);
        let env = build(merged, &Session::default(), &Theme::default(), &facts());
        assert_eq!(env["KEEP"], "yes", "a script never unsets");
        assert_eq!(env["SHELL"], "/bin/bash");
        assert_eq!(env["GDK_CORE_DEVICE_EVENTS"], "1");
        assert_eq!(env["XDG_CURRENT_DESKTOP"], "Caelum:KDE");
        assert_eq!(
            env["XDG_CONFIG_DIRS"],
            "/home/u/.config/kdedefaults:/etc/xdg:/usr/share/kde-settings/kde-profile/default/xdg"
        );
    }

    /// A script that hangs is killed with everything it started, within
    /// the limit; a script that leaves a program running in the background
    /// doesn't hold the login up.
    #[test]
    fn plasma_env_scripts_never_hang_the_login() {
        let t = Scratch::new("hang");
        let pidfile = t.0.join("pids");
        t.script(
            "a",
            "hang.sh",
            &format!(
                "sleep 30 & echo $! >> {0}; echo $$ >> {0}; wait\n",
                pidfile.display()
            ),
        );
        let scripts = plasma_env_scripts(&t.0.join("none"), Some(&t.0.join("a").to_string_lossy()));
        let base = pairs(&[("PATH", "/usr/bin:/bin")]);
        let start = Instant::now();
        let err = source_scripts(&base, &scripts, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("stopped"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3));
        let pids = std::fs::read_to_string(&pidfile).unwrap();
        // Killed processes are reaped by init shortly after.
        let gone = |pid: &str| {
            !Path::new(&format!("/proc/{pid}")).exists()
                || std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .is_ok_and(|s| s.contains(") Z "))
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pids.split_whitespace().all(gone) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pids.split_whitespace().all(gone), "left running: {pids}");

        let t = Scratch::new("bg");
        let pidfile = t.0.join("pid");
        t.script(
            "a",
            "daemon.sh",
            &format!(
                "sleep 30 & echo $! > {}\nexport STARTED=1\n",
                pidfile.display()
            ),
        );
        let scripts = plasma_env_scripts(&t.0.join("none"), Some(&t.0.join("a").to_string_lossy()));
        let start = Instant::now();
        let vars = source_scripts(&base, &scripts, SCRIPT_TIMEOUT).unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(vars.contains(&("STARTED".to_owned(), "1".to_owned())));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: kill(2) on the test's own background sleep.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}
