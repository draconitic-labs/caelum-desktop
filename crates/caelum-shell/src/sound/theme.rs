//! Sound theme lookup: the freedesktop Sound Theme spec as libcanberra 0.30
//! implements it (`sound-theme-spec.c`), so a name resolves to the same file
//! Plasma's sounds play.
//!
//! The theme's data directories come from its `index.theme`
//! (`Directories`, each with an `OutputProfile`), then its `Inherits`,
//! depth first, then `freedesktop` if not loaded yet. For each directory
//! of the `stereo` profile, each base directory (`$XDG_DATA_HOME`, then
//! `$XDG_DATA_DIRS`) is tried with the full locale, the locale cut at `@`,
//! cut at `_`, `C` and none, each with the suffixes `.disabled`, `.oga`,
//! `.ogg`, `.wav`; then the name is cut at its last `-` and the locales run
//! again, all before the next directory. Then the theme without a
//! directory, then unthemed `sounds/<name>`.

use std::path::{Path, PathBuf};

const FALLBACK: &str = "freedesktop";
const PROFILE: &str = "stereo";
/// libcanberra's `N_THEME_DIR_MAX`: a bound on `Inherits` chains.
const MAX_THEMES: usize = 8;
const SUFFIXES: [&str; 4] = [".disabled", ".oga", ".ogg", ".wav"];

/// Where to look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    /// `$XDG_DATA_HOME` first, then `$XDG_DATA_DIRS`.
    pub data: Vec<PathBuf>,
    /// The messages locale (`LC_ALL`, `LC_MESSAGES`, `LANG`), else `C`.
    pub locale: String,
}

impl Dirs {
    pub fn from_env() -> Dirs {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let home = var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".local/share")));
        let dirs = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        let data = home
            .into_iter()
            .chain(
                dirs.split(':')
                    .filter(|d| d.starts_with('/'))
                    .map(PathBuf::from),
            )
            .collect();
        let locale = var("LC_ALL")
            .or_else(|| var("LC_MESSAGES"))
            .or_else(|| var("LANG"))
            .unwrap_or_else(|| "C".into());
        Dirs { data, locale }
    }
}

/// What a lookup found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    File(PathBuf),
    /// A `<name>.disabled` file: the theme silences this sound.
    Disabled,
    NotFound,
}

struct DataDir {
    theme: String,
    dir: String,
    profile: Option<String>,
}

#[derive(Default)]
struct Theme {
    name: String,
    dirs: Vec<DataDir>,
    loaded: usize,
    has_fallback: bool,
}

/// The file `name` resolves to in `theme`.
pub fn lookup(d: &Dirs, theme: &str, name: &str) -> Found {
    let loaded =
        load(d, theme).or_else(|| (theme != FALLBACK).then(|| load(d, FALLBACK)).flatten());
    if let Some(t) = &loaded {
        let found = in_theme(d, Some(t), name);
        if found != Found::NotFound {
            return found;
        }
    }
    in_theme(d, None, name)
}

fn load(d: &Dirs, name: &str) -> Option<Theme> {
    let mut t = Theme {
        name: name.to_owned(),
        ..Theme::default()
    };
    load_dir(d, &mut t, name)?;
    if !t.has_fallback {
        let _ = load_dir(d, &mut t, FALLBACK);
    }
    Some(t)
}

/// Reads `sounds/<name>/index.theme` from the first base directory that
/// has it, and its `Inherits` after it.
fn load_dir(d: &Dirs, t: &mut Theme, name: &str) -> Option<()> {
    if t.loaded >= MAX_THEMES {
        return None;
    }
    if name == FALLBACK {
        t.has_fallback = true;
    }
    let text = d.data.iter().find_map(|b| {
        std::fs::read_to_string(b.join("sounds").join(name).join("index.theme")).ok()
    })?;
    let mut inherits = None;
    let mut section: Option<String> = None;
    for line in text.lines() {
        let line = line
            .split('#')
            .next()
            .unwrap_or("")
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        if line == "[Sound Theme]" {
            section = None;
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = Some(s.to_owned());
            continue;
        }
        match &section {
            None => {
                if let Some(v) = line.strip_prefix("Inherits=") {
                    inherits = Some(v.to_owned());
                } else if let Some(v) = line.strip_prefix("Directories=") {
                    for dir in v.split([',', ' ']).filter(|s| !s.is_empty()) {
                        if !t.dirs.iter().any(|x| x.theme == name && x.dir == dir) {
                            t.dirs.push(DataDir {
                                theme: name.to_owned(),
                                dir: dir.to_owned(),
                                profile: None,
                            });
                        }
                    }
                }
            }
            Some(dir) => {
                if let Some(v) = line.strip_prefix("OutputProfile=")
                    && let Some(x) = t.dirs.iter_mut().find(|x| x.theme == name && &x.dir == dir)
                    && x.profile.is_none()
                {
                    x.profile = Some(v.to_owned());
                }
            }
        }
    }
    t.loaded += 1;
    for parent in inherits
        .iter()
        .flat_map(|i| i.split([',', ' ']))
        .filter(|s| !s.is_empty())
    {
        load_dir(d, t, parent)?;
    }
    Some(())
}

/// The theme's directories of the profile (falling back to `stereo`, which
/// is the profile here), then the theme without a directory; with no theme,
/// unthemed files.
fn in_theme(d: &Dirs, t: Option<&Theme>, name: &str) -> Found {
    if let Some(t) = t {
        for dd in t
            .dirs
            .iter()
            .filter(|x| x.profile.as_deref().is_none_or(|p| p == PROFILE))
        {
            let found = in_subdir(d, Some(&dd.theme), name, Some(&dd.dir));
            if found != Found::NotFound {
                return found;
            }
        }
    }
    in_subdir(d, t.map(|t| t.name.as_str()), name, None)
}

fn in_subdir(d: &Dirs, theme: Option<&str>, name: &str, sub: Option<&str>) -> Found {
    for base in &d.data {
        let mut dir = base.join("sounds");
        dir.extend(theme);
        dir.extend(sub);
        // Not in libcanberra: a missing directory answers every candidate
        // under it at once (same result, one stat instead of dozens).
        if !dir.is_dir() {
            continue;
        }
        let found = for_name(&dir, name, &d.locale);
        if found != Found::NotFound {
            return found;
        }
    }
    Found::NotFound
}

/// The name, then the name cut at each `-` from the right.
fn for_name(dir: &Path, name: &str, locale: &str) -> Found {
    let mut n = name;
    loop {
        let found = for_locale(dir, n, locale);
        if found != Found::NotFound {
            return found;
        }
        match n.rfind('-') {
            Some(i) if i > 0 => n = &n[..i],
            _ => return Found::NotFound,
        }
    }
}

fn for_locale(dir: &Path, name: &str, locale: &str) -> Found {
    let mut tried: Vec<Option<&str>> = vec![Some(locale)];
    if let Some(i) = locale.find('@') {
        tried.push(Some(&locale[..i]));
    }
    if let Some(i) = locale.find('_') {
        tried.push(Some(&locale[..i]));
    }
    if locale != "C" {
        tried.push(Some("C"));
    }
    tried.push(None);
    for l in tried {
        let found = in_locale(dir, name, l);
        if found != Found::NotFound {
            return found;
        }
    }
    Found::NotFound
}

fn in_locale(dir: &Path, name: &str, locale: Option<&str>) -> Found {
    let base = match locale {
        Some(l) => dir.join(l),
        None => dir.to_path_buf(),
    };
    for suffix in SUFFIXES {
        let p = base.join(format!("{name}{suffix}"));
        if suffix == ".disabled" {
            if p.exists() {
                return Found::Disabled;
            }
        } else if p.is_file() {
            return Found::File(p);
        }
    }
    Found::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(tag: &str) -> Tree {
            let root = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                .join(".cache/caelum-test")
                .join(format!("sound-theme-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Tree(root)
        }
        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
        fn dirs(&self, locale: &str) -> Dirs {
            Dirs {
                data: vec![self.0.join("home"), self.0.join("usr")],
                locale: locale.into(),
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const OCEAN: &str =
        "[Sound Theme]\nName=Ocean\nDirectories=stereo\n\n[stereo]\nOutputProfile=stereo\n";
    const FREEDESKTOP: &str =
        "[Sound Theme]\nName=Default\nDirectories=stereo\n\n[stereo]\nOutputProfile=stereo\n";

    #[test]
    fn ocean_then_freedesktop_and_name_cuts_before_the_next_theme() {
        let t = Tree::new("order");
        t.file("usr/sounds/ocean/index.theme", OCEAN);
        t.file("usr/sounds/freedesktop/index.theme", FREEDESKTOP);
        let vol = t.file("usr/sounds/ocean/stereo/audio-volume-change.oga", "x");
        let warn = t.file("usr/sounds/ocean/stereo/dialog-warning.oga", "x");
        t.file("usr/sounds/freedesktop/stereo/dialog-warning-auth.oga", "x");
        let bell = t.file("usr/sounds/freedesktop/stereo/bell.oga", "x");
        let d = t.dirs("en_US.UTF-8");
        assert_eq!(lookup(&d, "ocean", "audio-volume-change"), Found::File(vol));
        // libcanberra cuts the name inside Ocean before trying freedesktop.
        assert_eq!(
            lookup(&d, "ocean", "dialog-warning-auth"),
            Found::File(warn)
        );
        // Not in Ocean at all: the fallback theme.
        assert_eq!(lookup(&d, "ocean", "bell"), Found::File(bell.clone()));
        // A missing theme falls back to freedesktop.
        assert_eq!(lookup(&d, "nonexistent", "bell"), Found::File(bell));
        assert_eq!(lookup(&d, "ocean", "no-such-sound"), Found::NotFound);
    }

    #[test]
    fn user_files_locales_disabled_and_inherits() {
        let t = Tree::new("user");
        t.file("usr/sounds/ocean/index.theme", OCEAN);
        t.file("usr/sounds/freedesktop/index.theme", FREEDESKTOP);
        t.file(
            "home/sounds/mine/index.theme",
            "[Sound Theme]\nInherits=ocean\nDirectories=stereo\n[stereo]\nOutputProfile=stereo\n",
        );
        t.file("usr/sounds/ocean/stereo/bell.oga", "x");
        let de = t.file("usr/sounds/ocean/stereo/de/bell.oga", "x");
        let mine = t.file("home/sounds/mine/stereo/message.ogg", "x");
        t.file("usr/sounds/ocean/stereo/message.oga", "x");
        t.file("home/sounds/mine/stereo/dialog-error.disabled", "");
        t.file("usr/sounds/ocean/stereo/dialog-error.oga", "x");
        // `de_DE@euro` → `de_DE` → `de`.
        assert_eq!(
            lookup(&t.dirs("de_DE@euro"), "ocean", "bell"),
            Found::File(de)
        );
        assert_eq!(lookup(&t.dirs("C"), "mine", "message"), Found::File(mine));
        assert_eq!(
            lookup(&t.dirs("C"), "mine", "dialog-error"),
            Found::Disabled
        );
        // Inherited: Ocean's file through `mine`.
        assert!(
            matches!(lookup(&t.dirs("C"), "mine", "bell"), Found::File(p) if p.ends_with("ocean/stereo/bell.oga"))
        );
        // Unthemed last.
        let plain = t.file("usr/sounds/chime.wav", "x");
        assert_eq!(lookup(&t.dirs("C"), "ocean", "chime"), Found::File(plain));
    }

    #[test]
    fn the_installed_ocean_theme_has_the_sounds_plasma_plays() {
        let d = Dirs {
            data: vec![PathBuf::from("/usr/share")],
            locale: "en_US.UTF-8".into(),
        };
        if !Path::new("/usr/share/sounds/ocean/index.theme").exists() {
            return;
        }
        for (name, file) in [
            (
                "audio-volume-change",
                "ocean/stereo/audio-volume-change.oga",
            ),
            ("bell", "ocean/stereo/bell.oga"),
            (
                "dialog-warning-auth",
                "ocean/stereo/dialog-warning-auth.oga",
            ),
            ("dialog-information", "ocean/stereo/dialog-information.oga"),
        ] {
            assert!(
                matches!(lookup(&d, "ocean", name), Found::File(p) if p.ends_with(file)),
                "{name}"
            );
        }
    }
}
