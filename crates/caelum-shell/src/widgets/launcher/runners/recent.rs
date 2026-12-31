//! Recent Files (plasma-workspace `runners/recentdocuments`): files used in
//! the current activity whose name contains the query, newest first, from
//! the activity manager's database, with the query `PlasmaActivities::Stats`
//! builds for `UsedResources | Activity::current() | RecentlyUsedFirst |
//! Agent::any() | Type::files() | Limit(20) | Url("/*/*") | Title("*q*")`.
//!
//! The runner reuses its last result list while the query extends the
//! previous one and that list was not cut by the limit; a fresh query
//! returns the same rows then (the name filter only narrows), so each
//! keystroke here simply queries.

use super::{Act, Match, Run, RunnerInfo, cr, rank};
use std::path::PathBuf;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::RECENT,
    name: "Recent Files",
    unique: true,
    weak: false,
};

const LIMIT: usize = 20;

#[derive(Clone, Debug)]
pub struct Recent {
    db: PathBuf,
    /// The activity manager's current activity as its files hold it, for
    /// when the compositor has not said.
    fallback: String,
}

/// The compositor's current activity (`Event::ActivitiesChanged`), which it
/// keeps in agreement with kactivitymanagerd: `Activity::current()`.
static CURRENT: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// Records the compositor's current activity; empty forgets it.
pub fn set_current(id: &str) {
    id.clone_into(&mut CURRENT.write().unwrap_or_else(|e| e.into_inner()));
}

/// `parseStarPattern` with `escapeSqliteLikePattern`: `*` becomes `%`;
/// `%`, `_` and quotes are escaped; a backslash keeps the next character.
fn star_to_like(p: &str) -> String {
    let esc = |s: &str| {
        s.replace('\'', "''")
            .replace('%', "\\%")
            .replace('_', "\\_")
    };
    let mut out = String::new();
    let mut start = 0;
    let mut escaped = false;
    for (i, c) in p.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '*' {
            out.push_str(&esc(&p[start..i]));
            out.push('%');
            start = i + 1;
        }
    }
    out.push_str(&esc(&p[start..]));
    out
}

/// In a KConfig file's `[group]`: the entry named `key`, or the first
/// entry when `key` is `None`.
fn entry<'a>(text: &'a str, group: &str, key: Option<&str>) -> Option<(&'a str, &'a str)> {
    let mut current = "";
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            current = l;
        } else if let Some((k, v)) = l.split_once('=')
            && current.strip_prefix('[').and_then(|g| g.strip_suffix(']')) == Some(group)
            && key.is_none_or(|key| k.trim() == key)
        {
            return Some((k.trim(), v.trim()));
        }
    }
    None
}

/// The activity manager's current activity from its files: kactivitymanagerd
/// 6 keeps it in `kactivitymanagerdstaterc` `[main] currentActivity`; with
/// none, the first activity of `kactivitymanagerdrc` `[activities]`.
fn current_activity(state: &str, rc: &str) -> String {
    entry(state, "main", Some("currentActivity"))
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
        .or_else(|| entry(rc, "activities", None).map(|(k, _)| k))
        .unwrap_or_default()
        .to_owned()
}

impl Recent {
    pub fn load() -> Option<Recent> {
        let db = caelum_config::paths::data_home().join("kactivitymanagerd/resources/database");
        if !db.exists() {
            return None;
        }
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        let recent = Recent {
            db,
            fallback: current_activity(
                &read(caelum_config::paths::state_home().join("kactivitymanagerdstaterc")),
                &read(caelum_config::paths::config_home().join("kactivitymanagerdrc")),
            ),
        };
        // Off the UI thread: loads SQLite and pages the tables in, so the
        // first keystroke's query costs what the later ones do (measured
        // 21.7 ms cold, 2.7-3.3 ms warm).
        let _ = super::sqlite::query(&recent.db, &recent.sql(&recent.activity(), ""), &[]);
        Some(recent)
    }

    /// The compositor's current activity, else the files'.
    fn activity(&self) -> String {
        let current = CURRENT.read().unwrap_or_else(|e| e.into_inner());
        if current.is_empty() {
            self.fallback.clone()
        } else {
            current.clone()
        }
    }

    /// The SQL `ResultSetPrivate::replaceQueryParameters` produces.
    fn sql(&self, activity: &str, term: &str) -> String {
        format!(
            "SELECT from_table.targettedResource as resource, SUM(from_table.cachedScore) as score, \
             MIN(from_table.firstUpdate) as firstUpdate, MAX(from_table.lastUpdate) as lastUpdate, \
             from_table.usedActivity as activity, from_table.initiatingAgent as agent, \
             COALESCE(ri.title, from_table.targettedResource) as title, ri.mimetype as mimetype, 1 as linkStatus \
             FROM ResourceScoreCache from_table LEFT JOIN ResourceInfo ri ON from_table.targettedResource = ri.targettedResource \
             WHERE (1) AND (activity = '{}') AND (resource LIKE '{}' ESCAPE '\\') \
             AND (mimetype != 'inode/directory' AND mimetype != '') AND (1) AND (title LIKE '{}' ESCAPE '\\') \
             GROUP BY resource, title ORDER BY linkStatus DESC, lastUpdate DESC, resource ASC LIMIT {LIMIT}",
            activity.replace('\'', "''"),
            star_to_like("/*/*"),
            star_to_like(&format!("*{term}*")),
        )
    }

    pub fn run(
        &self,
        term: &str,
        mimes: &crate::desktop_icons::mime::MimeDb,
        out: &mut Vec<Match>,
    ) {
        let Some(rows) = super::sqlite::query(&self.db, &self.sql(&self.activity(), term), &[])
        else {
            return;
        };
        let lt = term.to_lowercase();
        let tlen = super::letters(term);
        let mut relevance = 0.75;
        for r in rows {
            let (path, title, mime) = (&r[0], &r[6], &r[7]);
            let Some(at) = title.to_lowercase().find(&lt) else {
                continue;
            };
            let base = std::path::Path::new(title)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            // QFileInfo::baseName: up to the first dot.
            let base = base.split('.').next().unwrap_or("");
            let (rel, cat) = if tlen >= 5
                && at == 0
                && (super::letters(title) == tlen || super::letters(base) == tlen)
            {
                (relevance + 0.1, cr::HIGHEST)
            } else if at == 0 {
                (relevance + 0.1, cr::HIGH)
            } else {
                (relevance, cr::LOW)
            };
            let url = format!("file://{path}");
            let parent = std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let home = std::env::var("HOME").unwrap_or_default();
            let subtext = match parent.strip_prefix(&home) {
                Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
                    format!("~{rest}")
                }
                _ => parent,
            };
            out.push(Match {
                info: &INFO,
                id: url.clone(),
                text: title.clone(),
                subtext,
                icon: mimes
                    .icons(mime)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "unknown".into()),
                category: String::new(),
                category_relevance: cat,
                relevance: rel,
                run: Run::Open(url.clone()),
                actions: vec![Act {
                    text: "Open Containing Folder".into(),
                    icon: "document-open-folder".into(),
                    run: Run::Reveal(url),
                }],
                app: None,
                multiline: false,
                image: None,
            });
            relevance -= 0.05;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        assert_eq!(star_to_like("*a_b%c*"), "%a\\_b\\%c%");
        assert_eq!(star_to_like("/*/*"), "/%/%");
        assert_eq!(star_to_like("*it's*"), "%it''s%");
    }

    /// kactivitymanagerd 6's state file names the current activity; the
    /// config file's first activity stands in without one. The config's
    /// own `[main]` (kactivitymanagerd 5) is not read.
    #[test]
    fn current_activity_from_the_files() {
        let rc = "[activities]\nabc=Default\ndef=Work\n[main]\ncurrentActivity=old\n";
        assert_eq!(current_activity("", rc), "abc");
        assert_eq!(current_activity("[main]\ncurrentActivity=def\n", rc), "def");
        assert_eq!(current_activity("[main]\ncurrentActivity=\n", rc), "abc");
        assert_eq!(current_activity("[other]\ncurrentActivity=x\n", ""), "");
    }

    /// The compositor's `ActivitiesChanged` wins over the files, and an
    /// empty one falls back to them.
    #[test]
    fn the_compositor_names_the_activity() {
        let r = Recent {
            db: PathBuf::new(),
            fallback: "files".into(),
        };
        set_current("def");
        assert_eq!(r.activity(), "def");
        assert!(r.sql(&r.activity(), "x").contains("(activity = 'def')"));
        set_current("");
        assert_eq!(r.activity(), "files");
    }

    /// The query against a copy of the user's database, when the probe
    /// copy exists (read-only; never the live file).
    #[test]
    fn probe_database() {
        let home = std::env::var("HOME").unwrap_or_default();
        let db = PathBuf::from(home).join(".cache/caelum-shell-tests/recent/database");
        if !db.exists() || super::super::sqlite::query(&db, "SELECT 1", &[]).is_none() {
            return;
        }
        let rows = super::super::sqlite::query(
            &db,
            "SELECT usedActivity FROM ResourceScoreCache LIMIT 1",
            &[],
        )
        .unwrap();
        let r = Recent {
            db,
            fallback: rows[0][0].clone(),
        };
        let mimes = crate::desktop_icons::mime::MimeDb::shared();
        let mut out = Vec::new();
        for _ in 0..3 {
            out.clear();
            let t = std::time::Instant::now();
            r.run("e", &mimes, &mut out);
            eprintln!("recent: {} matches in {:?}", out.len(), t.elapsed());
        }
        assert!(out.len() <= LIMIT);
        assert!(
            out.windows(2)
                .all(|w| w[0].relevance >= w[1].relevance - 0.1 - 1e-9)
        );
    }
}
