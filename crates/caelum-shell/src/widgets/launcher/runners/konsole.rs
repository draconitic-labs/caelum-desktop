//! Konsole Profiles (kdeplasma-addons `runners/konsoleprofiles`): the
//! trigger word `konsole`, then the profiles whose name contains the rest.

use super::{Match, Run, RunnerInfo, cr, rank};
use std::path::Path;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::KONSOLE,
    name: "Konsole Profiles",
    unique: false,
    weak: false,
};

/// A profile: its name, icon and file name without `.profile`.
#[derive(Clone, Debug)]
pub struct Profile {
    name: String,
    icon: String,
    id: String,
}

/// The `*.profile` files of each `$XDG_DATA_DIRS/konsole` (the user's
/// first; the first of a file name wins), as `ProfilesModel` reads them.
pub fn load() -> Vec<Profile> {
    let mut dirs = vec![caelum_config::paths::data_home().join("konsole")];
    let data = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(data.split(':').map(|d| Path::new(d).join("konsole")));
    let mut out: Vec<Profile> = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for p in files {
            if p.extension().is_none_or(|e| e != "profile") {
                continue;
            }
            let id = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if out.iter().any(|x| x.id == id) {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let mut general = false;
            let (mut name, mut icon) = (id.clone(), "utilities-terminal".to_owned());
            for l in text.lines() {
                let l = l.trim();
                if l.starts_with('[') {
                    general = l == "[General]";
                } else if general && let Some(v) = l.strip_prefix("Name=") {
                    name = v.to_owned();
                } else if general && let Some(v) = l.strip_prefix("Icon=") {
                    icon = v.to_owned();
                }
            }
            out.push(Profile { name, icon, id });
        }
    }
    out
}

pub fn run(profiles: &[Profile], term: &str, out: &mut Vec<Match>) {
    if !term.starts_with("konsole") {
        return;
    }
    let rest = term.replacen("konsole", "", usize::MAX);
    let rest = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = rest.to_lowercase();
    for p in profiles {
        if !p.name.to_lowercase().contains(&lower) {
            continue;
        }
        out.push(Match {
            info: &INFO,
            id: String::new(),
            text: format!("Konsole: {}", p.name),
            subtext: String::new(),
            icon: p.icon.clone(),
            category: String::new(),
            category_relevance: cr::LOW,
            relevance: rest.encode_utf16().count() as f64
                / p.name.encode_utf16().count().max(1) as f64,
            run: Run::Konsole {
                profile: p.id.clone(),
            },
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
        });
    }
}
