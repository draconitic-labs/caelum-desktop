//! What the launcher started, and how often: a frecency score per key
//! (a desktop file id or a place's URL), kept in
//! `~/.local/state/caelum/launcher-usage.tsv`.
//!
//! The score is `log2 Σ 2^(tᵢ/h)` over launch times `tᵢ` (days since the
//! epoch) with a half-life `h` of 30 days. Every term grows with the same
//! factor as time passes, so comparing scores never needs a decay step or
//! a timer (`usage_order_time_invariant` in `proofs/Launcher.lean`):
//! a launch adds one term (a log-sum-exp in log space), and that is all.

use std::collections::HashMap;
use std::path::PathBuf;

const HALF_LIFE_DAYS: f64 = 30.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    /// `log2 Σ 2^(tᵢ/h)`.
    score: f64,
    /// The last launch, seconds since the epoch.
    last: u64,
}

#[derive(Debug, Default)]
pub struct Usage {
    path: Option<PathBuf>,
    entries: HashMap<String, Entry>,
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Usage {
    /// The user's file (`~/.local/state/caelum/launcher-usage.tsv`).
    pub fn default_path() -> PathBuf {
        caelum_config::paths::state_dir().join("launcher-usage.tsv")
    }

    /// Reads `path`; a missing or damaged file is an empty history. `None`
    /// keeps the history in memory only (tests).
    pub fn load(path: Option<PathBuf>) -> Usage {
        let mut entries = HashMap::new();
        if let Some(text) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
            for line in text.lines() {
                let mut f = line.splitn(3, '\t');
                let (Some(score), Some(last), Some(key)) = (f.next(), f.next(), f.next()) else {
                    continue;
                };
                if let (Ok(score), Ok(last)) = (score.parse::<f64>(), last.parse::<u64>())
                    && score.is_finite()
                {
                    entries.insert(key.to_owned(), Entry { score, last });
                }
            }
        }
        Usage { path, entries }
    }

    /// Records a launch of `key` at `now` (seconds since the epoch).
    pub fn record(&mut self, key: &str, now: u64) {
        let t = now as f64 / 86_400.0 / HALF_LIFE_DAYS;
        let e = self.entries.entry(key.to_owned()).or_insert(Entry {
            score: f64::NEG_INFINITY,
            last: 0,
        });
        // log2(2^a + 2^b) without overflow.
        let (hi, lo) = if e.score > t {
            (e.score, t)
        } else {
            (t, e.score)
        };
        e.score = hi + (1.0 + (lo - hi).exp2()).log2();
        e.last = e.last.max(now);
    }

    /// The frecency score: higher is more used. Keys never launched rank
    /// below every launched one.
    #[cfg(test)]
    pub fn score(&self, key: &str) -> f64 {
        self.entries.get(key).map_or(f64::NEG_INFINITY, |e| e.score)
    }

    /// Keys by score, best first.
    pub fn frequent(&self) -> Vec<&str> {
        let mut v: Vec<(&str, f64)> = self
            .entries
            .iter()
            .map(|(k, e)| (k.as_str(), e.score))
            .collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(k, _)| k).collect()
    }

    /// Keys by last launch, newest first.
    #[cfg(test)]
    pub fn recent(&self) -> Vec<&str> {
        let mut v: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(k, e)| (k.as_str(), e.last))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(k, _)| k).collect()
    }

    /// Writes the file, on a thread.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let mut keys: Vec<&String> = self.entries.keys().collect();
        keys.sort();
        let mut text = String::new();
        for k in keys {
            if k.contains(['\n', '\t']) {
                continue;
            }
            let e = self.entries[k];
            text.push_str(&format!("{}\t{}\t{k}\n", e.score, e.last));
        }
        crate::files::save(path.clone(), Some(text.into_bytes()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    #[test]
    fn frecency_prefers_recent_over_old_habits() {
        let mut u = Usage::load(None);
        let t0 = 20_000 * DAY;
        for _ in 0..10 {
            u.record("old.desktop", t0);
        }
        u.record("new.desktop", t0 + 150 * DAY);
        // 10 launches lose to 1 launch five half-lives later (2^5 = 32 > 10).
        assert_eq!(u.frequent(), ["new.desktop", "old.desktop"]);
        u.record("old.desktop", t0 + 150 * DAY);
        assert_eq!(u.frequent()[0], "old.desktop");
        assert_eq!(u.recent().len(), 2);
        assert!(u.score("never.desktop") < u.score("new.desktop"));
    }

    #[test]
    fn repeated_launches_add_up_like_counts() {
        let mut u = Usage::load(None);
        for _ in 0..4 {
            u.record("a", 0);
        }
        // log2(4 · 2^0) = 2.
        assert!((u.score("a") - 2.0).abs() < 1e-12);
    }

    #[test]
    fn saves_and_loads() {
        let dir =
            caelum_config::paths::expand_tilde(std::path::Path::new("~/.cache/caelum-shell-tests"));
        let path = dir.join(format!("usage-{}.tsv", std::process::id()));
        let mut u = Usage::load(Some(path.clone()));
        u.record("org.kde.dolphin.desktop", 1_700_000_000);
        u.record("file:///home/x", 1_700_000_100);
        u.save();
        crate::files::saved();
        let back = Usage::load(Some(path.clone()));
        assert_eq!(back.recent(), ["file:///home/x", "org.kde.dolphin.desktop"]);
        assert_eq!(
            back.score("org.kde.dolphin.desktop"),
            u.score("org.kde.dolphin.desktop")
        );
        std::fs::remove_file(path).unwrap();
    }
}
