//! The systemd user units a session pulls in, and the programs they run.
//!
//! An autostart entry with `X-systemd-skip=true` says that a systemd unit
//! does its job; systemd's xdg-autostart generator, Plasma's path, then
//! skips it. Caelum decides those entries in-process, so it needs to know
//! which units run which programs: in Caelum's session (they run the job
//! already) and in Plasma's (the job runs there, so Caelum runs it too when
//! its own session doesn't). Read from the unit files, so the dry run can
//! show it too.

use crate::autostart::find_exec;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// What pulls in Caelum's session, besides the user manager's own default.
pub const CAELUM_ROOTS: [&str; 4] = [
    crate::session::TARGET,
    "graphical-session-pre.target",
    "graphical-session.target",
    "default.target",
];

/// What pulls in Plasma's Wayland session (`startplasma` starts
/// `plasma-workspace-wayland.target`).
pub const PLASMA_ROOTS: [&str; 4] = [
    "plasma-workspace-wayland.target",
    "graphical-session-pre.target",
    "graphical-session.target",
    "default.target",
];

/// The directories systemd searches for user units, highest precedence
/// first (systemd.unit(5), "User Unit Search Path"), without the control,
/// transient and generator directories: Caelum's session never starts
/// `xdg-desktop-autostart.target`, the one target generated units serve.
pub fn search_path(config_home: &Path, data_home: &Path, runtime_dir: &Path) -> Vec<PathBuf> {
    vec![
        config_home.join("systemd/user"),
        PathBuf::from("/etc/xdg/systemd/user"),
        PathBuf::from("/etc/systemd/user"),
        runtime_dir.join("systemd/user"),
        PathBuf::from("/run/systemd/user"),
        data_home.join("systemd/user"),
        PathBuf::from("/usr/local/share/systemd/user"),
        PathBuf::from("/usr/share/systemd/user"),
        PathBuf::from("/usr/local/lib/systemd/user"),
        PathBuf::from("/usr/lib/systemd/user"),
    ]
}

/// Programs run by the units each session pulls in, keyed by the
/// program's canonical path, with the unit that runs it.
#[derive(Clone, Debug, Default)]
pub struct Jobs {
    pub caelum: HashMap<PathBuf, String>,
    pub plasma: HashMap<PathBuf, String>,
}

impl Jobs {
    pub fn scan(dirs: &[PathBuf]) -> Jobs {
        Jobs {
            caelum: programs(dirs, &CAELUM_ROOTS),
            plasma: programs(dirs, &PLASMA_ROOTS),
        }
    }
}

/// The programs (`ExecStart`, drop-ins applied) of every service unit
/// `roots` pull in through `Wants=`, `Requires=`, `BindsTo=` and the
/// `.wants/` and `.requires/` directories. Masked units, and what only they
/// would pull in, don't count.
pub fn programs(dirs: &[PathBuf], roots: &[&str]) -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();
    let mut seen = HashSet::new();
    let mut queue: VecDeque<String> = roots.iter().map(|r| (*r).to_owned()).collect();
    while let Some(name) = queue.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(unit) = load(dirs, &name) else {
            continue;
        };
        if let Some(prog) = unit.program {
            out.entry(prog).or_insert_with(|| name.clone());
        }
        queue.extend(unit.deps);
    }
    out
}

struct Unit {
    deps: Vec<String>,
    program: Option<PathBuf>,
}

/// The unit's file: the first directory that has it decides, and a file
/// there that is empty or links to `/dev/null` masks it. An instance falls
/// back to its template.
fn unit_file(dirs: &[PathBuf], name: &str) -> Option<Result<PathBuf, ()>> {
    let template = name.split_once('@').and_then(|(pre, rest)| {
        let (inst, suffix) = rest.rsplit_once('.')?;
        (!inst.is_empty()).then(|| format!("{pre}@.{suffix}"))
    });
    for candidate in std::iter::once(name.to_owned()).chain(template) {
        for d in dirs {
            let p = d.join(&candidate);
            if std::fs::symlink_metadata(&p).is_err() {
                continue;
            }
            let masked = std::fs::canonicalize(&p).is_ok_and(|c| c == Path::new("/dev/null"))
                || std::fs::metadata(&p).is_ok_and(|m| m.len() == 0);
            return Some(if masked { Err(()) } else { Ok(p) });
        }
    }
    None
}

fn load(dirs: &[PathBuf], name: &str) -> Option<Unit> {
    let file = unit_file(dirs, name)?.ok()?;
    let base = file.file_name()?.to_str()?.to_owned();
    // Drop-ins: `<unit>.d/*.conf` from every directory, a file in a higher
    // directory replacing one of the same name, applied in name order.
    let mut dropins: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut names = vec![format!("{base}.d")];
    if base != name {
        names.push(format!("{name}.d"));
    }
    for d in dirs.iter().rev() {
        for dir_name in &names {
            let Ok(rd) = std::fs::read_dir(d.join(dir_name)) else {
                continue;
            };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.ends_with(".conf") {
                    dropins.insert(n, e.path());
                }
            }
        }
    }
    let mut deps = Vec::new();
    let mut exec: Vec<String> = Vec::new();
    for path in std::iter::once(&file).chain(dropins.values()) {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        read_unit(&text, &mut deps, &mut exec);
    }
    for d in dirs {
        for kind in ["wants", "requires"] {
            let Ok(rd) = std::fs::read_dir(d.join(format!("{name}.{kind}"))) else {
                continue;
            };
            deps.extend(
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned()),
            );
        }
    }
    let program = name
        .ends_with(".service")
        .then(|| exec.first().and_then(|line| program_of(line)))
        .flatten();
    Some(Unit { deps, program })
}

/// Collects dependencies and `ExecStart` lines (an empty one resets the
/// list, as in a drop-in that replaces the command).
fn read_unit(text: &str, deps: &mut Vec<String>, exec: &mut Vec<String>) {
    let mut section = String::new();
    let mut joined = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_suffix('\\') {
            joined.push_str(rest);
            joined.push(' ');
            continue;
        }
        joined.push_str(line);
        let line = std::mem::take(&mut joined);
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_owned();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match (section.as_str(), k) {
            ("[Unit]", "Wants" | "Requires" | "BindsTo") => {
                deps.extend(v.split_whitespace().map(str::to_owned));
            }
            ("[Service]", "ExecStart") if v.is_empty() => exec.clear(),
            ("[Service]", "ExecStart") => exec.push(v.to_owned()),
            _ => {}
        }
    }
}

/// The program of an `ExecStart` line: the first word after the `@-:+!|`
/// prefixes, canonical. A bare name is looked up as systemd does.
fn program_of(line: &str) -> Option<PathBuf> {
    let line = line.trim_start_matches(['@', '-', ':', '+', '!', '|']);
    let word = line.split_whitespace().next()?.trim_matches('"');
    if word.contains('%') {
        return None;
    }
    let p = if word.starts_with('/') {
        PathBuf::from(word)
    } else {
        find_exec(word, "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin")?
    };
    Some(std::fs::canonicalize(&p).unwrap_or(p))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fixture unit tree: `user` over `vendor`, with programs in `bin`.
    pub struct Tree {
        pub root: PathBuf,
        pub user: PathBuf,
        pub vendor: PathBuf,
        pub bin: PathBuf,
    }

    impl Tree {
        pub fn new(tag: &str) -> Tree {
            let root = caelum_config::paths::cache_home()
                .join(format!("caelum-test/units-{tag}-{}", std::process::id()));
            let t = Tree {
                user: root.join("user"),
                vendor: root.join("vendor"),
                bin: root.join("bin"),
                root,
            };
            for d in [&t.user, &t.vendor, &t.bin] {
                std::fs::create_dir_all(d).unwrap();
            }
            t
        }

        pub fn dirs(&self) -> Vec<PathBuf> {
            vec![self.user.clone(), self.vendor.clone()]
        }

        /// An executable stand-in program, canonical.
        pub fn prog(&self, name: &str) -> PathBuf {
            let p = self.bin.join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::canonicalize(p).unwrap()
        }

        pub fn write(&self, dir: &Path, rel: &str, body: &str) {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }

        pub fn service(&self, name: &str, prog: &str) -> PathBuf {
            let p = self.prog(prog);
            self.write(
                &self.vendor,
                name,
                &format!(
                    "[Unit]\nDescription=x\n\n[Service]\nExecStart={} --flag\n",
                    p.display()
                ),
            );
            p
        }

        pub fn link(&self, dir: &Path, rel: &str, target: &Path) {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, p).unwrap();
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The machine's shape: Plasma's targets want their units (one through
    /// a target drop-in, as Fedora's ssh-agent), `graphical-session.target`
    /// wants one through a `.wants/` link, a user drop-in replaces a
    /// command, a user mask hides one, and the real `caelum-session.target`
    /// pulls in Caelum's kwallet and baloo units (the same programs as
    /// Plasma's) and the ssh agent.
    #[test]
    fn what_each_session_runs() {
        let t = Tree::new("sessions");
        let kaccess = t.service("plasma-kaccess.service", "kaccess");
        let wallet = t.service("plasma-kwallet-pam.service", "pam_kwallet_init");
        let baloo = t.service("kde-baloo.service", "baloo_file");
        let agent = t.service("ssh-agent.service", "ssh-agent");
        let push = t.service(
            "kunifiedpush-distributor.service",
            "kunifiedpush-distributor",
        );
        let gmenu = t.service("plasma-gmenudbusmenuproxy.service", "gmenudbusmenuproxy");
        let local = t.service("localsearch-3.service", "localsearch-3");
        t.service("caelum-kwallet-pam.service", "pam_kwallet_init");
        t.service("caelum-baloo.service", "baloo_file");
        t.service("plasma-plasmashell.service", "plasmashell");
        let replaced = t.prog("portal-wrapper");
        t.service(
            "plasma-xdg-desktop-portal-kde.service",
            "xdg-desktop-portal-kde",
        );
        t.write(
            &t.vendor,
            "plasma-workspace-wayland.target",
            "[Unit]\nRequires=plasma-workspace.target\n",
        );
        t.write(
            &t.vendor,
            "plasma-workspace.target",
            "[Unit]\nRequires=plasma-core.target\nWants=plasma-kaccess.service plasma-kwallet-pam.service\nWants=kde-baloo.service \\\n  plasma-gmenudbusmenuproxy.service plasma-xdg-desktop-portal-kde.service\nBindsTo=graphical-session.target\n",
        );
        t.write(
            &t.vendor,
            "plasma-core.target",
            "[Unit]\nWants=plasma-plasmashell.service\n",
        );
        t.write(
            &t.vendor,
            "plasma-core.target.d/ssh-agent.conf",
            "[Unit]\nWants=ssh-agent.service\n",
        );
        t.write(
            &t.vendor,
            "graphical-session.target",
            "[Unit]\nRequires=basic.target\n",
        );
        t.link(
            &t.vendor,
            "graphical-session.target.wants/kunifiedpush-distributor.service",
            &t.vendor.join("kunifiedpush-distributor.service"),
        );
        // One Plasma unit is masked and another's command is replaced.
        t.link(
            &t.user,
            "plasma-gmenudbusmenuproxy.service",
            Path::new("/dev/null"),
        );
        t.write(
            &t.user,
            "plasma-xdg-desktop-portal-kde.service.d/caelum.conf",
            &format!("[Service]\nExecStart=\nExecStart={}\n", replaced.display()),
        );
        let target =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/systemd/caelum-session.target");
        std::fs::copy(target, t.user.join("caelum-session.target")).unwrap();

        let jobs = Jobs::scan(&t.dirs());
        let plasma = |p: &PathBuf| jobs.plasma.get(p).map(String::as_str);
        let caelum = |p: &PathBuf| jobs.caelum.get(p).map(String::as_str);
        assert_eq!(plasma(&kaccess), Some("plasma-kaccess.service"));
        assert_eq!(
            plasma(&agent),
            Some("ssh-agent.service"),
            "through the target drop-in"
        );
        assert_eq!(plasma(&push), Some("kunifiedpush-distributor.service"));
        assert_eq!(
            plasma(&replaced),
            Some("plasma-xdg-desktop-portal-kde.service")
        );
        assert_eq!(plasma(&gmenu), None, "masked");
        assert_eq!(plasma(&local), None, "no Plasma target pulls it in");
        // Caelum's target wants its wallet and baloo units and the agent,
        // and binds graphical-session.target, which wants the push
        // distributor.
        assert_eq!(caelum(&wallet), Some("caelum-kwallet-pam.service"));
        assert_eq!(caelum(&baloo), Some("caelum-baloo.service"));
        assert_eq!(caelum(&agent), Some("ssh-agent.service"));
        assert_eq!(caelum(&push), Some("kunifiedpush-distributor.service"));
        assert_eq!(caelum(&kaccess), None, "only Plasma's target pulls it in");
        // Every unit here that Caelum's target pulls in is one Plasma's does
        // too (`skip_matches_plasma`'s premise). It is about entries with
        // X-systemd-skip; the units that replace plain autostart entries
        // are in `conditional_units_replace_their_entries`.
        for p in jobs.caelum.keys() {
            assert!(
                jobs.plasma.contains_key(p),
                "{p:?} only in Caelum's session"
            );
        }
    }

    /// The autostart entries that Caelum's units run on a condition: the
    /// default skip list keeps autostart off them, and the target pulls
    /// their units in, so neither runs twice or not at all.
    #[test]
    fn conditional_units_replace_their_entries() {
        let t = installed_units("conditional");
        let jobs = programs(&t.dirs(), &CAELUM_ROOTS);
        let skip = caelum_config::Session::default().autostart_skip;
        for (entry, prog, unit) in [
            (
                "org.kde.kalendarac.desktop",
                "/usr/bin/kalendarac",
                "caelum-reminders.service",
            ),
            (
                "blueman.desktop",
                "/usr/bin/blueman-applet",
                "caelum-blueman.service",
            ),
        ] {
            assert!(skip.iter().any(|s| s == entry), "{entry}");
            assert!(
                jobs.iter()
                    .any(|(p, u)| u == unit && p.file_name() == Path::new(prog).file_name()),
                "{unit} runs {prog}"
            );
        }
    }

    #[test]
    fn templates_and_bare_names() {
        let t = Tree::new("templates");
        let inst = t.prog("instd");
        t.write(
            &t.vendor,
            "app@.service",
            &format!("[Service]\nExecStart=-{} %i\n", inst.display()),
        );
        t.write(
            &t.vendor,
            "graphical-session.target",
            "[Unit]\nWants=app@one.service sh.service\n",
        );
        t.write(&t.vendor, "sh.service", "[Service]\nExecStart=sh -c true\n");
        let got = programs(&t.dirs(), &["graphical-session.target"]);
        assert_eq!(got.get(&inst).map(String::as_str), Some("app@one.service"));
        let sh = std::fs::canonicalize(find_exec("sh", "/usr/bin").unwrap()).unwrap();
        assert_eq!(got.get(&sh).map(String::as_str), Some("sh.service"));
    }

    const ANALYZE: &str = "/usr/bin/systemd-analyze";

    /// What verify reports when units clash or break: an ordering cycle,
    /// two services with one `BusName=` (systemd refuses whichever loads
    /// second), a unit that does not load, a socket without its service
    /// (an `Accept=yes` socket starts `<socket name>@.service`).
    const PROBLEMS: [&str; 4] = [
        "ordering cycle",
        "same bus name",
        "failed to load",
        "cannot be started",
    ];

    /// Caelum's units as install.sh renders them, in a scratch unit dir.
    fn installed_units(tag: &str) -> Tree {
        let t = Tree::new(tag);
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/systemd");
        for e in std::fs::read_dir(&data).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            let text = text
                .replace("@BINDIR@", "/usr/bin")
                .replace("@SHAREDIR@", "/usr/share/caelum");
            std::fs::write(t.user.join(e.file_name()), text).unwrap();
        }
        t
    }

    /// `systemd-analyze --user verify` of `units` in one test manager,
    /// never the user's: scratch home and XDG dirs, the test runtime dir,
    /// no session bus. The given files' own dirs are searched first, then
    /// the installed units. Its report, stderr and stdout.
    fn verify(t: &Tree, units: &[&std::ffi::OsStr]) -> String {
        let home = t.root.join("home");
        let xdg = |d: &str| {
            let p = home.join(d);
            std::fs::create_dir_all(&p).unwrap();
            p
        };
        let mut child = std::process::Command::new(ANALYZE)
            .args(["--user", "verify", "--man=no"])
            .args(units)
            .env_clear()
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", xdg(".config"))
            .env("XDG_STATE_HOME", xdg(".local/state"))
            .env("XDG_DATA_HOME", xdg(".local/share"))
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", caelum_config::paths::runtime_dir())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("systemd-analyze verify still running after 60 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout)
    }

    /// The installed session target, and each unit on its own (verify
    /// checks a socket's service only for a socket it is given), under
    /// systemd's own loader: no ordering cycle (a wanted unit ordered after
    /// `graphical-session.target` without the target before it, or a path
    /// or timer unit ordered after the session), no unit that claims
    /// another's bus name, nothing that fails to load, no socket without
    /// its service. Skipped without systemd-analyze.
    #[test]
    fn session_target_loads_cleanly() {
        if !Path::new(ANALYZE).exists() {
            eprintln!("no systemd-analyze; skipped");
            return;
        }
        let t = installed_units("verify");
        let mut units = vec![t.user.join(crate::session::TARGET)];
        for e in std::fs::read_dir(&t.user).unwrap().flatten() {
            // A template is verified through what starts its instances.
            if !e.file_name().to_string_lossy().contains("@.") {
                units.push(e.path());
            }
        }
        let units: Vec<&std::ffi::OsStr> = units.iter().map(|p| p.as_os_str()).collect();
        let text = verify(&t, &units);
        for bad in PROBLEMS {
            assert!(!text.contains(bad), "{bad}:\n{text}");
        }
    }

    /// Caelum's units load beside Plasma's in one manager, as in the
    /// user's lingering user manager after a Plasma session (Plasma's
    /// units stay loaded) and before one (Caelum's stay loaded): in either
    /// order no unit is refused for a bus name, nothing fails to load, and
    /// no ordering cycle runs through a Caelum unit. Plasma's own reports
    /// (6.8.4: `drkonqi-coredump-cleanup.timer` against `timers.target`,
    /// which `systemd-analyze` reports with Plasma alone too) are not
    /// Caelum's. Skipped without Plasma or systemd-analyze.
    #[test]
    fn loads_beside_plasmas_units() {
        let plasma: Vec<&std::ffi::OsStr> = [PLASMA_ROOTS[0], "plasma-workspace.target"]
            .into_iter()
            .filter(|u| Path::new("/usr/lib/systemd/user").join(u).exists())
            .map(std::ffi::OsStr::new)
            .collect();
        if !Path::new(ANALYZE).exists() || plasma.is_empty() {
            eprintln!("no systemd-analyze or no Plasma; skipped");
            return;
        }
        let t = installed_units("beside");
        let target = t.user.join(crate::session::TARGET);
        let alone = verify(&t, &plasma);
        let alone: HashSet<&str> = alone.lines().collect();
        let caelum_first: Vec<&std::ffi::OsStr> = std::iter::once(target.as_os_str())
            .chain(plasma.iter().copied())
            .collect();
        let plasma_first: Vec<&std::ffi::OsStr> = plasma
            .iter()
            .copied()
            .chain(std::iter::once(target.as_os_str()))
            .collect();
        for units in [plasma_first, caelum_first] {
            let text = verify(&t, &units);
            for line in text.lines() {
                let clash = PROBLEMS.iter().any(|c| line.contains(c));
                let caelums = line.contains("caelum");
                let plasmas_own =
                    !caelums && (line.contains("ordering cycle") || alone.contains(line));
                assert!(!clash || plasmas_own, "{units:?}: {line}\n{text}");
            }
        }
    }

    /// What install.sh puts into the unit directory leaves other sessions'
    /// units as they ship: only Caelum's own units, no drop-in for anyone
    /// else's, and no Caelum unit with a bus name another unit also names
    /// (systemd loads one unit per `BusName=` and refuses the second:
    /// service.c, "Two services allocated for the same bus name"). In the
    /// user's lingering user manager one session's unit stays loaded into
    /// the other's, so a shared name keeps one of them from loading
    /// (`caelum-kded.service` waits for `org.kde.kded6` with `gdbus wait`
    /// instead). Should one ever share a name, it must at least be unloaded
    /// when it ends failed. The names are every installed unit's (an
    /// installed Caelum unit aside), and Plasma's are listed here too, so
    /// the check holds on a machine without Plasma.
    #[test]
    fn other_sessions_units_untouched() {
        let bus_name = |text: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix("BusName="))
                .map(str::to_owned)
        };
        let mut taken: HashSet<String> =
            ["org.kde.kded6", "org.freedesktop.impl.portal.desktop.kde"]
                .map(str::to_owned)
                .into();
        let installed = [
            "/usr/lib/systemd/user",
            "/usr/local/lib/systemd/user",
            "/etc/systemd/user",
        ];
        for e in installed
            .iter()
            .flat_map(std::fs::read_dir)
            .flatten()
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with("caelum-"))
        {
            if let Some(n) = std::fs::read_to_string(e.path())
                .ok()
                .as_deref()
                .and_then(bus_name)
            {
                taken.insert(n);
            }
        }
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        assert!(
            !data.join("systemd-dropins").exists(),
            "a drop-in for another session's unit"
        );
        let mut shared = 0;
        for e in std::fs::read_dir(data.join("systemd")).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(name.starts_with("caelum-"), "{name} is not Caelum's");
            let text = std::fs::read_to_string(e.path()).unwrap();
            let Some(bus) = bus_name(&text) else { continue };
            if taken.contains(&bus) {
                shared += 1;
                assert!(
                    text.lines().any(|l| l == "CollectMode=inactive-or-failed"),
                    "{name} shares {bus} and may stay loaded when failed"
                );
            }
        }
        assert_eq!(
            shared, 0,
            "a Caelum unit claims a bus name another unit claims"
        );
    }

    /// The portal frontend reads each backend's version once, at startup,
    /// so KDE's backend must be the full one (`XDG_CURRENT_DESKTOP=KDE`) and
    /// on the bus before the frontend starts. The chain: the frontend is
    /// ordered after graphical-session.target, which comes after
    /// caelum-session.target, which (a target is ordered after what it
    /// wants) waits for caelum-portal-kde.service, whose start ends only
    /// once the name has an owner.
    #[test]
    fn kde_portal_backend_before_the_frontend() {
        let values = |text: &str, key: &str| -> Vec<String> {
            text.lines()
                .filter_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .flat_map(|v| v.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
                .collect()
        };
        let lines = |text: &str, key: &str| -> Vec<String> {
            text.lines()
                .filter_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .map(str::to_owned)
                .collect()
        };
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/systemd");
        let unit = std::fs::read_to_string(data.join("caelum-portal-kde.service")).unwrap();
        let target = std::fs::read_to_string(data.join("caelum-session.target")).unwrap();
        for text in [&unit, &target] {
            assert!(!text.contains("DefaultDependencies=no"));
        }
        assert!(values(&target, "Wants").contains(&"caelum-portal-kde.service".into()));
        assert!(values(&target, "Before").contains(&"graphical-session.target".into()));
        assert_eq!(lines(&unit, "Environment"), ["XDG_CURRENT_DESKTOP=KDE"]);
        assert!(lines(&unit, "ExecStart")[0].ends_with(" --replace"));
        let post = lines(&unit, "ExecStartPost");
        assert_eq!(post.len(), 1);
        assert!(
            post[0].contains(" wait ")
                && post[0].ends_with(" org.freedesktop.impl.portal.desktop.kde")
        );
        assert!(!post[0].contains("--activate"), "would start Plasma's unit");
        if let Ok(frontend) =
            std::fs::read_to_string("/usr/lib/systemd/user/xdg-desktop-portal.service")
        {
            assert!(values(&frontend, "After").contains(&"graphical-session.target".into()));
        }
    }
}
