//! File types by name, from shared-mime-info's `globs2` (the spec's glob
//! rules: literal names, then `*.ext`, then other patterns; within each the
//! highest weight, then the longest pattern), and their icon names.
//! Content sniffing is left out: the desktop holds launchers, folders and a
//! few documents, all named by type.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct MimeDb {
    literal: HashMap<String, (u32, String)>,
    /// `*.suffix` patterns: lowercase suffix → (weight, type, the suffix
    /// as written when it is case-sensitive).
    suffix: HashMap<String, Vec<(u32, String, Option<String>)>>,
    other: Vec<(u32, String, String)>,
    icons: HashMap<String, String>,
    generic: HashMap<String, String>,
}

fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![caelum_config::paths::data_home()];
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(sys.split(':').map(PathBuf::from));
    dirs
}

static SHARED: Mutex<Option<Arc<MimeDb>>> = Mutex::new(None);

/// Reads the types again if they were in use (software was installed or
/// removed); blocking.
pub fn refresh() {
    let shared = || SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if shared().is_some() {
        let fresh = Arc::new(MimeDb::load());
        *shared() = Some(fresh);
    }
}

impl MimeDb {
    /// The types all users share, loaded on first use (blocking).
    pub fn shared() -> Arc<MimeDb> {
        let mut db = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        db.get_or_insert_with(|| Arc::new(MimeDb::load())).clone()
    }

    fn load() -> MimeDb {
        let mut db = MimeDb::default();
        // Later directories have lower priority: read them first, so the
        // user's data home overrides.
        for d in data_dirs().iter().rev() {
            if let Ok(text) = std::fs::read_to_string(d.join("mime/globs2")) {
                db.add_globs(&text);
            }
            for (file, map) in [("mime/icons", 0), ("mime/generic-icons", 1)] {
                if let Ok(text) = std::fs::read_to_string(d.join(file)) {
                    for (m, icon) in text.lines().filter_map(|l| l.split_once(':')) {
                        let target = if map == 0 {
                            &mut db.icons
                        } else {
                            &mut db.generic
                        };
                        target.insert(m.to_owned(), icon.to_owned());
                    }
                }
            }
        }
        db
    }

    pub fn add_globs(&mut self, text: &str) {
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut f = line.split(':');
            let (Some(w), Some(mime), Some(glob)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let Ok(w) = w.parse::<u32>() else { continue };
            let cs = f.any(|flag| flag.split(',').any(|x| x == "cs"));
            let wild = |c: char| matches!(c, '*' | '?' | '[');
            if !glob.contains(wild) {
                self.literal.insert(glob.to_owned(), (w, mime.to_owned()));
            } else if let Some(sfx) = glob.strip_prefix('*').filter(|s| !s.contains(wild)) {
                let exact = cs.then(|| sfx.to_owned());
                self.suffix.entry(sfx.to_lowercase()).or_default().push((
                    w,
                    mime.to_owned(),
                    exact,
                ));
            } else {
                self.other.push((w, mime.to_owned(), glob.to_owned()));
            }
        }
    }

    /// The type of a file named `name` (not a directory).
    pub fn for_name(&self, name: &str) -> String {
        if let Some((_, m)) = self
            .literal
            .get(name)
            .or_else(|| self.literal.get(&name.to_lowercase()))
        {
            return m.clone();
        }
        let lower = name.to_lowercase();
        let mut best: Option<((u32, usize, bool), &str)> = None;
        for (i, _) in lower.char_indices() {
            let Some(cands) = self.suffix.get(&lower[i..]) else {
                continue;
            };
            for (w, m, exact) in cands {
                if exact.as_ref().is_some_and(|e| !name.ends_with(e.as_str())) {
                    continue;
                }
                // Weight, then length, then a case-sensitive match.
                let key = (*w, lower.len() - i, exact.is_some());
                if best.is_none_or(|(b, _)| key > b) {
                    best = Some((key, m.as_str()));
                }
            }
        }
        if let Some((_, m)) = best {
            return m.to_owned();
        }
        self.other
            .iter()
            .filter(|(_, _, g)| glob_match(g, &lower))
            .max_by_key(|(w, _, g)| (*w, g.len()))
            .map_or_else(
                || "application/octet-stream".to_owned(),
                |(_, m, _)| m.clone(),
            )
    }

    /// Icon names to try for `mime`, best first.
    pub fn icons(&self, mime: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(i) = self.icons.get(mime) {
            out.push(i.clone());
        }
        out.push(mime.replace('/', "-"));
        match self.generic.get(mime) {
            Some(g) => out.push(g.clone()),
            None => {
                let top = mime.split('/').next().unwrap_or_default();
                out.push(format!("{top}-x-generic"));
            }
        }
        out.push("unknown".into());
        out
    }
}

/// `*`, `?` and `[...]` with ranges.
fn glob_match(glob: &str, name: &str) -> bool {
    fn go(g: &[char], n: &[char]) -> bool {
        match g.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|k| go(&g[1..], &n[k..])),
            Some('?') => !n.is_empty() && go(&g[1..], &n[1..]),
            Some('[') => {
                let Some(close) = g.iter().position(|&c| c == ']') else {
                    return false;
                };
                let set = &g[1..close];
                let hit = |c: char| {
                    let mut k = 0;
                    while k < set.len() {
                        if k + 2 < set.len() && set[k + 1] == '-' {
                            if (set[k]..=set[k + 2]).contains(&c) {
                                return true;
                            }
                            k += 3;
                        } else {
                            if set[k] == c {
                                return true;
                            }
                            k += 1;
                        }
                    }
                    false
                };
                !n.is_empty() && hit(n[0]) && go(&g[close + 1..], &n[1..])
            }
            Some(c) => n.first() == Some(c) && go(&g[1..], &n[1..]),
        }
    }
    let g: Vec<char> = glob.chars().collect();
    let n: Vec<char> = name.chars().collect();
    go(&g, &n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_pick_by_kind_weight_and_length() {
        let mut db = MimeDb::default();
        db.add_globs(
            "# comment\n50:text/markdown:*.md\n50:text/x-readme:README\n50:application/x-desktop:*.desktop\n\
             50:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n10:text/x-makefile:makefile\n\
             50:text/x-c++src:*.C:cs\n50:text/x-csrc:*.c\n50:text/x-log:*.[0-9]log\n",
        );
        assert_eq!(db.for_name("geminitts.md"), "text/markdown");
        assert_eq!(db.for_name("README"), "text/x-readme");
        assert_eq!(
            db.for_name("Makefile"),
            "text/x-makefile",
            "literal, case-folded"
        );
        assert_eq!(
            db.for_name("a.tar.gz"),
            "application/x-compressed-tar",
            "the longest suffix"
        );
        assert_eq!(
            db.for_name("x.GZ"),
            "application/gzip",
            "case-insensitive by default"
        );
        assert_eq!(db.for_name("main.c"), "text/x-csrc");
        assert_eq!(
            db.for_name("main.C"),
            "text/x-c++src",
            "a case-sensitive match wins a tie"
        );
        assert_eq!(db.for_name("a.1log"), "text/x-log");
        assert_eq!(db.for_name("noext"), "application/octet-stream");
        assert_eq!(
            db.icons("text/markdown"),
            ["text-markdown", "text-x-generic", "unknown"]
        );
    }

    #[test]
    fn the_system_database_knows_markdown() {
        let db = MimeDb::load();
        if !db.suffix.is_empty() {
            assert_eq!(db.for_name("notes.md"), "text/markdown");
        }
    }
}
