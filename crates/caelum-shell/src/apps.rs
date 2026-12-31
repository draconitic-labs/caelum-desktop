//! Desktop entries: parsing, the installed applications, mime defaults and
//! launching.
//!
//! - [`DesktopEntry::parse`] reads a `.desktop` file per the Desktop Entry
//!   Specification, keeping the best localized `Name`, `GenericName`,
//!   `Comment` and `Keywords` for the session's locale.
//! - [`AppIndex::load`] collects the applications under
//!   `$XDG_DATA_HOME/applications` and each `$XDG_DATA_DIRS/applications`
//!   (the first file with an id wins; `Hidden` deletes it), and marks which
//!   ones a menu shows (`NoDisplay`, `OnlyShowIn`/`NotShowIn` against the
//!   session's desktop names, `TryExec`).
//! - [`index`] and [`subscribe`] share one index per process, rescanned by
//!   a watcher thread that sleeps in `read(2)` on inotify (no wakeups while
//!   nothing is installed).
//! - [`launch`] starts an application the way KIO does on systemd ≥ 250:
//!   one `StartTransientUnit` call for `app-<id>@<uuid>.service`, so the
//!   shell forks nothing and each app gets its own cgroup. Without systemd
//!   it spawns the process directly.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

// ---------------------------------------------------------------------------
// Locale

/// The session's message locale, split as the spec matches it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Locale {
    lang: String,
    country: Option<String>,
    modifier: Option<String>,
}

impl Locale {
    /// From `LC_ALL`, `LC_MESSAGES` or `LANG` (the first that is set).
    pub fn from_env() -> Locale {
        let v = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
        Locale::parse(v.as_deref().unwrap_or("C"))
    }

    /// `lang_COUNTRY.ENCODING@MODIFIER`; the encoding is ignored.
    pub fn parse(s: &str) -> Locale {
        let (rest, modifier) = match s.split_once('@') {
            Some((r, m)) => (r, Some(m.to_owned())),
            None => (s, None),
        };
        let rest = rest.split('.').next().unwrap_or("");
        let (lang, country) = match rest.split_once('_') {
            Some((l, c)) => (l, Some(c.to_owned())),
            None => (rest, None),
        };
        if lang == "C" || lang == "POSIX" {
            return Locale::default();
        }
        Locale {
            lang: lang.to_owned(),
            country,
            modifier,
        }
    }

    /// How well a key's `[locale]` suffix matches: 4 for
    /// `lang_COUNTRY@MODIFIER` down to 1 for `lang`, `None` for no match.
    /// An unlocalized key ranks 0.
    pub(crate) fn rank(&self, tag: &str) -> Option<u8> {
        if self.lang.is_empty() {
            return None;
        }
        let (rest, m) = match tag.split_once('@') {
            Some((r, m)) => (r, Some(m)),
            None => (tag, None),
        };
        let (l, c) = match rest.split_once('_') {
            Some((l, c)) => (l, Some(c)),
            None => (rest, None),
        };
        if l != self.lang
            || (c.is_some() && c != self.country.as_deref())
            || (m.is_some() && m != self.modifier.as_deref())
        {
            return None;
        }
        Some(match (c.is_some(), m.is_some()) {
            (true, true) => 4,
            (true, false) => 3,
            (false, true) => 2,
            (false, false) => 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Desktop entries

/// A `[Desktop Action id]` group.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EntryAction {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub exec: String,
}

/// One parsed `.desktop` file of `Type=Application` (or `Link`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopEntry {
    /// The desktop file id, e.g. `org.kde.dolphin.desktop`.
    pub id: String,
    pub path: PathBuf,
    /// `Type=Link` entries carry their `URL` here and have no `exec`.
    pub url: Option<String>,
    pub name: String,
    /// `Name` without a locale (KRunner matches it too).
    pub untranslated_name: String,
    pub generic_name: String,
    pub comment: String,
    pub keywords: Vec<String>,
    pub icon: String,
    /// `Exec`, string escapes already undone; field codes still in place.
    pub exec: String,
    pub try_exec: Option<String>,
    /// `Path`: the working directory.
    pub working_dir: Option<String>,
    pub terminal: bool,
    pub categories: Vec<String>,
    pub mime_types: Vec<String>,
    pub no_display: bool,
    pub hidden: bool,
    pub only_show_in: Vec<String>,
    pub not_show_in: Vec<String>,
    pub startup_wm_class: Option<String>,
    pub startup_notify: bool,
    pub actions: Vec<EntryAction>,
}

/// Undoes the spec's string escapes (`\s \n \t \r \\`).
fn unescape(v: &str) -> String {
    if !v.contains('\\') {
        return v.to_owned();
    }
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

/// A `;`-separated list (`\;` is a literal semicolon).
fn split_list(v: &str) -> Vec<String> {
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
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(unescape(&cur));
    }
    out.retain(|s| !s.is_empty());
    out
}

fn truthy(v: &str) -> bool {
    v == "true" || v == "1"
}

/// A localized value: the best-ranked variant seen so far.
#[derive(Default)]
struct Loc<'a> {
    rank: Option<u8>,
    value: &'a str,
}

impl<'a> Loc<'a> {
    fn offer(&mut self, rank: Option<u8>, value: &'a str) {
        if rank.is_some() && rank > self.rank || (self.rank.is_none() && rank.is_some()) {
            self.rank = rank;
            self.value = value;
        }
    }
}

impl DesktopEntry {
    /// Parses `text` (the contents of `path`, whose id is `id`). Returns
    /// `None` for files that are not applications or links, or have no
    /// `[Desktop Entry]` group.
    pub fn parse(id: &str, path: &Path, text: &str, locale: &Locale) -> Option<DesktopEntry> {
        let mut e = DesktopEntry {
            id: id.to_owned(),
            path: path.to_owned(),
            startup_notify: false,
            ..Default::default()
        };
        let (mut name, mut generic, mut comment, mut keywords) = (
            Loc::default(),
            Loc::default(),
            Loc::default(),
            Loc::default(),
        );
        let mut kind = None;
        let mut action_ids: Vec<String> = Vec::new();
        let mut actions: HashMap<String, (Loc, &str, &str)> = HashMap::new();
        // Which group the current line belongs to.
        enum Group<'a> {
            Main,
            Action(&'a str),
            Other,
        }
        let mut group = Group::Other;
        let mut seen_main = false;
        for line in text.lines() {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                let g = line
                    .trim_end()
                    .trim_start_matches('[')
                    .trim_end_matches(']');
                group = if g == "Desktop Entry" && !seen_main {
                    seen_main = true;
                    Group::Main
                } else if let Some(a) = g.strip_prefix("Desktop Action ") {
                    Group::Action(a)
                } else {
                    Group::Other
                };
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim_end(), value.trim());
            let (base, tag) = match key.split_once('[') {
                Some((b, t)) => (b, Some(t.trim_end_matches(']'))),
                None => (key, None),
            };
            let rank = match tag {
                Some(t) => locale.rank(t),
                None => Some(0),
            };
            match group {
                Group::Main => match base {
                    "Name" => {
                        if tag.is_none() {
                            e.untranslated_name = unescape(value);
                        }
                        name.offer(rank, value)
                    }
                    "GenericName" => generic.offer(rank, value),
                    "Comment" => comment.offer(rank, value),
                    "Keywords" => keywords.offer(rank, value),
                    _ if tag.is_some() => {}
                    "Type" => kind = Some(value.to_owned()),
                    "Icon" => e.icon = unescape(value),
                    "Exec" => e.exec = unescape(value),
                    "TryExec" => e.try_exec = Some(unescape(value)).filter(|s| !s.is_empty()),
                    "Path" => e.working_dir = Some(unescape(value)).filter(|s| !s.is_empty()),
                    "URL" => e.url = Some(unescape(value)),
                    "Terminal" => e.terminal = truthy(value),
                    "Categories" => e.categories = split_list(value),
                    "MimeType" => e.mime_types = split_list(value),
                    "NoDisplay" => e.no_display = truthy(value),
                    "Hidden" => e.hidden = truthy(value),
                    "OnlyShowIn" => e.only_show_in = split_list(value),
                    "NotShowIn" => e.not_show_in = split_list(value),
                    "StartupWMClass" => e.startup_wm_class = Some(unescape(value)),
                    "StartupNotify" => e.startup_notify = truthy(value),
                    "Actions" => action_ids = split_list(value),
                    _ => {}
                },
                Group::Action(a) => {
                    let slot = actions
                        .entry(a.to_owned())
                        .or_insert_with(|| (Loc::default(), "", ""));
                    match base {
                        "Name" => slot.0.offer(rank, value),
                        "Icon" if tag.is_none() => slot.1 = value,
                        "Exec" if tag.is_none() => slot.2 = value,
                        _ => {}
                    }
                }
                Group::Other => {}
            }
        }
        match kind.as_deref() {
            Some("Application") if !e.exec.is_empty() || e.hidden => {}
            Some("Link") if e.url.is_some() => {}
            _ if e.hidden => {}
            _ => return None,
        }
        e.name = unescape(name.value);
        e.generic_name = unescape(generic.value);
        e.comment = unescape(comment.value);
        e.keywords = split_list(keywords.value);
        for id in action_ids {
            if let Some((n, icon, exec)) = actions.get(&id)
                && !exec.is_empty()
            {
                e.actions.push(EntryAction {
                    name: unescape(n.value),
                    icon: unescape(icon),
                    exec: unescape(exec),
                    id,
                });
            }
        }
        Some(e)
    }

    /// Reads and parses the file at `path`.
    pub fn load(id: &str, path: &Path, locale: &Locale) -> Option<DesktopEntry> {
        let text = std::fs::read_to_string(path).ok()?;
        DesktopEntry::parse(id, path, &text, locale)
    }

    /// The id without `.desktop` (`org.kde.dolphin`), as app ids and
    /// systemd unit names use it.
    pub fn stem(&self) -> &str {
        self.id.strip_suffix(".desktop").unwrap_or(&self.id)
    }

    /// Whether a desktop called by any of `desktops` (`XDG_CURRENT_DESKTOP`
    /// order) shows this entry by `OnlyShowIn`/`NotShowIn`.
    pub fn shown_in(&self, desktops: &[String]) -> bool {
        if !self.only_show_in.is_empty() && !self.only_show_in.iter().any(|d| desktops.contains(d))
        {
            return false;
        }
        !self.not_show_in.iter().any(|d| desktops.contains(d))
    }
}

// ---------------------------------------------------------------------------
// Exec

/// Splits an `Exec` value into arguments by the spec's quoting rules
/// (double quotes; inside them `\"`, `` \` ``, `\$` and `\\` are escapes).
/// `None` for an unterminated quote.
pub fn split_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut it = exec.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                in_arg = true;
                loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            e @ ('"' | '`' | '$' | '\\') => cur.push(e),
                            o => {
                                cur.push('\\');
                                cur.push(o);
                            }
                        },
                        o => cur.push(o),
                    }
                }
            }
            ' ' | '\t' | '\n' => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            '\\' => {
                in_arg = true;
                if let Some(n) = it.next() {
                    cur.push(n);
                }
            }
            o => {
                in_arg = true;
                cur.push(o);
            }
        }
    }
    if in_arg {
        args.push(cur);
    }
    Some(args)
}

/// What fills the field codes of one launch.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fields<'a> {
    /// Files or URLs to open.
    pub uris: &'a [String],
    pub icon: &'a str,
    pub name: &'a str,
    /// The desktop file (`%k`).
    pub location: &'a str,
}

/// `file:///a%20b` → `/a b`; other strings unchanged.
fn uri_to_path(u: &str) -> String {
    let Some(rest) = u.strip_prefix("file://") else {
        return u.to_owned();
    };
    let path = rest.find('/').map_or(rest, |i| &rest[i..]);
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(Ok(b)) = path.get(i + 1..i + 3).map(|h| u8::from_str_radix(h, 16))
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Expands the field codes in split `Exec` arguments. `%f`/`%u` take the
/// first file/URL, `%F`/`%U` all of them (each its own argument when the
/// code stands alone), `%i` becomes `--icon <Icon>`, `%c` the name, `%k`
/// the desktop file, `%%` a percent sign; the deprecated codes vanish.
pub fn expand_fields(args: &[String], f: &Fields) -> Vec<String> {
    let files: Vec<String> = f.uris.iter().map(|u| uri_to_path(u)).collect();
    let mut out = Vec::with_capacity(args.len() + f.uris.len());
    for a in args {
        match a.as_str() {
            "%F" => out.extend(files.iter().cloned()),
            "%U" => out.extend(f.uris.iter().cloned()),
            "%f" => out.extend(files.first().cloned()),
            "%u" => out.extend(f.uris.first().cloned()),
            "%i" => {
                if !f.icon.is_empty() {
                    out.push("--icon".into());
                    out.push(f.icon.into());
                }
            }
            "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            _ if a.contains('%') => {
                let mut s = String::with_capacity(a.len());
                let mut it = a.chars();
                while let Some(c) = it.next() {
                    if c != '%' {
                        s.push(c);
                        continue;
                    }
                    match it.next() {
                        Some('%') => s.push('%'),
                        Some('f' | 'F') => s.push_str(files.first().map_or("", String::as_str)),
                        Some('u' | 'U') => s.push_str(f.uris.first().map_or("", String::as_str)),
                        Some('c') => s.push_str(f.name),
                        Some('k') => s.push_str(f.location),
                        Some('i') => s.push_str(f.icon),
                        Some(_) | None => {}
                    }
                }
                out.push(s);
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

/// Finds `program` the way `execvp` would: as given if it contains a
/// slash, else in `$PATH`. Only executable files count.
#[cfg(target_os = "wasi")]
pub fn find_program(program: &str) -> Option<PathBuf> {
    Some(program.into())
}

/// As above.
#[cfg(not(target_os = "wasi"))]
pub fn find_program(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let ok = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let p = caelum_config::paths::expand_tilde(Path::new(program));
        return ok(&p).then_some(p);
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| ok(p))
}

/// The terminal Plasma runs `Terminal=true` apps in: `kdeglobals`'
/// `[General] TerminalApplication` (default `konsole`), with `-e`.
fn terminal_prefix() -> Vec<String> {
    let file = caelum_config::paths::config_home().join("kdeglobals");
    let configured = std::fs::read_to_string(file).ok().and_then(|t| {
        let mut in_general = false;
        t.lines().find_map(|l| {
            let l = l.trim();
            if l.starts_with('[') {
                in_general = l == "[General]";
                return None;
            }
            l.strip_prefix("TerminalApplication=")
                .filter(|_| in_general)
                .map(str::to_owned)
        })
    });
    let mut v = split_exec(configured.as_deref().unwrap_or("konsole")).unwrap_or_default();
    if v.is_empty() {
        v.push("konsole".into());
    }
    v.push("-e".into());
    v
}

/// The full command line for `entry` (or one of its actions), with field
/// codes expanded, a terminal around it if it asks for one, and the
/// program resolved to an absolute path (systemd does not search `$PATH`).
pub fn command(
    entry: &DesktopEntry,
    action: Option<&str>,
    uris: &[String],
) -> io::Result<Vec<String>> {
    let not_found = |what: &str| io::Error::new(io::ErrorKind::NotFound, what.to_owned());
    let (exec, icon) = match action {
        Some(a) => {
            let act = entry
                .actions
                .iter()
                .find(|x| x.id == a)
                .ok_or_else(|| not_found("no such action"))?;
            (
                act.exec.as_str(),
                if act.icon.is_empty() {
                    entry.icon.as_str()
                } else {
                    act.icon.as_str()
                },
            )
        }
        None => (entry.exec.as_str(), entry.icon.as_str()),
    };
    let args = split_exec(exec)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unbalanced quotes in Exec"))?;
    let location = entry.path.to_string_lossy();
    let mut argv = expand_fields(
        &args,
        &Fields {
            uris,
            icon,
            name: &entry.name,
            location: &location,
        },
    );
    if entry.terminal {
        let mut t = terminal_prefix();
        t.append(&mut argv);
        argv = t;
    }
    let program = argv.first().ok_or_else(|| not_found("empty Exec"))?;
    let resolved =
        find_program(program).ok_or_else(|| not_found(&format!("{program}: program not found")))?;
    argv[0] = resolved.to_string_lossy().into_owned();
    Ok(argv)
}

// ---------------------------------------------------------------------------
// The index

/// Every installed application, by desktop file id.
#[derive(Debug, Default)]
pub struct AppIndex {
    /// Sorted by id. `NoDisplay` and other-desktop entries are kept (for
    /// launching by id and window icons); see [`AppIndex::shown`].
    pub apps: Vec<Arc<DesktopEntry>>,
    by_id: HashMap<String, usize>,
    /// Whether a menu lists `apps[i]`.
    shown: Vec<bool>,
    /// Lowercased `StartupWMClass` and id stem → index, for window icons.
    by_app_id: HashMap<String, usize>,
}

/// `$XDG_DATA_HOME/applications`, then each `$XDG_DATA_DIRS/applications`.
pub fn application_dirs() -> Vec<PathBuf> {
    let mut v = vec![caelum_config::paths::data_home().join("applications")];
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    v.extend(
        dirs.split(':')
            .filter(|d| Path::new(d).is_absolute())
            .map(|d| Path::new(d).join("applications")),
    );
    v
}

/// Every `.desktop` file under `dir`, with its id (`kde4/a.desktop` → `kde4-a.desktop`).
fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>, depth: u32) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = e.path();
        let is_dir = e
            .file_type()
            .is_ok_and(|t| t.is_dir() || (t.is_symlink() && path.is_dir()));
        if is_dir {
            if depth < 8 {
                walk(&path, &format!("{prefix}{name}-"), out, depth + 1);
            }
        } else if name.ends_with(".desktop") {
            out.push((format!("{prefix}{name}"), path));
        }
    }
}

impl AppIndex {
    /// Scans `dirs` (earlier wins) and filters for a session whose
    /// `XDG_CURRENT_DESKTOP` is `desktops`. Blocking: a few milliseconds.
    pub fn load(dirs: &[PathBuf], desktops: &[String], locale: &Locale) -> AppIndex {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for d in dirs {
            let mut files = Vec::new();
            walk(d, "", &mut files, 0);
            for (id, path) in files {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(e) = DesktopEntry::load(&id, &path, locale)
                    && !e.hidden
                {
                    entries.push(e);
                }
            }
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let shown = entries
            .iter()
            .map(|e| {
                !e.no_display
                    && e.shown_in(desktops)
                    && e.url.is_none()
                    && e.try_exec
                        .as_deref()
                        .is_none_or(|t| find_program(t).is_some())
            })
            .collect();
        let apps: Vec<Arc<DesktopEntry>> = entries.into_iter().map(Arc::new).collect();
        let by_id = apps
            .iter()
            .enumerate()
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
        let mut by_app_id = HashMap::new();
        for (i, e) in apps.iter().enumerate() {
            by_app_id.entry(e.stem().to_lowercase()).or_insert(i);
        }
        for (i, e) in apps.iter().enumerate() {
            if let Some(c) = &e.startup_wm_class {
                by_app_id.entry(c.to_lowercase()).or_insert(i);
            }
        }
        AppIndex {
            apps,
            by_id,
            shown,
            by_app_id,
        }
    }

    pub fn get(&self, id: &str) -> Option<&Arc<DesktopEntry>> {
        self.by_id.get(id).map(|&i| &self.apps[i])
    }

    /// The entries a menu lists, in id order.
    pub fn shown(&self) -> impl Iterator<Item = &Arc<DesktopEntry>> {
        self.apps
            .iter()
            .zip(&self.shown)
            .filter(|(_, s)| **s)
            .map(|(a, _)| a)
    }

    pub fn is_shown(&self, id: &str) -> bool {
        self.by_id.get(id).is_some_and(|&i| self.shown[i])
    }

    /// The entry for a window's Wayland app id or X11 class: by id stem,
    /// then `StartupWMClass`, case-insensitively, then the last dotted
    /// part (`org.kde.dolphin` for `dolphin`).
    pub fn for_app_id(&self, app_id: &str) -> Option<&Arc<DesktopEntry>> {
        let k = app_id.to_lowercase();
        if let Some(&i) = self.by_app_id.get(&k) {
            return Some(&self.apps[i]);
        }
        self.apps.iter().find(|e| {
            e.stem()
                .rsplit('.')
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case(&k))
        })
    }
}

// ---------------------------------------------------------------------------
// Mime defaults

/// The desktop file id of the default application for `mime`, per the
/// mime-apps spec: in each of `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`,
/// `$XDG_DATA_HOME/applications`, `$XDG_DATA_DIRS/applications`, first the
/// desktop-specific `<desktop>-mimeapps.list` files, then `mimeapps.list`;
/// the first `[Default Applications]` entry that is installed wins, then
/// the first installed handler in `mimeinfo.cache`.
pub fn default_for(mime: &str, index: &AppIndex, desktops: &[String]) -> Option<String> {
    let mut dirs = vec![caelum_config::paths::config_home()];
    let cfg = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    dirs.extend(cfg.split(':').map(PathBuf::from));
    let apps = application_dirs();
    dirs.extend(apps.iter().cloned());
    let mut removed: HashSet<String> = HashSet::new();
    for d in &dirs {
        let names = desktops
            .iter()
            .map(|n| format!("{}-mimeapps.list", n.to_lowercase()))
            .chain(["mimeapps.list".to_owned()]);
        for n in names {
            let Ok(text) = std::fs::read_to_string(d.join(n)) else {
                continue;
            };
            let mut group = "";
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    group = line;
                    continue;
                }
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                if k.trim() != mime {
                    continue;
                }
                match group {
                    "[Default Applications]" => {
                        if let Some(id) = split_list(v)
                            .into_iter()
                            .find(|id| !removed.contains(id) && index.get(id).is_some())
                        {
                            return Some(id);
                        }
                    }
                    "[Removed Associations]" => removed.extend(split_list(v)),
                    _ => {}
                }
            }
        }
    }
    for d in &apps {
        let Ok(text) = std::fs::read_to_string(d.join("mimeinfo.cache")) else {
            continue;
        };
        for line in text.lines() {
            if let Some(v) = line.strip_prefix(mime).and_then(|r| r.strip_prefix('='))
                && let Some(id) = split_list(v)
                    .into_iter()
                    .find(|id| !removed.contains(id) && index.get(id).is_some())
            {
                return Some(id);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Launching

/// One launch.
#[derive(Clone, Debug, Default)]
pub struct Launch<'a> {
    /// A `[Desktop Action]` id, or `None` for the main `Exec`.
    pub action: Option<&'a str>,
    /// Files or URLs for `%f %F %u %U`.
    pub uris: &'a [String],
    /// An `xdg_activation_v1` token, passed as `XDG_ACTIVATION_TOKEN` (and
    /// `DESKTOP_STARTUP_ID` for X11 apps).
    pub token: Option<&'a str>,
}

/// KIO's unit-name escaping: keep `[A-Za-z0-9:_.]`, write the rest as `\xNN`.
pub fn escape_unit_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// 128 random bits as 32 hex digits (unit name suffix).
fn random_id() -> String {
    let mut b = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| io::Read::read_exact(&mut f, &mut b))
        .is_ok();
    if !ok {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        b = (t ^ ((std::process::id() as u128) << 64)).to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What [`launch`] asks systemd for: the unit name and its properties.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitRequest {
    pub unit: String,
    pub description: String,
    pub source_path: String,
    pub working_dir: String,
    pub environment: Vec<String>,
    pub argv: Vec<String>,
}

/// The environment the app gets: the shell's own (names systemd accepts),
/// plus the activation token.
fn environment(token: Option<&str>) -> Vec<String> {
    let mut env: Vec<String> = std::env::vars()
        .filter(|(k, _)| {
            !k.is_empty()
                && !k.as_bytes()[0].is_ascii_digit()
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && k != "XDG_ACTIVATION_TOKEN"
                && k != "DESKTOP_STARTUP_ID"
        })
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if let Some(t) = token {
        env.push(format!("XDG_ACTIVATION_TOKEN={t}"));
        env.push(format!("DESKTOP_STARTUP_ID={t}"));
    }
    env
}

/// Builds the transient unit for one launch (no I/O except resolving the
/// program in `$PATH`).
pub fn unit_request(entry: &DesktopEntry, l: &Launch) -> io::Result<UnitRequest> {
    let argv = command(entry, l.action, l.uris)?;
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let working_dir = entry
        .working_dir
        .as_deref()
        .map(|p| {
            caelum_config::paths::expand_tilde(Path::new(p))
                .to_string_lossy()
                .into_owned()
        })
        .filter(|p| Path::new(p).is_dir())
        .unwrap_or(home);
    Ok(UnitRequest {
        unit: format!(
            "app-{}@{}.service",
            escape_unit_name(entry.stem()),
            random_id()
        ),
        description: if entry.name.is_empty() {
            entry.stem().to_owned()
        } else {
            entry.name.clone()
        },
        source_path: entry.path.to_string_lossy().into_owned(),
        working_dir,
        environment: environment(l.token),
        argv,
    })
}

/// Asks systemd (the user manager on `bus`) to start `req` as a transient
/// service, with KIO's properties. Returns the job path.
#[cfg(not(target_os = "wasi"))]
pub async fn start_unit(bus: &zbus::Connection, req: &UnitRequest) -> zbus::Result<String> {
    use zbus::zvariant::{OwnedObjectPath, Value};
    // systemd expands `$` in ExecStart arguments; KIO doubles it.
    let args: Vec<String> = req.argv.iter().map(|a| a.replace('$', "$$")).collect();
    let exec: Vec<(String, Vec<String>, bool)> = vec![(req.argv[0].clone(), args, false)];
    let props: Vec<(&str, Value)> = vec![
        ("Type", Value::from("simple")),
        ("ExitType", Value::from("cgroup")),
        ("Slice", Value::from("app.slice")),
        ("Description", Value::from(req.description.as_str())),
        ("SourcePath", Value::from(req.source_path.as_str())),
        ("AddRef", Value::from(true)),
        ("Environment", Value::from(req.environment.clone())),
        ("WorkingDirectory", Value::from(req.working_dir.as_str())),
        ("ExecStart", Value::from(exec)),
    ];
    let aux: Vec<(&str, Vec<(&str, Value)>)> = Vec::new();
    let reply = bus
        .call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "StartTransientUnit",
            &(req.unit.as_str(), "fail", props, aux),
        )
        .await?;
    let job: OwnedObjectPath = reply.body().deserialize()?;
    Ok(job.to_string())
}

/// The session bus connection launches use: the shell's one connection
/// ([`crate::bus`]), driven by its bus thread.
#[cfg(not(target_os = "wasi"))]
async fn session_bus() -> zbus::Result<zbus::Connection> {
    crate::bus::connection(crate::bus::Bus::Session).await
}

/// Starts `entry` (blocking: a compositor and a D-Bus round trip; call it
/// off the UI thread). Uses a transient systemd service, and spawns the
/// process directly if the user manager cannot be reached.
///
/// Every launch, from the launcher, the desktop, a shortcut or a
/// notification, is announced as KIO's `ApplicationLauncherJob` announces
/// one: the compositor shows the application starting by the pointer
/// (KWin's startup feedback) and hands over an activation token (unless
/// the caller has one), so the new window may take focus.
pub fn launch(entry: &DesktopEntry, l: &Launch) -> io::Result<()> {
    #[cfg(target_os = "wasi")]
    {
        match &entry.url {
            Some(url) => crate::web::open_address(url),
            None => crate::web::launch_app(&entry.id, l.uris),
        }
        Ok(())
    }
    #[cfg(not(target_os = "wasi"))]
    launch_unit(entry, l)
}

#[cfg(not(target_os = "wasi"))]
fn launch_unit(entry: &DesktopEntry, l: &Launch) -> io::Result<()> {
    if let Some(url) = &entry.url {
        return open_uri(url);
    }
    let token = match l.token {
        Some(t) => Some(t.to_owned()),
        None => announce(entry),
    };
    let l = &Launch {
        token: token.as_deref(),
        ..l.clone()
    };
    let req = unit_request(entry, l)?;
    let started = async_io::block_on(async { start_unit(&session_bus().await?, &req).await });
    match started {
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!(
                "caelum-shell: systemd launch of {} failed ({e}); spawning directly",
                entry.id
            );
            spawn(&req)
        }
    }
}

/// Shows `entry` starting (`Request::StartupFeedback`) and asks the
/// compositor for an activation token (`Request::ActivationToken`). `None`
/// when no Caelum compositor answers; tests ask nothing.
#[cfg(not(target_os = "wasi"))]
fn announce(entry: &DesktopEntry) -> Option<String> {
    let mut c = compositor()?;
    let _ = c.request(&caelum_ipc::Request::StartupFeedback {
        app_id: feedback_id(entry, try_index().as_deref()),
    });
    token_from(&mut c)
}

/// A token that may activate a window (`Request::ActivationToken`), for
/// an application the shell hands focus to: a launch, a D-Bus runner's
/// match, a notification's action. `None` when no Caelum compositor
/// answers; tests ask none. Blocking: call it off the UI thread.
pub fn activation_token() -> Option<String> {
    #[cfg(not(target_os = "wasi"))]
    return token_from(&mut compositor()?);
    #[cfg(target_os = "wasi")]
    None
}

/// The compositor's control socket, with a short read timeout; none in
/// tests.
#[cfg(not(target_os = "wasi"))]
fn compositor() -> Option<caelum_ipc::Client> {
    if cfg!(test) {
        return None;
    }
    let c = caelum_ipc::Client::connect().ok()?;
    c.stream
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .ok()?;
    Some(c)
}

#[cfg(not(target_os = "wasi"))]
fn token_from(c: &mut caelum_ipc::Client) -> Option<String> {
    match c.request(&caelum_ipc::Request::ActivationToken) {
        Ok((true, Some(t))) if !t.is_empty() => Some(t),
        _ => None,
    }
}

/// The app id the launch feedback names, so the compositor finds the
/// desktop file (icon, `StartupNotify`) and the window that ends it: the
/// id stem of an installed application; for a launcher that is not one
/// (a copy on the desktop under another name), the installed application
/// its `StartupWMClass` matches (by id stem or `StartupWMClass`, as
/// [`AppIndex::for_app_id`] matches a window), else that class, else its
/// own stem.
pub fn feedback_id(entry: &DesktopEntry, index: Option<&AppIndex>) -> String {
    if let Some(idx) = index {
        if idx.get(&entry.id).is_some() {
            return entry.stem().to_owned();
        }
        if let Some(e) = entry
            .startup_wm_class
            .as_deref()
            .and_then(|c| idx.for_app_id(c))
        {
            return e.stem().to_owned();
        }
    }
    entry
        .startup_wm_class
        .clone()
        .unwrap_or_else(|| entry.stem().to_owned())
}

/// Runs `req` as a child in its own session, reaped by a short-lived thread.
#[cfg(not(target_os = "wasi"))]
pub fn spawn(req: &UnitRequest) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..])
        .current_dir(&req.working_dir)
        .env_clear()
        .stdin(std::process::Stdio::null());
    for kv in &req.environment {
        if let Some((k, v)) = kv.split_once('=') {
            cmd.env(k, v);
        }
    }
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    crate::thread::Builder::new()
        .name("caelum-reap".into())
        .spawn(move || child.wait())
        .map(|_| ())
}

/// Opens a file or URL with its default application: `inode/directory`
/// (and other schemes a file manager handles) through the mime defaults
/// and [`launch`]; anything else through `xdg-open`.
pub fn open_uri(uri: &str) -> io::Result<()> {
    #[cfg(target_os = "wasi")]
    {
        let path = uri_to_path(uri);
        let id = Some(uri)
            .filter(|u| u.starts_with("file://") || u.starts_with('/'))
            .and_then(|_| {
                let mime = crate::desktop_icons::mime::MimeDb::shared();
                let kind = if Path::new(&path).is_dir() { "inode/directory".to_owned() } else { mime.for_name(&path) };
                default_for(&kind, &index(), &desktop_names())
            });
        match id {
            Some(id) => crate::web::launch_app(&id, &[path]),
            None => crate::web::open_address(uri),
        }
        Ok(())
    }
    #[cfg(not(target_os = "wasi"))]
    open_uri_program(uri)
}

#[cfg(not(target_os = "wasi"))]
fn open_uri_program(uri: &str) -> io::Result<()> {
    let idx = index();
    let desktops = desktop_names();
    let is_dir = (uri.starts_with("file://") || uri.starts_with('/'))
        && Path::new(&uri_to_path(uri)).is_dir()
        || matches!(
            uri.split_once(':').map(|(s, _)| s),
            Some("trash" | "remote" | "recentlyused" | "smb" | "sftp" | "fish")
        );
    if is_dir
        && let Some(e) =
            default_for("inode/directory", &idx, &desktops).and_then(|id| idx.get(&id).cloned())
    {
        let uri = if uri.starts_with('/') {
            format!("file://{uri}")
        } else {
            uri.to_owned()
        };
        return launch(
            &e,
            &Launch {
                uris: &[uri],
                ..Launch::default()
            },
        );
    }
    let req = UnitRequest {
        unit: String::new(),
        description: String::new(),
        source_path: String::new(),
        working_dir: std::env::var("HOME").unwrap_or_else(|_| "/".into()),
        environment: environment(None),
        argv: vec![
            find_program("xdg-open")
                .map_or_else(|| "xdg-open".into(), |p| p.to_string_lossy().into_owned()),
            uri.to_owned(),
        ],
    };
    spawn(&req)
}

// ---------------------------------------------------------------------------
// The shared, watched index

type Listener = Box<dyn Fn(Arc<AppIndex>) + Send + Sync>;

struct Shared {
    desktops: Mutex<Vec<String>>,
    index: Mutex<Option<Arc<AppIndex>>>,
    /// Held while scanning, so callers racing at startup scan once.
    scanning: Mutex<()>,
    listeners: Mutex<Vec<Listener>>,
    watching: Mutex<bool>,
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| Shared {
        desktops: Mutex::new(Vec::new()),
        index: Mutex::new(None),
        scanning: Mutex::new(()),
        listeners: Mutex::new(Vec::new()),
        watching: Mutex::new(false),
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sets the desktop names entries are filtered by (`session.desktop_names`).
pub fn configure(desktop_names: &[String]) {
    *lock(&shared().desktops) = desktop_names.to_vec();
}

/// The session's desktop names: as configured, else `XDG_CURRENT_DESKTOP`.
pub fn desktop_names() -> Vec<String> {
    let d = lock(&shared().desktops).clone();
    if !d.is_empty() {
        return d;
    }
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn scan() -> AppIndex {
    AppIndex::load(&application_dirs(), &desktop_names(), &Locale::from_env())
}

/// The current index, scanning on first use (blocking, milliseconds; the
/// launcher calls it from a worker at startup).
pub fn index() -> Arc<AppIndex> {
    let s = shared();
    if let Some(i) = try_index() {
        return i;
    }
    let _one = lock(&s.scanning);
    if let Some(i) = try_index() {
        return i;
    }
    let fresh = Arc::new(scan());
    lock(&s.index).get_or_insert(fresh).clone()
}

/// The index if it has been loaded (the shell starts loading it at
/// startup), without blocking. For views.
pub fn try_index() -> Option<Arc<AppIndex>> {
    lock(&shared().index).clone()
}

/// Calls `f` with the new index whenever installed applications change,
/// from the watcher thread (started by the first subscriber).
pub fn subscribe(f: impl Fn(Arc<AppIndex>) + Send + Sync + 'static) {
    let s = shared();
    lock(&s.listeners).push(Box::new(f));
    let mut w = lock(&s.watching);
    if !*w {
        *w = true;
        crate::thread::Builder::new()
            .name("caelum-apps".into())
            .spawn(watch)
            .ok();
    }
}

/// Watches the application directories with inotify. Sleeps in `read`
/// until something changes, waits for 150 ms of quiet (a package manager
/// writes many files), rescans and tells the listeners.
#[cfg(target_os = "wasi")]
fn watch() {}

#[cfg(not(target_os = "wasi"))]
fn watch() {
    let Some(mut w) = Watcher::new() else { return };
    let dirs = application_dirs();
    w.add_tree(&dirs);
    loop {
        if !w.wait(None) {
            return;
        }
        while w.wait(Some(150)) {}
        w.add_tree(&dirs); // new subdirectories, or a directory that appeared
        let fresh = Arc::new(scan());
        *lock(&shared().index) = Some(fresh.clone());
        crate::icons::refresh();
        crate::desktop_icons::mime::refresh();
        for f in lock(&shared().listeners).iter() {
            f(fresh.clone());
        }
    }
}

/// A minimal inotify watcher over a set of directory trees.
#[cfg(not(target_os = "wasi"))]
struct Watcher {
    fd: i32,
    watched: HashSet<PathBuf>,
}

#[cfg(not(target_os = "wasi"))]
impl Watcher {
    fn new() -> Option<Watcher> {
        // SAFETY: plain syscall wrapper; the fd is owned by the Watcher.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        (fd >= 0).then(|| Watcher {
            fd,
            watched: HashSet::new(),
        })
    }

    /// Watches each existing directory of `dirs` and their subdirectories,
    /// and the nearest existing parent of a missing one (so it is noticed
    /// when created).
    fn add_tree(&mut self, dirs: &[PathBuf]) {
        for d in dirs {
            if d.is_dir() {
                self.add_recursive(d, 0);
            } else if let Some(p) = d.ancestors().skip(1).find(|p| p.is_dir()) {
                self.add(p);
            }
        }
    }

    fn add_recursive(&mut self, d: &Path, depth: u32) {
        self.add(d);
        if depth >= 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                self.add_recursive(&e.path(), depth + 1);
            }
        }
    }

    fn add(&mut self, d: &Path) {
        if self.watched.contains(d) {
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(d.as_os_str().as_bytes()) else {
            return;
        };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MODIFY
            | libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF;
        // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
        if unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) } >= 0 {
            self.watched.insert(d.to_owned());
        }
    }

    /// Blocks until events arrive (and drains them), or `timeout_ms`
    /// passes. Returns whether events arrived.
    fn wait(&mut self, timeout_ms: Option<i32>) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms.unwrap_or(-1)) };
            if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if r <= 0 {
                return false;
            }
            break;
        }
        let mut buf = [0u8; 8192];
        // SAFETY: reading into a buffer we own, within its length.
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
        n > 0
    }
}

#[cfg(not(target_os = "wasi"))]
impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: closing the fd this Watcher owns.
        unsafe { libc::close(self.fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn en_us() -> Locale {
        Locale::parse("en_US.UTF-8")
    }

    #[test]
    fn locale_ranks_follow_the_spec() {
        let l = Locale::parse("sr_YU.UTF-8@Latn");
        assert_eq!(l.rank("sr_YU@Latn"), Some(4));
        assert_eq!(l.rank("sr_YU"), Some(3));
        assert_eq!(l.rank("sr@Latn"), Some(2));
        assert_eq!(l.rank("sr"), Some(1));
        assert_eq!(l.rank("sr_BA"), None);
        assert_eq!(l.rank("de"), None);
        assert_eq!(Locale::parse("C.UTF-8").rank("en"), None);
    }

    #[test]
    fn parses_localized_keys_actions_and_lists() {
        let text = "\
[Desktop Entry]
Type=Application
Name=Files
Name[en_GB]=Files (GB)
Name[en]=Files (en)
Name[de]=Dateien
GenericName=File Manager
Comment[en_US]=Browse files
Keywords=folder;manager;semi\\;colon;
Exec=dolphin %u
Icon=system-file-manager
Categories=Qt;KDE;System;FileManager;
Actions=new-window;missing;
StartupWMClass=dolphin
[Desktop Action new-window]
Name=New Window
Name[en_US]=New Window (US)
Exec=dolphin --new-window
[Other Group]
Name=ignored
";
        let e = DesktopEntry::parse("org.kde.dolphin.desktop", Path::new("/x"), text, &en_us())
            .unwrap();
        assert_eq!(e.name, "Files (en)");
        assert_eq!(e.untranslated_name, "Files");
        assert_eq!(e.generic_name, "File Manager");
        assert_eq!(e.comment, "Browse files");
        assert_eq!(e.keywords, ["folder", "manager", "semi;colon"]);
        assert_eq!(e.categories, ["Qt", "KDE", "System", "FileManager"]);
        assert_eq!(e.actions.len(), 1);
        assert_eq!(e.actions[0].name, "New Window (US)");
        assert_eq!(e.stem(), "org.kde.dolphin");
        assert!(
            DesktopEntry::parse(
                "d.desktop",
                Path::new("/x"),
                "[Desktop Entry]\nType=Directory\nName=x\n",
                &en_us()
            )
            .is_none()
        );
    }

    #[test]
    fn show_in_rules() {
        let e = DesktopEntry {
            only_show_in: vec!["KDE".into()],
            ..Default::default()
        };
        assert!(e.shown_in(&["Caelum".into(), "KDE".into()]));
        assert!(!e.shown_in(&["GNOME".into()]));
        let e = DesktopEntry {
            not_show_in: vec!["KDE".into()],
            ..Default::default()
        };
        assert!(!e.shown_in(&["Caelum".into(), "KDE".into()]));
    }

    #[test]
    fn exec_quoting_and_field_codes() {
        let args = split_exec(r#"sh -c "echo \"\$HOME\" %f" --name=%c %U %i %%x %d"#).unwrap();
        assert_eq!(
            args,
            [
                "sh",
                "-c",
                "echo \"$HOME\" %f",
                "--name=%c",
                "%U",
                "%i",
                "%%x",
                "%d"
            ]
        );
        let uris = ["file:///tmp/a%20b".to_owned(), "https://x".to_owned()];
        let out = expand_fields(
            &args,
            &Fields {
                uris: &uris,
                icon: "ic",
                name: "App",
                location: "/l.desktop",
            },
        );
        assert_eq!(
            out,
            [
                "sh",
                "-c",
                "echo \"$HOME\" /tmp/a b",
                "--name=App",
                "file:///tmp/a%20b",
                "https://x",
                "--icon",
                "ic",
                "%x"
            ]
        );
        let none = expand_fields(&split_exec("app %F %u").unwrap(), &Fields::default());
        assert_eq!(none, ["app"]);
        assert!(split_exec("a \"b").is_none());
    }

    #[test]
    fn unit_names_escape_like_kio() {
        assert_eq!(escape_unit_name("org.kde.dolphin"), "org.kde.dolphin");
        assert_eq!(escape_unit_name("google-chrome"), "google\\x2dchrome");
        assert_eq!(random_id().len(), 32);
    }

    #[test]
    fn index_precedence_hidden_and_filters() {
        let root = caelum_config::paths::expand_tilde(Path::new("~/.cache/caelum-shell-tests"))
            .join(format!("apps-{}", std::process::id()));
        let (hi, lo) = (root.join("hi"), root.join("lo"));
        std::fs::create_dir_all(hi.join("sub")).unwrap();
        std::fs::create_dir_all(&lo).unwrap();
        let w = |p: PathBuf, s: &str| std::fs::write(p, s).unwrap();
        w(
            hi.join("a.desktop"),
            "[Desktop Entry]\nType=Application\nName=A high\nExec=true\n",
        );
        w(
            lo.join("a.desktop"),
            "[Desktop Entry]\nType=Application\nName=A low\nExec=true\n",
        );
        w(
            hi.join("b.desktop"),
            "[Desktop Entry]\nType=Application\nName=B\nExec=true\nHidden=true\n",
        );
        w(
            lo.join("b.desktop"),
            "[Desktop Entry]\nType=Application\nName=B low\nExec=true\n",
        );
        w(
            hi.join("sub/c.desktop"),
            "[Desktop Entry]\nType=Application\nName=C\nExec=true\nNoDisplay=true\n",
        );
        w(
            lo.join("d.desktop"),
            "[Desktop Entry]\nType=Application\nName=D\nExec=true\nTryExec=caelum-no-such-program\n",
        );
        w(
            lo.join("e.desktop"),
            "[Desktop Entry]\nType=Application\nName=E\nExec=true\nOnlyShowIn=GNOME;\n",
        );
        let idx = AppIndex::load(&[hi, lo], &["Caelum".into(), "KDE".into()], &en_us());
        assert_eq!(
            idx.get("a.desktop").map(|e| e.name.as_str()),
            Some("A high")
        );
        assert!(
            idx.get("b.desktop").is_none(),
            "Hidden in the higher directory deletes the id"
        );
        assert!(idx.get("sub-c.desktop").is_some() && !idx.is_shown("sub-c.desktop"));
        assert!(!idx.is_shown("d.desktop") && !idx.is_shown("e.desktop"));
        assert_eq!(
            idx.shown().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["a.desktop"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launch_feedback_names_the_installed_application() {
        let root = caelum_config::paths::expand_tilde(Path::new("~/.cache/caelum-shell-tests"))
            .join(format!("feedback-{}", std::process::id()));
        let (apps, desk) = (root.join("apps"), root.join("Desktop"));
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&desk).unwrap();
        let w = |p: PathBuf, s: &str| std::fs::write(p, s).unwrap();
        let entry =
            |class: &str| format!("[Desktop Entry]\nType=Application\nName=R\nExec=true\n{class}");
        w(
            apps.join("rashevsky.desktop"),
            &entry("StartupWMClass=rashevsky-desktop\n"),
        );
        w(apps.join("org.kde.konsole.desktop"), &entry(""));
        let idx = AppIndex::load(&[apps], &["KDE".into()], &en_us());
        let on_desktop = |name: &str, text: &str| {
            let p = desk.join(name);
            w(p.clone(), text);
            DesktopEntry::load(name, &p, &en_us()).unwrap()
        };
        let installed = idx.get("org.kde.konsole.desktop").unwrap();
        assert_eq!(feedback_id(installed, Some(&idx)), "org.kde.konsole");
        // The user's desktop copy under another name: the installed one
        // its StartupWMClass matches.
        let copy = on_desktop(
            "Rashevsky.desktop",
            &entry("StartupWMClass=Rashevsky-desktop\n"),
        );
        assert_eq!(feedback_id(&copy, Some(&idx)), "rashevsky");
        // A copy under the installed name.
        let same = on_desktop("org.kde.konsole.desktop", &entry(""));
        assert_eq!(feedback_id(&same, Some(&idx)), "org.kde.konsole");
        // Not installed at all: its class, else its name.
        let lone = on_desktop("Lumen.desktop", &entry("StartupWMClass=lumen\n"));
        assert_eq!(feedback_id(&lone, Some(&idx)), "lumen");
        let bare = on_desktop("OpenTTD.desktop", &entry(""));
        assert_eq!(feedback_id(&bare, Some(&idx)), "OpenTTD");
        assert_eq!(
            feedback_id(&copy, None),
            "Rashevsky-desktop",
            "index not loaded yet"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn start_unit_sends_kio_properties_to_systemd() {
        use crate::test_support::{BOUND, bounded};
        use futures_lite::StreamExt;
        use zbus::connection::Builder;
        use zbus::zvariant::{OwnedObjectPath, OwnedValue};
        type Props = Vec<(String, OwnedValue)>;
        // A fake user manager on one end of a socket pair: nothing reaches
        // the real systemd.
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        // The client calls only once the fake's message stream exists: the
        // connection reads from the socket as soon as it is built, and drops
        // a message no stream is listening for. A call read before the
        // stream existed was lost, and both ends then waited for ever.
        let (listening, ready) = std::sync::mpsc::channel();
        let server = crate::thread::spawn(move || {
            bounded(async move {
                let conn = Builder::async_io_unix_stream(a)
                    .server(zbus::Guid::generate())?
                    .p2p()
                    .build()
                    .await?;
                let mut stream = zbus::MessageStream::from(&conn);
                let _ = listening.send(());
                while let Some(msg) = stream.next().await {
                    let msg = msg?;
                    let h = msg.header();
                    if h.member()
                        .is_some_and(|m| m.as_str() == "StartTransientUnit")
                    {
                        let (name, mode, props, aux): (
                            String,
                            String,
                            Props,
                            Vec<(String, Props)>,
                        ) = msg.body().deserialize()?;
                        conn.reply(
                            &h,
                            &OwnedObjectPath::try_from("/org/freedesktop/systemd1/job/7")?,
                        )
                        .await?;
                        let props: HashMap<String, String> = props
                            .into_iter()
                            .map(|(k, v)| (k, format!("{}", *v)))
                            .collect();
                        return Ok::<_, zbus::Error>((name, mode, props, aux.len()));
                    }
                }
                Err(zbus::Error::Failure("no call".into()))
            })
        });
        let client = bounded(Builder::async_io_unix_stream(b).p2p().build()).unwrap();
        ready
            .recv_timeout(BOUND)
            .expect("the fake user manager listens");
        let req = UnitRequest {
            unit: "app-org.kde.dolphin@0123.service".into(),
            description: "Dolphin".into(),
            source_path: "/usr/share/applications/org.kde.dolphin.desktop".into(),
            working_dir: "/home/x".into(),
            environment: vec!["A=1".into()],
            argv: vec!["/usr/bin/dolphin".into(), "a$b".into()],
        };
        let job = bounded(start_unit(&client, &req)).unwrap();
        assert_eq!(job, "/org/freedesktop/systemd1/job/7");
        let (name, mode, props, aux) = server.join().unwrap().unwrap();
        assert_eq!(
            (name.as_str(), mode.as_str(), aux),
            ("app-org.kde.dolphin@0123.service", "fail", 0)
        );
        assert_eq!(props["Type"], "\"simple\"");
        assert_eq!(props["ExitType"], "\"cgroup\"");
        assert_eq!(props["Slice"], "\"app.slice\"");
        assert_eq!(props["AddRef"], "true");
        assert!(props["Environment"].contains("\"A=1\""));
        let exec = &props["ExecStart"];
        assert!(
            exec.contains("\"/usr/bin/dolphin\"")
                && exec.contains("\"a$$b\"")
                && exec.contains("false"),
            "{exec}"
        );
    }

    /// The real application directories: prints the scan cost and checks
    /// the user's file manager default (`--nocapture`).
    #[test]
    fn real_index_scan() {
        let dirs = application_dirs();
        let t0 = std::time::Instant::now();
        let idx = AppIndex::load(&dirs, &["Caelum".into(), "KDE".into()], &Locale::from_env());
        let took = t0.elapsed();
        let t0 = std::time::Instant::now();
        let fm = default_for("inode/directory", &idx, &["Caelum".into(), "KDE".into()]);
        let mime = t0.elapsed();
        eprintln!(
            "apps: {} entries ({} shown) in {took:?}; inode/directory → {fm:?} in {mime:?}",
            idx.apps.len(),
            idx.shown().count()
        );
        if let Some(d) = idx.get("org.kde.dolphin.desktop") {
            assert!(idx.is_shown(&d.id));
            assert_eq!(
                idx.for_app_id("org.kde.dolphin").map(|e| e.id.as_str()),
                Some("org.kde.dolphin.desktop")
            );
            let argv = command(d, None, &["file:///home".into()]).unwrap();
            assert!(
                argv[0].ends_with("/dolphin") && argv.last().is_some_and(|a| a == "file:///home"),
                "{argv:?}"
            );
        }
    }
}
