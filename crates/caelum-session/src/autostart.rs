//! XDG autostart: which entries of `~/.config/autostart` and
//! `$XDG_CONFIG_DIRS/autostart` run, and their command lines.
//!
//! Follows the Desktop Entry Specification (Hidden, OnlyShowIn/NotShowIn in
//! `XDG_CURRENT_DESKTOP` order, TryExec, the Exec quoting rules) and the
//! de-facto keys Plasma's start honours (`X-GNOME-Autostart-enabled`,
//! `X-KDE-autostart-condition`, `X-systemd-skip`). The decision is made
//! once, in-process; each surviving entry is started as a transient systemd
//! unit by the caller.

use crate::units::Jobs;
use caelum_config::kconfig::KConfig;
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// One entry that will run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    /// The desktop file id, e.g. `org.kde.kalendarac.desktop`.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// argv; `argv[0]` is an absolute path.
    pub argv: Vec<String>,
    pub workdir: Option<String>,
}

/// Why an entry does not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    Hidden,
    Disabled,
    ShowIn,
    Listed,
    Condition(String),
    NotInstalled(String),
    Terminal,
    NoExec,
    NotApplication,
    /// `X-systemd-skip`, and this unit of Caelum's session runs the
    /// program already.
    Unit(String),
    /// `X-systemd-skip`, and no unit of Plasma's session runs the program:
    /// Plasma doesn't run it either (another desktop's unit, a masked one).
    NoUnit,
}

/// The `[Desktop Entry]` keys autostart reads.
#[derive(Clone, Debug, Default)]
struct Entry {
    kind: Option<String>,
    name: Option<String>,
    exec: Option<String>,
    try_exec: Option<String>,
    path: Option<String>,
    icon: Option<String>,
    hidden: bool,
    terminal: bool,
    gnome_enabled: Option<bool>,
    only_show_in: Option<Vec<String>>,
    not_show_in: Vec<String>,
    kde_condition: Option<String>,
    systemd_skip: bool,
}

/// What the decision depends on.
pub struct Context<'a> {
    pub desktop_names: &'a [String],
    pub skip: &'a [String],
    /// `PATH` of the session, for `TryExec` and `Exec`.
    pub path: &'a str,
    /// `$XDG_CONFIG_HOME` first, then each of `$XDG_CONFIG_DIRS`: autostart
    /// files and KDE start conditions are looked up in this order.
    pub config_dirs: &'a [PathBuf],
    /// The programs the units of Caelum's and Plasma's sessions run, for
    /// `X-systemd-skip` entries.
    pub jobs: &'a Jobs,
}

/// Plasma's session restore (`plasma-fallback-session-restore`): it starts
/// the apps open at the last logout, from the list the shell (or Plasma)
/// saved, unless `ksmserverrc` says `loginMode=emptySession`. The skip list
/// does not apply to it, and it comes last, after every other entry has
/// been started, so it skips what autostart starts (it checks the autostart
/// directories itself). A `Hidden` user override still turns it off.
pub const RESTORE: &str = "org.kde.plasma-fallback-session-restore.desktop";

/// Every autostart file, the first of each id in directory order, with the
/// decision for it; [`RESTORE`] last.
pub fn scan(cx: &Context) -> Vec<(String, Result<Launch, Skip>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in cx.config_dirs {
        let Ok(rd) = std::fs::read_dir(dir.join("autostart")) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(id) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            // A higher directory's file of the same id replaces this one,
            // even when it is hidden: that is how a user deletes an entry.
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let decision = decide(cx, &id, &path, &parse(&text));
            out.push((id, decision));
        }
    }
    out.sort_by_key(|(id, _)| id == RESTORE);
    out
}

fn decide(cx: &Context, id: &str, path: &Path, e: &Entry) -> Result<Launch, Skip> {
    if e.hidden {
        return Err(Skip::Hidden);
    }
    if e.kind.as_deref().is_some_and(|t| t != "Application") {
        return Err(Skip::NotApplication);
    }
    if e.gnome_enabled == Some(false) {
        return Err(Skip::Disabled);
    }
    if !shown(cx.desktop_names, e.only_show_in.as_deref(), &e.not_show_in) {
        return Err(Skip::ShowIn);
    }
    if id != RESTORE && cx.skip.iter().any(|s| s == id) {
        return Err(Skip::Listed);
    }
    // `kde-systemd-start-condition` says "run" unless KDE is one of the
    // desktop names.
    let kde = cx
        .desktop_names
        .iter()
        .any(|n| n.eq_ignore_ascii_case("KDE"));
    if let Some(cond) = &e.kde_condition
        && kde
        && !kde_condition(cond, cx.config_dirs)
    {
        return Err(Skip::Condition(cond.clone()));
    }
    if let Some(t) = &e.try_exec
        && find_exec(t, cx.path).is_none()
    {
        return Err(Skip::NotInstalled(t.clone()));
    }
    if e.terminal {
        return Err(Skip::Terminal);
    }
    let name = e
        .name
        .clone()
        .unwrap_or_else(|| id.trim_end_matches(".desktop").to_owned());
    let mut argv = e
        .exec
        .as_deref()
        .and_then(|x| exec_argv(x, &name, e.icon.as_deref(), path))
        .ok_or(Skip::NoExec)?;
    let prog = find_exec(&argv[0], cx.path).ok_or_else(|| Skip::NotInstalled(argv[0].clone()))?;
    if e.systemd_skip {
        // A unit does this job (the generator, Plasma's path, skips the
        // entry). Run it here only where Plasma's units run it and
        // Caelum's don't.
        let canon = std::fs::canonicalize(&prog).unwrap_or_else(|_| prog.clone());
        if let Some(unit) = cx.jobs.caelum.get(&canon) {
            return Err(Skip::Unit(unit.clone()));
        }
        if !cx.jobs.plasma.contains_key(&canon) {
            return Err(Skip::NoUnit);
        }
    }
    argv[0] = prog.to_string_lossy().into_owned();
    Ok(Launch {
        id: id.to_owned(),
        name,
        path: path.to_owned(),
        argv,
        workdir: e.path.clone().filter(|p| !p.is_empty()),
    })
}

/// Desktop Entry Specification §6: the names are considered in order; the
/// first one listed in `OnlyShowIn` shows the entry, the first one listed in
/// `NotShowIn` hides it; with no match it is shown unless `OnlyShowIn` is
/// present. (`shown` in `proofs/Session.lean`.)
pub fn shown(names: &[String], only: Option<&[String]>, not: &[String]) -> bool {
    for n in names {
        if only.is_some_and(|o| o.contains(n)) {
            return true;
        }
        if not.contains(n) {
            return false;
        }
    }
    only.is_none()
}

fn parse(text: &str) -> Entry {
    let mut e = Entry::default();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if in_group {
                break; // Only the first group matters; stop reading.
            }
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "Type" => e.kind = Some(unescape(v)),
            "Name" => e.name = Some(unescape(v)),
            "Exec" => e.exec = Some(unescape(v)),
            "TryExec" => e.try_exec = Some(unescape(v)),
            "Path" => e.path = Some(unescape(v)),
            "Icon" => e.icon = Some(unescape(v)),
            "Hidden" => e.hidden = v == "true",
            "Terminal" => e.terminal = v == "true",
            "X-GNOME-Autostart-enabled" => e.gnome_enabled = Some(v != "false"),
            "OnlyShowIn" => e.only_show_in = Some(list(v)),
            "NotShowIn" => e.not_show_in = list(v),
            "X-KDE-autostart-condition" => {
                e.kde_condition = Some(v.to_owned()).filter(|c| !c.is_empty())
            }
            "X-systemd-skip" => e.systemd_skip = v == "true",
            _ => {}
        }
    }
    e
}

/// The `string` escapes: `\s`, `\n`, `\t`, `\r`, `\\`.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// A `strings` value: `;`-separated, `\;` escaping a semicolon.
fn list(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some(';') => cur.push(';'),
                Some(o) => {
                    cur.push('\\');
                    cur.push(o);
                }
                None => {}
            },
            ';' => out.push(unescape(&std::mem::take(&mut cur))),
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(unescape(&cur));
    }
    out
}

/// Splits an (already string-unescaped) `Exec` value into argv and expands
/// its field codes for a launch without files (§7). `None` for an empty or
/// malformed line.
pub fn exec_argv(exec: &str, name: &str, icon: Option<&str>, file: &Path) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut it = exec.chars().peekable();
    loop {
        while it.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
        if it.peek().is_none() {
            break;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while let Some(&c) = it.peek() {
            if !quoted && (c == ' ' || c == '\t') {
                break;
            }
            it.next();
            match c {
                '"' => quoted = !quoted,
                '\\' if quoted => match it.next()? {
                    e @ ('"' | '`' | '$' | '\\') => arg.push(e),
                    o => {
                        arg.push('\\');
                        arg.push(o);
                    }
                },
                _ => arg.push(c),
            }
        }
        if quoted {
            return None;
        }
        // Field codes.
        match arg.as_str() {
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => continue,
            "%i" => {
                if let Some(icon) = icon.filter(|i| !i.is_empty()) {
                    args.push("--icon".to_owned());
                    args.push(icon.to_owned());
                }
                continue;
            }
            _ => {}
        }
        let mut out = String::with_capacity(arg.len());
        let mut ac = arg.chars();
        while let Some(c) = ac.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match ac.next() {
                Some('%') => out.push('%'),
                Some('c') => out.push_str(name),
                Some('k') => out.push_str(&file.to_string_lossy()),
                Some(_) | None => {} // A file or deprecated code: removed.
            }
        }
        args.push(out);
    }
    (!args.is_empty()).then_some(args)
}

/// An executable file: `prog` itself if it is a path, otherwise its first
/// match in `path`.
pub fn find_exec(prog: &str, path: &str) -> Option<PathBuf> {
    let executable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return (p.is_absolute() && executable(&p)).then_some(p);
    }
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(prog))
        .find(|p| executable(p))
}

/// `X-KDE-autostart-condition=rcfile:group:key:default`: the entry runs when
/// `key` in `group` of `rcfile` reads true, or, when no file sets it, when
/// `default` is `true`. Malformed conditions do not block the entry, and
/// fields past the fourth are ignored, as in KDE's
/// `PlasmaAutostart::isStartConditionMet`.
fn kde_condition(cond: &str, config_dirs: &[PathBuf]) -> bool {
    let parts: Vec<&str> = cond.split(':').collect();
    let [file, group, key, default, ..] = parts[..] else {
        return true;
    };
    if file.is_empty() || key.is_empty() {
        return true;
    }
    let default = default.eq_ignore_ascii_case("true");
    // The first directory that sets the key decides (user over system).
    for dir in config_dirs {
        let cfg = KConfig::open(&dir.join(file));
        if let Some(v) = cfg.get(&[group], key) {
            return match v.trim().to_ascii_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => true,
                "false" | "off" | "no" | "0" => false,
                _ => default,
            };
        }
    }
    default
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn show_in_order() {
        let d = names(&["Caelum", "KDE"]);
        assert!(shown(&d, Some(&names(&["KDE"])), &[]));
        assert!(!shown(&d, Some(&names(&["GNOME", "Unity"])), &[]));
        assert!(!shown(&d, None, &names(&["KDE", "GNOME"])), "nm-applet");
        assert!(shown(&d, None, &names(&["GNOME"])));
        assert!(shown(&d, None, &[]));
        // NotShowIn=Caelum opts out of Caelum only.
        assert!(!shown(&d, Some(&names(&["KDE"])), &names(&["Caelum"])));
        assert!(shown(
            &names(&["KDE"]),
            Some(&names(&["KDE"])),
            &names(&["Caelum"])
        ));
    }

    #[test]
    fn exec_quoting_and_field_codes() {
        let f = Path::new("/etc/xdg/autostart/x.desktop");
        let a = |s: &str| exec_argv(&unescape(s), "App", Some("app-icon"), f);
        assert_eq!(a("foo --bar %U").unwrap(), ["foo", "--bar"]);
        assert_eq!(
            a(r#""/home/u/.local/AB DM/bin/AB" --background"#).unwrap(),
            ["/home/u/.local/AB DM/bin/AB", "--background"]
        );
        assert_eq!(
            a(r#"sh -c "systemctl --user start x.service 2>/dev/null || exec y""#).unwrap(),
            [
                "sh",
                "-c",
                "systemctl --user start x.service 2>/dev/null || exec y"
            ]
        );
        assert_eq!(
            a(r#"echo "a \"q\" \$HOME \`x\` \\\\ b""#).unwrap(),
            ["echo", r#"a "q" $HOME `x` \ b"#]
        );
        assert_eq!(
            a("app %i --name=%c %k 100%%").unwrap(),
            [
                "app",
                "--icon",
                "app-icon",
                "--name=App",
                "/etc/xdg/autostart/x.desktop",
                "100%"
            ]
        );
        assert_eq!(a(r#"x "unterminated"#), None);
        assert_eq!(a("   "), None);
    }

    #[test]
    fn parse_first_group_only() {
        let e = parse(
            "# c\n[Desktop Entry]\nType=Application\nName=X\nName[de]=Y\nExec=x %U\nOnlyShowIn=KDE;GNOME;\nNotShowIn=A\\;B;\nX-GNOME-Autostart-enabled=false\n[Desktop Action new]\nExec=evil\nHidden=true\n",
        );
        assert_eq!(e.name.as_deref(), Some("X"));
        assert_eq!(e.exec.as_deref(), Some("x %U"));
        assert_eq!(e.only_show_in, Some(names(&["KDE", "GNOME"])));
        assert_eq!(e.not_show_in, names(&["A;B"]));
        assert_eq!(e.gnome_enabled, Some(false));
        assert!(!e.hidden);
    }

    /// The decision over a temporary tree: user files mask system files,
    /// hidden user files delete them, conditions and the skip list apply.
    #[test]
    fn scan_tree() {
        let root = caelum_config::paths::cache_home()
            .join(format!("caelum-test/autostart-{}", std::process::id()));
        let user = root.join("user");
        let sys = root.join("sys");
        let bin = root.join("bin");
        for d in [user.join("autostart"), sys.join("autostart"), bin.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let tool = bin.join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let w = |dir: &Path, name: &str, body: &str| {
            std::fs::write(dir.join("autostart").join(name), body).unwrap()
        };
        w(
            &sys,
            "a.desktop",
            "[Desktop Entry]\nType=Application\nExec=tool --a\nOnlyShowIn=KDE;\n",
        );
        w(&sys, "b.desktop", "[Desktop Entry]\nExec=tool\n");
        w(&user, "b.desktop", "[Desktop Entry]\nHidden=true\n");
        w(&sys, "c.desktop", "[Desktop Entry]\nExec=missing-program\n");
        w(
            &sys,
            "d.desktop",
            "[Desktop Entry]\nExec=tool\nX-KDE-autostart-condition=drc:General:Run:true\n",
        );
        std::fs::write(user.join("drc"), "[General]\nRun=false\n").unwrap();
        w(
            &sys,
            "e.desktop",
            "[Desktop Entry]\nExec=tool\nTryExec=/nonexistent/x\n",
        );
        w(&sys, "f.desktop", "[Desktop Entry]\nExec=tool\n");
        w(
            &sys,
            RESTORE,
            "[Desktop Entry]\nType=Application\nExec=tool --restore\nOnlyShowIn=KDE;\n",
        );
        w(
            &sys,
            "g.desktop",
            "[Desktop Entry]\nExec=tool\nX-KDE-autostart-condition=nofile:General:Run:false\n",
        );

        let desktop = names(&["Caelum", "KDE"]);
        let skip = names(&["f.desktop", RESTORE]);
        let dirs = [user.clone(), sys.clone()];
        let path = bin.to_string_lossy().into_owned();
        let jobs = Jobs::default();
        let cx = Context {
            desktop_names: &desktop,
            skip: &skip,
            path: &path,
            config_dirs: &dirs,
            jobs: &jobs,
        };
        let got = scan(&cx);
        let by = |id: &str| {
            got.iter()
                .find(|(i, _)| i == id)
                .map(|(_, d)| d.clone())
                .unwrap()
        };
        let a = by("a.desktop").unwrap();
        assert_eq!(a.argv, [tool.to_string_lossy().into_owned(), "--a".into()]);
        assert_eq!(by("b.desktop"), Err(Skip::Hidden));
        assert_eq!(
            by("c.desktop"),
            Err(Skip::NotInstalled("missing-program".into()))
        );
        assert!(matches!(by("d.desktop"), Err(Skip::Condition(_))));
        assert_eq!(
            by("e.desktop"),
            Err(Skip::NotInstalled("/nonexistent/x".into()))
        );
        assert_eq!(by("f.desktop"), Err(Skip::Listed));
        assert!(matches!(by("g.desktop"), Err(Skip::Condition(_))));
        // Plasma's restore runs although the skip list names it, and last.
        let (last, restore) = got.last().unwrap();
        assert_eq!(last, RESTORE);
        let restore = restore.clone().unwrap();
        assert_eq!(restore.argv[1], "--restore");
        assert_eq!(got.len(), 8);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `X-systemd-skip` entries, decided by the units each session runs: Plasma's unit only, run here; a unit of
    /// Caelum's session, skipped; no Plasma unit (another desktop's, or
    /// masked), skipped; an entry without the flag, as before.
    #[test]
    fn systemd_skip_by_units() {
        let t = crate::units::tests::Tree::new("autostart-skip");
        let sys = t.root.join("xdg");
        std::fs::create_dir_all(sys.join("autostart")).unwrap();
        let w = |name: &str, body: &str| {
            std::fs::write(sys.join("autostart").join(name), body).unwrap()
        };
        let kaccess = t.prog("kaccess");
        let wallet = t.prog("pam_kwallet_init");
        let push = t.prog("kunifiedpush-distributor");
        t.prog("localsearch-3");
        t.prog("blueman-applet");
        w(
            "kaccess.desktop",
            "[Desktop Entry]\nType=Application\nExec=kaccess\nOnlyShowIn=KDE\nX-systemd-skip=true\n",
        );
        w(
            "pam_kwallet_init.desktop",
            &format!(
                "[Desktop Entry]\nType=Application\nExec={}\nX-systemd-skip=true\n",
                wallet.display()
            ),
        );
        w(
            "org.kde.kunifiedpush-distributor.desktop",
            "[Desktop Entry]\nType=Application\nExec=kunifiedpush-distributor\nX-systemd-skip=true\n",
        );
        w(
            "localsearch-3.desktop",
            "[Desktop Entry]\nType=Application\nExec=localsearch-3\nOnlyShowIn=GNOME;KDE;\nX-systemd-skip=true\n",
        );
        w(
            "blueman.desktop",
            "[Desktop Entry]\nType=Application\nExec=blueman-applet\n",
        );
        let mut jobs = Jobs::default();
        for (p, u) in [
            (&kaccess, "plasma-kaccess.service"),
            (&wallet, "plasma-kwallet-pam.service"),
            (&push, "kunifiedpush-distributor.service"),
        ] {
            jobs.plasma.insert(p.clone(), u.to_owned());
        }
        jobs.caelum
            .insert(wallet.clone(), "plasma-kwallet-pam.service".to_owned());
        jobs.caelum
            .insert(push.clone(), "kunifiedpush-distributor.service".to_owned());

        let desktop = names(&["Caelum", "KDE"]);
        let dirs = [t.root.join("home"), sys.clone()];
        let path = t.bin.to_string_lossy().into_owned();
        let cx = Context {
            desktop_names: &desktop,
            skip: &[],
            path: &path,
            config_dirs: &dirs,
            jobs: &jobs,
        };
        let got = scan(&cx);
        let by = |id: &str| got.iter().find(|(i, _)| i == id).unwrap().1.clone();
        let run = by("kaccess.desktop").unwrap();
        assert_eq!(std::fs::canonicalize(&run.argv[0]).unwrap(), kaccess);
        assert_eq!(
            by("pam_kwallet_init.desktop"),
            Err(Skip::Unit("plasma-kwallet-pam.service".into()))
        );
        assert_eq!(
            by("org.kde.kunifiedpush-distributor.desktop"),
            Err(Skip::Unit("kunifiedpush-distributor.service".into()))
        );
        assert_eq!(by("localsearch-3.desktop"), Err(Skip::NoUnit));
        assert!(by("blueman.desktop").is_ok());
    }

    /// `X-KDE-autostart-condition` as `kde-systemd-start-condition` decides
    /// it: only checked with KDE among the desktop names, and only its first
    /// four fields count.
    #[test]
    fn kde_condition_as_kde() {
        let t = crate::units::tests::Tree::new("autostart-cond");
        let home = t.root.join("home");
        std::fs::create_dir_all(home.join("autostart")).unwrap();
        std::fs::write(home.join("offrc"), "[General]\nRun=false\n").unwrap();
        t.prog("tool");
        std::fs::write(
            home.join("autostart/c.desktop"),
            "[Desktop Entry]\nExec=tool\nX-KDE-autostart-condition=offrc:General:Run:true\n",
        )
        .unwrap();
        std::fs::write(
            home.join("autostart/five.desktop"),
            "[Desktop Entry]\nExec=tool\nX-KDE-autostart-condition=offrc:General:Run:true:extra\n",
        )
        .unwrap();
        let jobs = Jobs::default();
        let path = t.bin.to_string_lossy().into_owned();
        let dirs = [home.clone()];
        let decide_with = |names_: &[&str]| {
            let desktop = names(names_);
            let cx = Context {
                desktop_names: &desktop,
                skip: &[],
                path: &path,
                config_dirs: &dirs,
                jobs: &jobs,
            };
            scan(&cx)
        };
        let kde = decide_with(&["Caelum", "KDE"]);
        assert!(
            kde.iter()
                .all(|(_, d)| matches!(d, Err(Skip::Condition(_)))),
            "{kde:?}"
        );
        let bare = decide_with(&["Caelum"]);
        assert!(bare.iter().all(|(_, d)| d.is_ok()), "{bare:?}");
    }
}
