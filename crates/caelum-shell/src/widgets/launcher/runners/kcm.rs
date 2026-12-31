//! System Settings (systemsettings `runner/systemsettingsrunner.cpp`): the
//! settings modules whose name, description or keywords match. Modules are
//! the plugins in `plasma/kcms{,/systemsettings,/systemsettings_qwidgets,
//! /kinfocenter}` (`findKCMsMetaData`); their metadata is the JSON Qt
//! embeds in each plugin, read here from the ELF note `.note.qt.metadata`
//! (CBOR) without loading the plugin.

use super::{Match, Run, RunnerInfo, cr, rank};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::SETTINGS,
    name: "System Settings",
    unique: false,
    weak: false,
};

/// A CBOR value (the subset Qt writes for plugin metadata).
#[derive(Clone, Debug, PartialEq)]
pub enum Cbor {
    Int(i64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Bool(bool),
    Null,
    Float(f64),
}

impl Cbor {
    fn get(&self, key: &str) -> Option<&Cbor> {
        match self {
            Cbor::Map(m) => m
                .iter()
                .find(|(k, _)| matches!(k, Cbor::Text(t) if t == key))
                .map(|(_, v)| v),
            _ => None,
        }
    }
    fn text(&self) -> Option<&str> {
        match self {
            Cbor::Text(t) => Some(t),
            _ => None,
        }
    }
}

/// Decodes one CBOR item from `b` at `*at`.
pub fn cbor(b: &[u8], at: &mut usize) -> Option<Cbor> {
    let first = *b.get(*at)?;
    *at += 1;
    let (major, info) = (first >> 5, first & 31);
    let mut arg = |info: u8| -> Option<Option<u64>> {
        Some(Some(match info {
            0..=23 => u64::from(info),
            24 => {
                let v = *b.get(*at)?;
                *at += 1;
                u64::from(v)
            }
            25..=27 => {
                let n = 1usize << (info - 24);
                let s = b.get(*at..*at + n)?;
                *at += n;
                s.iter().fold(0u64, |a, &x| a << 8 | u64::from(x))
            }
            31 => return Some(None),
            _ => return None,
        }))
    };
    match major {
        0 => Some(Cbor::Int(arg(info)?? as i64)),
        1 => Some(Cbor::Int(-1 - arg(info)?? as i64)),
        2 | 3 => {
            let mut bytes = Vec::new();
            match arg(info)? {
                Some(n) => {
                    let n = n as usize;
                    bytes.extend_from_slice(b.get(*at..*at + n)?);
                    *at += n;
                }
                None => loop {
                    if *b.get(*at)? == 0xff {
                        *at += 1;
                        break;
                    }
                    match cbor(b, at)? {
                        Cbor::Bytes(x) => bytes.extend(x),
                        Cbor::Text(x) => bytes.extend(x.into_bytes()),
                        _ => return None,
                    }
                },
            }
            Some(if major == 2 {
                Cbor::Bytes(bytes)
            } else {
                Cbor::Text(String::from_utf8(bytes).ok()?)
            })
        }
        4 => {
            let mut v = Vec::new();
            match arg(info)? {
                Some(n) => {
                    for _ in 0..n {
                        v.push(cbor(b, at)?);
                    }
                }
                None => {
                    while *b.get(*at)? != 0xff {
                        v.push(cbor(b, at)?);
                    }
                    *at += 1;
                }
            }
            Some(Cbor::Array(v))
        }
        5 => {
            let mut v = Vec::new();
            match arg(info)? {
                Some(n) => {
                    for _ in 0..n {
                        let k = cbor(b, at)?;
                        v.push((k, cbor(b, at)?));
                    }
                }
                None => {
                    while *b.get(*at)? != 0xff {
                        let k = cbor(b, at)?;
                        v.push((k, cbor(b, at)?));
                    }
                    *at += 1;
                }
            }
            Some(Cbor::Map(v))
        }
        6 => {
            arg(info)?;
            cbor(b, at)
        }
        7 => match info {
            20 => Some(Cbor::Bool(false)),
            21 => Some(Cbor::Bool(true)),
            22 | 23 => Some(Cbor::Null),
            25 => {
                let h = u16::from_be_bytes(b.get(*at..*at + 2)?.try_into().ok()?);
                *at += 2;
                let (s, e, m) = (h >> 15, (h >> 10) & 31, f64::from(h & 1023));
                let v = match e {
                    0 => m * 2f64.powi(-24),
                    31 => f64::INFINITY,
                    _ => (1.0 + m / 1024.0) * 2f64.powi(i32::from(e) - 15),
                };
                Some(Cbor::Float(if s == 1 { -v } else { v }))
            }
            26 => {
                let v = f32::from_be_bytes(b.get(*at..*at + 4)?.try_into().ok()?);
                *at += 4;
                Some(Cbor::Float(f64::from(v)))
            }
            27 => {
                let v = f64::from_be_bytes(b.get(*at..*at + 8)?.try_into().ok()?);
                *at += 8;
                Some(Cbor::Float(v))
            }
            _ => None,
        },
        _ => None,
    }
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// The plugin's metadata object (`MetaData`, key 4 of Qt's CBOR map),
/// from its `qt-project!` ELF note. Reads only the headers and the note.
pub fn plugin_metadata(path: &Path) -> Option<Cbor> {
    let f = std::fs::File::open(path).ok()?;
    let mut eh = [0u8; 64];
    f.read_exact_at(&mut eh, 0).ok()?;
    // 64-bit little-endian ELF only (x86_64, aarch64).
    if &eh[..4] != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 {
        return None;
    }
    let shoff = u64_at(&eh, 0x28)?;
    let shentsize = usize::from(u16_at(&eh, 0x3A)?);
    let shnum = usize::from(u16_at(&eh, 0x3C)?);
    let mut sh = vec![0u8; shentsize * shnum];
    f.read_exact_at(&mut sh, shoff).ok()?;
    for i in 0..shnum {
        let s = &sh[i * shentsize..(i + 1) * shentsize];
        // SHT_NOTE
        if u32_at(s, 4)? != 7 {
            continue;
        }
        let (off, size) = (u64_at(s, 0x18)?, u64_at(s, 0x20)? as usize);
        let mut note = vec![0u8; size];
        f.read_exact_at(&mut note, off).ok()?;
        let mut o = 0;
        while o + 12 <= note.len() {
            let namesz = u32_at(&note, o)? as usize;
            let descsz = u32_at(&note, o + 4)? as usize;
            let typ = u32_at(&note, o + 8)?;
            let name = note.get(o + 12..o + 12 + namesz)?;
            let desc_at = o + 12 + namesz.div_ceil(4) * 4;
            let desc = note.get(desc_at..desc_at + descsz)?;
            if typ == 0x7451_0001 && name.starts_with(b"qt-project!") {
                // A 4-byte header (version, Qt major, minor, arch), then CBOR.
                let mut at = 4;
                let Cbor::Map(top) = cbor(desc, &mut at)? else {
                    return None;
                };
                return top
                    .into_iter()
                    .find(|(k, _)| *k == Cbor::Int(4))
                    .map(|(_, v)| v);
            }
            o = desc_at + descsz.div_ceil(4) * 4;
        }
    }
    None
}

/// `KJsonUtils::readTranslatedString`: `key[ll_CC]`, `key[ll]`, `key`.
fn translated(obj: &Cbor, key: &str, lang: &str) -> String {
    let short = lang.split('_').next().unwrap_or(lang);
    [
        format!("{key}[{lang}]"),
        format!("{key}[{short}]"),
        key.to_owned(),
    ]
    .iter()
    .find_map(|k| obj.get(k).and_then(Cbor::text))
    .unwrap_or("")
    .to_owned()
}

/// A settings module as the runner matches it.
#[derive(Clone, Debug)]
pub struct Module {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub keywords: Vec<String>,
    /// From the `kinfocenter` namespace: "System Information".
    pub info_center: bool,
    /// Has `X-KDE-System-Settings-Parent-Category`: opens in System Settings.
    pub in_settings: bool,
}

/// The locale for translated metadata (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`,
/// `LANG`), as `ll_CC`.
fn lang() -> String {
    ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .map(|s| s.split([':', '.', '@']).next().unwrap_or("").to_owned())
        .unwrap_or_else(|| "C".into())
}

fn plugin_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::env::var("QT_PLUGIN_PATH")
        .ok()
        .map(|p| {
            p.split(':')
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    v.push("/usr/lib64/qt6/plugins".into());
    v.push("/usr/lib/qt6/plugins".into());
    v.dedup();
    v
}

fn module(path: &Path, md: &Cbor, lang: &str, platform: &str) -> Option<Module> {
    let kp = md.get("KPlugin")?;
    if let Some(Cbor::Array(p)) = md.get("X-KDE-OnlyShowOnQtPlatforms")
        && !p.is_empty()
        && !p
            .iter()
            .filter_map(Cbor::text)
            .any(|x| platform.starts_with(x))
    {
        return None;
    }
    if let Some(Cbor::Array(ff)) = kp.get("FormFactors")
        && !ff.is_empty()
        && !ff
            .iter()
            .filter_map(Cbor::text)
            .any(|x| x == "all" || x == "desktop")
    {
        return None;
    }
    let id = kp
        .get("Id")
        .and_then(Cbor::text)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let mut keywords: Vec<String> = Vec::new();
    if !lang.starts_with("en_") {
        keywords.extend(
            md.get("X-KDE-Keywords")
                .and_then(Cbor::text)
                .unwrap_or("")
                .split(',')
                .map(str::to_owned),
        );
    }
    keywords.extend(
        translated(md, "X-KDE-Keywords", lang)
            .split(',')
            .map(str::to_owned),
    );
    for k in &mut keywords {
        *k = k.replace('\u{AD}', "");
    }
    let mut seen = std::collections::HashSet::new();
    keywords.retain(|k| seen.insert(k.clone()));
    Some(Module {
        id,
        name: translated(kp, "Name", lang),
        description: translated(kp, "Description", lang),
        icon: kp.get("Icon").and_then(Cbor::text).unwrap_or("").to_owned(),
        keywords,
        info_center: path.to_string_lossy().contains("/kinfocenter/"),
        in_settings: md
            .get("X-KDE-System-Settings-Parent-Category")
            .and_then(Cbor::text)
            .is_some_and(|s| !s.is_empty()),
    })
}

/// `findKCMsMetaData(MetaDataSource::All)`: every module, sorted by id
/// (case-insensitive, stable).
pub fn load() -> Vec<Module> {
    let lang = lang();
    let mut out = Vec::new();
    for ns in [
        "plasma/kcms",
        "plasma/kcms/systemsettings",
        "plasma/kcms/systemsettings_qwidgets",
        "plasma/kcms/kinfocenter",
    ] {
        let mut seen_files = std::collections::HashSet::new();
        for d in plugin_dirs() {
            let Ok(rd) = std::fs::read_dir(d.join(ns)) else {
                continue;
            };
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "so"))
                .collect();
            files.sort();
            for p in files {
                if !seen_files.insert(p.file_name().map(|n| n.to_owned())) {
                    continue;
                }
                if let Some(md) = plugin_metadata(&p)
                    && let Some(m) = module(&p, &md, &lang, "wayland")
                {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by_cached_key(|m| m.id.to_lowercase());
    out
}

fn starts_ci(s: &str, q: &str) -> bool {
    s.to_lowercase().starts_with(&q.to_lowercase())
}

fn contains_ci(s: &str, q: &str) -> bool {
    s.to_lowercase().contains(&q.to_lowercase())
}

/// `SystemsettingsRunner::match`.
pub fn run(modules: &[Module], query: &str, out: &mut Vec<Match>) {
    let words: Vec<&str> = query.split(' ').collect();
    let lq = query.to_lowercase();
    for m in modules {
        let check = |value: &str, base: f64| -> Option<f64> {
            if starts_ci(value, query) {
                return Some(base + 0.1);
            }
            words.iter().all(|w| contains_ci(value, w)).then_some(base)
        };
        let relevance = if super::letters(query) < 3 {
            if starts_ci(&m.name, query) {
                0.9
            } else {
                continue;
            }
        } else if m.name.to_lowercase() == lq {
            1.0
        } else if let Some(r) = check(&m.name, 0.8) {
            r
        } else if let Some(r) = check(&m.description, 0.5) {
            r
        } else if m.keywords.iter().any(|k| starts_ci(k, query)) {
            if m.keywords.iter().any(|k| k.to_lowercase() == lq) {
                0.5
            } else {
                0.2
            }
        } else {
            continue;
        };
        let category_relevance = if m.name.to_lowercase() == lq {
            cr::HIGHEST
        } else if starts_ci(&m.name, query) {
            cr::HIGH
        } else if starts_ci(&m.description, query)
            || m.keywords.iter().any(|k| k.to_lowercase() == lq)
        {
            cr::MODERATE
        } else {
            cr::LOW
        };
        let program = if m.info_center {
            "kinfocenter"
        } else if m.in_settings {
            "systemsettings"
        } else {
            "kcmshell6"
        };
        out.push(Match {
            info: &INFO,
            id: m.id.clone(),
            text: m.name.clone(),
            subtext: m.description.clone(),
            icon: if m.icon.is_empty() {
                "preferences-system".into()
            } else {
                m.icon.clone()
            },
            category: if m.info_center {
                "System Information".into()
            } else {
                String::new()
            },
            category_relevance,
            relevance,
            run: Run::Kcm {
                program,
                id: m.id.clone(),
            },
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbor_values() {
        // {"a": [1, -2, true], "b": "xy"} with an indefinite map.
        let b = [
            0xbf, 0x61, b'a', 0x83, 0x01, 0x21, 0xf5, 0x61, b'b', 0x62, b'x', b'y', 0xff,
        ];
        let mut at = 0;
        let v = cbor(&b, &mut at).unwrap();
        assert_eq!(at, b.len());
        assert_eq!(
            v.get("a"),
            Some(&Cbor::Array(vec![
                Cbor::Int(1),
                Cbor::Int(-2),
                Cbor::Bool(true)
            ]))
        );
        assert_eq!(v.get("b").and_then(Cbor::text), Some("xy"));
    }

    /// On this machine: the installed display module's metadata.
    #[test]
    fn real_kscreen_module() {
        let p = Path::new("/usr/lib64/qt6/plugins/plasma/kcms/systemsettings/kcm_kscreen.so");
        if !p.exists() {
            return;
        }
        let md = plugin_metadata(p).expect("metadata note");
        let m = module(p, &md, "en_US", "wayland").unwrap();
        assert_eq!(m.id, "kcm_kscreen");
        assert_eq!(m.name, "Display Configuration");
        assert!(m.keywords.iter().any(|k| k == "resolution"));
        assert!(m.in_settings && !m.info_center);
        let t = std::time::Instant::now();
        let all = load();
        eprintln!("kcm: {} modules in {:?}", all.len(), t.elapsed());
        assert!(all.len() > 50);
    }

    #[test]
    fn matching_rules() {
        let m = Module {
            id: "kcm_kscreen".into(),
            name: "Display Configuration".into(),
            description: "Manage and configure monitors and displays".into(),
            icon: String::new(),
            keywords: vec!["resolution".into(), "monitor".into()],
            info_center: false,
            in_settings: true,
        };
        let one = |q: &str| {
            let mut v = Vec::new();
            run(std::slice::from_ref(&m), q, &mut v);
            v.first().map(|x| (x.relevance, x.category_relevance))
        };
        assert_eq!(one("di"), Some((0.9, cr::HIGH)));
        assert_eq!(one("ma"), None);
        assert_eq!(one("display"), Some((0.9, cr::HIGH)));
        assert_eq!(one("configuration"), Some((0.8, cr::LOW)));
        assert_eq!(one("manage"), Some((0.6, cr::MODERATE)));
        assert_eq!(one("monitor"), Some((0.5, cr::MODERATE)));
        assert_eq!(one("resol"), Some((0.2, cr::LOW)));
    }
}
