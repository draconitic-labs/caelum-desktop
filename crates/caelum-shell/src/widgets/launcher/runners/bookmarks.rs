//! Bookmarks (plasma-workspace `runners/bookmarks`): the default browser's
//! bookmarks whose title, description or URL contains the query, or all of
//! them for "bookmarks". Chrome and Chromium keep them in each profile's
//! `Bookmarks` JSON (profiles from `Local State`'s `profile.info_cache`);
//! Firefox in `places.sqlite` (read through `super::sqlite`).

use super::{Match, Run, RunnerInfo, cr, rank};
use std::path::{Path, PathBuf};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::BOOKMARKS,
    name: "Bookmarks",
    unique: true,
    weak: true,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
    pub description: String,
}

/// Which reader `BookmarksRunner::findBrowser` picks for the default
/// browser's desktop file name.
#[derive(Clone, Debug, PartialEq)]
enum Browser {
    Firefox,
    Chrome(&'static str),
    Other,
}

fn browser(desktop: &str) -> Browser {
    let d = desktop.to_lowercase();
    if d.contains("firefox") || d.contains("iceweasel") {
        Browser::Firefox
    } else if d.contains("chrome") {
        Browser::Chrome("google-chrome")
    } else if d.contains("chromium") {
        Browser::Chrome("chromium")
    } else {
        Browser::Other
    }
}

/// `readChromeFormatBookmarks`: every non-folder entry under `roots`.
fn chrome_file(text: &str, out: &mut Vec<Bookmark>) {
    fn folder(v: &serde_json::Value, out: &mut Vec<Bookmark>) {
        for c in v
            .get("children")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
        {
            if c.get("type").and_then(|t| t.as_str()) == Some("folder") {
                folder(c, out);
            } else {
                let s = |k: &str| c.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
                out.push(Bookmark {
                    title: s("name"),
                    url: s("url"),
                    description: String::new(),
                });
            }
        }
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    // `QJsonObject` iterates its keys sorted.
    let Some(roots) = v.get("roots").and_then(|r| r.as_object()) else {
        return;
    };
    let mut keys: Vec<&String> = roots.keys().collect();
    keys.sort();
    for k in keys {
        folder(&roots[k], out);
    }
}

/// `FindChromeProfile::find` (profiles in key order) then each file.
fn chrome(config: &Path) -> Vec<Bookmark> {
    let mut out = Vec::new();
    let Ok(state) = std::fs::read_to_string(config.join("Local State")) else {
        return out;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&state) else {
        return out;
    };
    let Some(cache) = v.pointer("/profile/info_cache").and_then(|c| c.as_object()) else {
        return out;
    };
    let mut profiles: Vec<&String> = cache.keys().collect();
    profiles.sort();
    for p in profiles {
        if let Ok(t) = std::fs::read_to_string(config.join(p).join("Bookmarks")) {
            chrome_file(&t, &mut out);
        }
    }
    out
}

/// Firefox: the default profile's `places.sqlite` (`profiles.ini`), as the
/// runner's `Firefox::prepare` queries it, read from a copy so a running
/// browser's lock does not matter.
fn firefox(home: &Path) -> Vec<Bookmark> {
    let dir = home.join(".mozilla/firefox");
    let ini = std::fs::read_to_string(dir.join("profiles.ini")).unwrap_or_default();
    let mut path = None;
    let mut cur: Option<(String, bool, bool)> = None;
    let done = |c: Option<(String, bool, bool)>, path: &mut Option<PathBuf>| {
        if let Some((p, rel, default)) = c
            && (default || path.is_none())
            && !p.is_empty()
        {
            *path = Some(if rel { dir.join(&p) } else { PathBuf::from(&p) });
        }
    };
    for l in ini.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            done(cur.take(), &mut path);
            if l.starts_with("[Profile") {
                cur = Some((String::new(), true, false));
            }
        } else if let Some(c) = cur.as_mut() {
            if let Some(v) = l.strip_prefix("Path=") {
                c.0 = v.to_owned();
            } else if let Some(v) = l.strip_prefix("IsRelative=") {
                c.1 = v != "0";
            } else if l == "Default=1" {
                c.2 = true;
            }
        }
    }
    done(cur, &mut path);
    let Some(p) = path else { return Vec::new() };
    let sql = "SELECT moz_bookmarks.fk, moz_bookmarks.title, moz_places.url FROM moz_bookmarks, moz_places \
               WHERE moz_bookmarks.type = 1 AND moz_bookmarks.fk = moz_places.id";
    super::sqlite::query_copy(&p.join("places.sqlite"), sql, &[])
        .unwrap_or_default()
        .into_iter()
        .map(|r| Bookmark {
            title: r.get(1).cloned().unwrap_or_default(),
            url: r.get(2).cloned().unwrap_or_default(),
            description: String::new(),
        })
        .collect()
}

/// The default browser's bookmarks.
pub fn load() -> Vec<Bookmark> {
    let idx = crate::apps::index();
    let desktops = crate::apps::desktop_names();
    let default =
        crate::apps::default_for("x-scheme-handler/http", &idx, &desktops).unwrap_or_default();
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    match browser(&default) {
        Browser::Chrome(dir) => chrome(&home.join(".config").join(dir)),
        Browser::Firefox => firefox(&home),
        Browser::Other => Vec::new(),
    }
}

fn contains_ci(s: &str, q: &str) -> bool {
    s.split_whitespace().next().is_some() && s.to_lowercase().contains(&q.to_lowercase())
}

/// `BookmarksRunner::match` and `BookmarkMatch::asQueryMatch`.
pub fn run(bookmarks: &[Bookmark], term: &str, out: &mut Vec<Match>) {
    if super::letters(term) < 2 {
        return;
    }
    let all = term.eq_ignore_ascii_case("bookmarks");
    let lt = term.to_lowercase();
    for b in bookmarks {
        let hit = contains_ci(&b.title, term)
            || contains_ci(&b.description, term)
            || contains_ci(&b.url, term);
        if !all && !hit {
            continue;
        }
        let has = |s: &str| !s.is_empty() && s.to_lowercase().contains(&lt);
        let (cat, relevance) = if b.title.to_lowercase() == lt
            || (!b.description.is_empty() && b.description.to_lowercase() == lt)
        {
            (cr::HIGHEST, 1.0)
        } else if has(&b.title) {
            (cr::LOW, 0.45)
        } else if has(&b.description) {
            (cr::LOW, 0.3)
        } else if has(&b.url) {
            (cr::LOW, 0.2)
        } else {
            (cr::LOW, 0.18)
        };
        let text = if !b.title.is_empty() {
            b.title.clone()
        } else if !b.description.is_empty() {
            b.description.clone()
        } else {
            b.url.clone()
        };
        out.push(Match {
            info: &INFO,
            id: b.url.clone(),
            text,
            subtext: b.url.clone(),
            icon: "bookmarks".into(),
            category: String::new(),
            category_relevance: cat,
            relevance,
            run: Run::Open(open_url(&b.url)),
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
        });
    }
}

/// `BookmarksRunner::run`: a URL without a scheme becomes `http://`.
fn open_url(u: &str) -> String {
    let has_scheme = u.split_once(':').is_some_and(|(s, _)| {
        !s.is_empty()
            && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    if has_scheme {
        u.to_owned()
    } else {
        format!("http://{u}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_json_and_scores() {
        let json = r#"{"roots":{"bookmark_bar":{"children":[{"type":"url","name":"Rust","url":"https://rust-lang.org/"},
            {"type":"folder","name":"f","children":[{"type":"url","name":"Docs","url":"https://docs.rs/"}]}]},
            "other":{"children":[{"type":"url","name":"","url":"https://example.test/rust"}]}}}"#;
        let mut v = Vec::new();
        chrome_file(json, &mut v);
        assert_eq!(
            v.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(),
            ["Rust", "Docs", ""]
        );
        let mut out = Vec::new();
        run(&v, "rust", &mut out);
        let got: Vec<(&str, f64, u8)> = out
            .iter()
            .map(|m| (m.text.as_str(), m.relevance, m.category_relevance))
            .collect();
        assert_eq!(
            got,
            [
                ("Rust", 1.0, cr::HIGHEST),
                ("https://example.test/rust", 0.2, cr::LOW)
            ]
        );
        out.clear();
        run(&v, "bookmarks", &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(
            browser("google-chrome.desktop"),
            Browser::Chrome("google-chrome")
        );
        assert_eq!(open_url("kde.org/x"), "http://kde.org/x");
    }
}
