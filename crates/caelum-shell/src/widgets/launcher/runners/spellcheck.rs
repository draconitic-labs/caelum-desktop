//! Spell Checker (kdeplasma-addons `runners/spellchecker`) over Sonnet's
//! Hunspell backend, through the installed libhunspell: the runner's
//! trigger word and settings from `krunnerrc`, Sonnet's default language
//! (`KDE/Sonnet.conf`, else the locale's, else `en_US`) and its
//! dictionary search (`hunspellclient.cpp`), the personal word list
//! `~/.hunspell_<lang>` as `HunspellDict` reads it.
//!
//! One deliberate difference: when the default dictionary has nothing to
//! say the runner tries the others through the default speller and
//! leaves it on the last one tried (upstream "No need to reset the
//! default language"), so later queries check another language until
//! Plasma restarts. Caelum goes back to the default.

use super::worker::{Lib, Reply, Worker};
use super::{Match, Run, RunnerInfo, cr, rank};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::SPELLCHECK,
    name: "Spell Checker",
    unique: false,
    weak: false,
};

/// `krunnerrc` `[Runners][krunner_spellcheck]`, as `reloadConfiguration`
/// reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// The trigger word and a space (`m_triggerWord`).
    trigger: String,
    require: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            trigger: "spell ".into(),
            require: true,
        }
    }
}

impl Config {
    pub fn load() -> Config {
        Config::from_entries(&super::krunnerrc("krunner_spellcheck"))
    }

    /// The example queries of its syntax: the trigger word, and the bare
    /// term when no trigger word is required.
    pub fn examples(&self) -> Vec<String> {
        let mut v = vec![format!("{}:q:", self.trigger)];
        if !self.require {
            v.push(":q:".into());
        }
        v
    }

    fn from_entries(e: &HashMap<String, String>) -> Config {
        let mut trigger = e.get("trigger").cloned().unwrap_or_else(|| "spell".into());
        let require = super::kconfig_bool(e.get("requireTriggerWord").map(String::as_str), true)
            && !trigger.is_empty();
        trigger.push(' ');
        Config { trigger, require }
    }

    /// `RunnerManager`'s gate (the trigger word's match regex and length
    /// plus two letters, or two letters) and the start of `match`: the
    /// text to check, or `None`.
    fn text<'a>(&self, q: &'a str) -> Option<&'a str> {
        if !self.require {
            return (super::letters(q) >= 2).then_some(q);
        }
        if super::letters(q) < super::letters(&self.trigger) + 2 {
            return None;
        }
        Some(q.strip_prefix(self.trigger.as_str())?.trim())
    }
}

type Handle = *mut c_void;

struct Api {
    create: unsafe extern "C" fn(*const c_char, *const c_char) -> Handle,
    encoding: unsafe extern "C" fn(Handle) -> *const c_char,
    spell: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
    suggest: unsafe extern "C" fn(Handle, *mut *mut *mut c_char, *const c_char) -> c_int,
    free_list: unsafe extern "C" fn(Handle, *mut *mut *mut c_char, c_int),
    add: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
    add_with_affix: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    remove: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
}

impl Api {
    fn open() -> Option<Api> {
        let lib = Lib::open("libhunspell-1.7.so.0")?;
        // SAFETY: the types match hunspell.h (1.7).
        let api = unsafe {
            Api {
                create: lib.get("Hunspell_create")?,
                encoding: lib.get("Hunspell_get_dic_encoding")?,
                spell: lib.get("Hunspell_spell")?,
                suggest: lib.get("Hunspell_suggest")?,
                free_list: lib.get("Hunspell_free_list")?,
                add: lib.get("Hunspell_add")?,
                add_with_affix: lib.get("Hunspell_add_with_affix")?,
                remove: lib.get("Hunspell_remove")?,
            }
        };
        Some(api)
    }
}

/// A loaded dictionary and its encoding (`HunspellDict`'s codec: Latin-1
/// or else UTF-8).
#[derive(Clone, Copy)]
struct Dict {
    h: Handle,
    latin1: bool,
}

impl Dict {
    fn encode(&self, s: &str) -> Option<CString> {
        let bytes = if self.latin1 {
            s.chars()
                .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
                .collect()
        } else {
            s.as_bytes().to_vec()
        };
        CString::new(bytes).ok()
    }

    fn decode(&self, b: &[u8]) -> String {
        if self.latin1 {
            b.iter().map(|&c| char::from(c)).collect()
        } else {
            String::from_utf8_lossy(b).into_owned()
        }
    }
}

/// `QFileInfo::baseName`: the file name up to its first dot.
fn base_name(p: &Path) -> Option<String> {
    let n = p.file_name()?.to_str()?;
    Some(n.split('.').next().unwrap_or(n).to_owned())
}

/// `QVersionNumber::fromString`'s leading numbers.
fn version(s: &str) -> Vec<u64> {
    let mut v = Vec::new();
    for part in s.split('.') {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        let Ok(n) = digits.parse() else { break };
        v.push(n);
        if digits.len() != part.len() {
            break;
        }
    }
    v
}

/// The dictionaries Sonnet's Hunspell client finds, in its search order:
/// `language → directory` and `alias → language` (dictionaries that are
/// symlinks to another language's).
#[derive(Debug, Default, PartialEq)]
struct Dictionaries {
    paths: BTreeMap<String, PathBuf>,
    aliases: BTreeMap<String, String>,
}

impl Dictionaries {
    /// `HunspellClient::HunspellClient` over `data_dirs` (the generic data
    /// locations, user's first).
    fn scan(data_dirs: &[PathBuf]) -> Dictionaries {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut add = |p: PathBuf| {
            if p.exists() {
                let mut subs: Vec<PathBuf> = std::fs::read_dir(&p)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|s| s.is_dir())
                    .collect();
                subs.sort();
                dirs.push(p);
                dirs.extend(subs);
            }
        };
        for d in data_dirs {
            add(d.join("hunspell"));
        }
        for p in [
            "/System/Library/Spelling",
            "/usr/share/hunspell/",
            "/usr/share/myspell/",
        ] {
            add(PathBuf::from(p));
        }
        for p in flatpak_sources(data_dirs) {
            add(p);
        }
        let mut out = Dictionaries::default();
        for d in dirs {
            let mut affs: Vec<PathBuf> = std::fs::read_dir(&d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "aff") && p.is_file())
                .collect();
            affs.sort();
            for aff in affs {
                let (Some(language), Ok(real)) = (base_name(&aff), aff.canonicalize()) else {
                    continue;
                };
                let dir = real.parent().map(Path::to_path_buf).unwrap_or_default();
                if aff.is_symlink() {
                    let alias = base_name(&real).unwrap_or_default();
                    if alias != language {
                        out.aliases.insert(language.clone(), alias.clone());
                        if !out.paths.contains_key(&language) {
                            out.paths.insert(alias, dir);
                        }
                        continue;
                    }
                }
                out.paths.insert(language, dir);
            }
        }
        out
    }

    /// `Loader::languages()`: every code, sorted.
    fn languages(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .paths
            .keys()
            .chain(self.aliases.keys())
            .cloned()
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

/// The newest KDE platform locale runtime's dictionaries
/// (`flatpakSources`).
fn flatpak_sources(data_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from(
        "/var/lib/flatpak/runtime/org.kde.Platform.Locale/",
    )];
    if let Some(p) = data_dirs
        .iter()
        .map(|d| d.join("flatpak/runtime/org.kde.Platform.Locale"))
        .find(|p| p.is_dir())
    {
        roots.push(p);
    }
    let subdirs = |p: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|s| s.is_dir())
            .collect();
        v.sort();
        v
    };
    let mut versioned: BTreeMap<Vec<u64>, PathBuf> = BTreeMap::new();
    for root in roots {
        for arch in subdirs(&root) {
            for ver in subdirs(&arch) {
                let files = ver.join("active/files/");
                if files.exists() {
                    let name = ver.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    versioned.insert(version(name), files);
                }
            }
        }
    }
    let Some((_, latest)) = versioned.into_iter().next_back() else {
        return Vec::new();
    };
    subdirs(&latest)
        .into_iter()
        .flat_map(|parent| subdirs(&parent.join("share")))
        .map(|lang| lang.join("hunspell/"))
        .collect()
}

/// `QLocale::system().name()`: the messages locale, `C` for none.
fn locale_name() -> String {
    let v = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let name = v.split(['.', '@']).next().unwrap_or("");
    if name.is_empty() || name == "POSIX" {
        "C".into()
    } else {
        name.into()
    }
}

/// Sonnet's `defaultLanguage`: `~/.config/KDE/Sonnet.conf`, else the
/// locale's.
fn default_language() -> String {
    let file = caelum_config::paths::config_home().join("KDE/Sonnet.conf");
    let mut general = true;
    std::fs::read_to_string(file)
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                let l = l.trim();
                if l.starts_with('[') {
                    general = l == "[General]";
                    return None;
                }
                let (k, v) = l.split_once('=')?;
                (general && k.trim() == "defaultLanguage").then(|| v.trim().to_owned())
            })
        })
        .unwrap_or_else(locale_name)
}

/// Sonnet's loader with the Hunspell client.
struct Sonnet {
    api: Option<Api>,
    dicts: Dictionaries,
    /// Codes known, sorted (`m_availableLangCodes`).
    codes: Vec<String>,
    default: String,
    /// Loaded dictionaries by file language (`m_hunspellCache`).
    loaded: HashMap<String, Dict>,
    /// Languages whose personal list was applied.
    personal: Vec<String>,
}

// SAFETY: the Hunspell handles are only used on the runner's thread.
unsafe impl Send for Sonnet {}

impl Sonnet {
    fn load() -> Sonnet {
        let mut data = vec![caelum_config::paths::data_home()];
        data.extend(
            std::env::var("XDG_DATA_DIRS")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/usr/local/share:/usr/share".into())
                .split(':')
                .filter(|d| Path::new(d).is_absolute())
                .map(PathBuf::from),
        );
        let dicts = Dictionaries::scan(&data);
        Sonnet {
            api: Api::open(),
            codes: dicts.languages(),
            dicts,
            default: default_language(),
            loaded: HashMap::new(),
            personal: Vec::new(),
        }
    }

    /// `Loader::createSpeller`: the language a speller for `lang` (empty:
    /// the default) checks in, if there is a dictionary for it.
    fn resolve(&self, lang: &str) -> Option<String> {
        let plang = if lang.is_empty() { &self.default } else { lang };
        if self.codes.iter().any(|c| c == plang) {
            Some(plang.to_owned())
        } else if lang.is_empty() || lang == "C" {
            self.resolve("en_US")
        } else {
            None
        }
    }

    /// `HunspellClient::createSpeller` and `HunspellDict`'s constructor.
    fn dict(&mut self, lang: &str) -> Option<Dict> {
        let api = self.api.as_ref()?;
        let file = self
            .dicts
            .aliases
            .get(lang)
            .cloned()
            .unwrap_or_else(|| lang.to_owned());
        let d = match self.loaded.get(&file) {
            Some(d) => *d,
            None => {
                let dir = self.dicts.paths.get(&file)?;
                let (aff, dic) = (
                    dir.join(format!("{file}.aff")),
                    dir.join(format!("{file}.dic")),
                );
                if !aff.exists() || !dic.exists() {
                    return None;
                }
                let aff = CString::new(aff.into_os_string().into_encoded_bytes()).ok()?;
                let dic = CString::new(dic.into_os_string().into_encoded_bytes()).ok()?;
                // SAFETY: valid paths; the handle lives for the process.
                let h = unsafe { (api.create)(aff.as_ptr(), dic.as_ptr()) };
                if h.is_null() {
                    return None;
                }
                // SAFETY: a live handle; its encoding string is its own.
                let enc = unsafe { CStr::from_ptr((api.encoding)(h)) }
                    .to_string_lossy()
                    .to_uppercase()
                    .replace('-', "");
                let d = Dict {
                    h,
                    latin1: matches!(enc.as_str(), "ISO88591" | "LATIN1"),
                };
                self.loaded.insert(file, d);
                d
            }
        };
        if !self.personal.iter().any(|p| p == lang) {
            self.personal.push(lang.to_owned());
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            let path = home.join(format!(".hunspell_{lang}"));
            for word in std::fs::read_to_string(path).unwrap_or_default().lines() {
                if word.is_empty() {
                    continue;
                }
                // SAFETY: a live handle and encoded words.
                unsafe {
                    if let Some((w, affix)) = word.split_once('/')
                        && let (Some(w), Some(a)) = (d.encode(w), d.encode(affix))
                    {
                        (api.add_with_affix)(d.h, w.as_ptr(), a.as_ptr());
                    }
                    match word.strip_prefix('*') {
                        Some(w) => d.encode(w).map(|w| (api.remove)(d.h, w.as_ptr())),
                        None => d.encode(word).map(|w| (api.add)(d.h, w.as_ptr())),
                    };
                }
            }
        }
        Some(d)
    }

    /// `SpellerPlugin::checkAndSuggest`: correct, else the suggestions.
    fn check(&mut self, lang: &str, word: &str) -> Option<Result<(), Vec<String>>> {
        let d = self.dict(lang)?;
        let api = self.api.as_ref()?;
        let w = d.encode(word)?;
        // SAFETY: a live handle; the list is freed with the handle's own
        // function.
        unsafe {
            if (api.spell)(d.h, w.as_ptr()) != 0 {
                return Some(Ok(()));
            }
            let mut list: *mut *mut c_char = std::ptr::null_mut();
            let n = (api.suggest)(d.h, &mut list, w.as_ptr());
            let mut out = Vec::new();
            if !list.is_null() {
                for i in 0..n.max(0) as usize {
                    out.push(d.decode(CStr::from_ptr(*list.add(i)).to_bytes()));
                }
                (api.free_list)(d.h, &mut list, n);
            }
            Some(Err(out))
        }
    }

    /// `SpellCheckRunner::findLang`: the first term as the start of a
    /// language code (the runner's language-name table is empty upstream).
    fn find_lang(&self, terms: &[&str]) -> Option<String> {
        let first = terms.first()?.to_lowercase();
        self.codes
            .iter()
            .find(|c| c.to_lowercase().starts_with(&first))
            .cloned()
    }

    /// `SpellCheckRunner::match` after the trigger word.
    fn matches(&mut self, text: &str) -> Vec<Match> {
        let mut query = text.to_owned();
        let default = self.resolve("").filter(|l| self.dict(l).is_some());
        let mut lang = None;
        let mut speller = default.clone();
        if default.is_some() {
            let mut terms: Vec<&str> = text.split(' ').filter(|t| !t.is_empty()).collect();
            if let Some(l) = self.find_lang(&terms) {
                terms.remove(0);
                speller = self.resolve(&l).filter(|l| self.dict(l).is_some());
                query = terms.join(" ");
                lang = Some(l);
            }
        }
        if super::letters(&query) < 2 {
            return Vec::new();
        }
        let Some(speller) = speller else {
            return vec![m(
                "No dictionary found. Please install hunspell package using your package manager",
                "",
                "data-error",
            )];
        };
        let fill = |s: &mut Sonnet, l: &str| -> Option<Vec<Match>> {
            match s.check(l, &query)? {
                Ok(()) => Some(vec![m(&query, "Correct", "checkbox")]),
                Err(sug) if !sug.is_empty() => Some(
                    sug.iter()
                        .map(|t| m(t, "Suggested term", "edit-rename"))
                        .collect(),
                ),
                Err(_) => None,
            }
        };
        if let Some(found) = fill(self, &speller) {
            return found;
        }
        if lang.is_none() && self.codes.len() >= 2 {
            for code in self.codes.clone() {
                if code != speller
                    && let Some(found) = fill(self, &code)
                {
                    return found;
                }
            }
        }
        Vec::new()
    }
}

fn m(text: &str, subtext: &str, icon: &str) -> Match {
    Match {
        info: &INFO,
        id: String::new(),
        text: text.to_owned(),
        subtext: subtext.to_owned(),
        icon: icon.to_owned(),
        category: String::new(),
        category_relevance: cr::HIGHEST,
        relevance: 0.7,
        run: Run::Copy(text.to_owned()),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    }
}

/// Checks off the UI thread (dictionaries load on first use, as Sonnet
/// loads them); `false` (and `reply` dropped) when the runner's gate
/// turns `q` away.
pub fn query(config: &Config, q: &str, reply: Reply) -> bool {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    let Some(text) = config.text(q) else {
        return false;
    };
    let worker = WORKER.get_or_init(|| {
        Worker::new("caelum-spellcheck", |sonnet: &mut Option<Sonnet>, text| {
            sonnet.get_or_insert_with(Sonnet::load).matches(text)
        })
    });
    worker.ask(text, reply);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_word() {
        let c = Config::default();
        assert_eq!(c.text("spell helo"), Some("helo"));
        assert_eq!(c.text("spell  helo "), Some("helo"));
        assert_eq!(c.text("spell h"), None);
        assert_eq!(c.text("Spell helo"), None);
        assert_eq!(c.text("helo"), None);
        let mut e = HashMap::new();
        super::super::krunnerrc_entries(
            "[Runners][krunner_spellcheck]\ntrigger=check\\s\nrequireTriggerWord=false\n[Runners][other]\ntrigger=x\n",
            "krunner_spellcheck",
            &mut e,
        );
        let c = Config::from_entries(&e);
        assert_eq!(
            c,
            Config {
                trigger: "check  ".into(),
                require: false
            }
        );
        assert_eq!(c.text("helo"), Some("helo"));
        assert_eq!(c.text("h"), None);
    }

    #[test]
    fn versions() {
        assert_eq!(version("5.15-25.08"), [5, 15]);
        assert_eq!(version("6.11"), [6, 11]);
        assert!(version("6.11") > version("6.10"));
    }

    /// Against the installed dictionaries: the runner's answers for a
    /// correct word, a misspelling and a language prefix.
    #[test]
    fn installed_dictionaries() {
        let mut s = Sonnet::load();
        s.default = "en_US".into();
        if s.api.is_none() || s.resolve("").is_none() {
            eprintln!("no libhunspell or en_US dictionary: skipped");
            return;
        }
        let texts = |v: Vec<Match>| -> Vec<(String, String)> {
            v.into_iter().map(|m| (m.text, m.subtext)).collect()
        };
        assert_eq!(
            texts(s.matches("hello")),
            [("hello".to_owned(), "Correct".to_owned())]
        );
        let sug = texts(s.matches("helo"));
        assert!(
            sug.iter()
                .any(|(t, sub)| t == "hello" && sub == "Suggested term"),
            "{sug:?}"
        );
        // "en" picks the first code that starts with it; the rest is
        // checked in that language.
        assert_eq!(
            s.find_lang(&["EN", "colour"]).as_deref(),
            s.codes.first().map(String::as_str)
        );
        assert_eq!(
            texts(s.matches("en_GB colour")),
            [("colour".to_owned(), "Correct".to_owned())]
        );
        assert!(s.matches("en_US").is_empty());
    }
}
