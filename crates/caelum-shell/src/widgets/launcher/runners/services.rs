//! The Applications runner: a port of plasma-workspace 6.8.4
//! `runners/services/servicerunner.cpp` with its `bitap.h` and
//! `levenshtein.h`, operation for operation, so scores (and so the order)
//! equal Kickoff's. Strings are compared as UTF-16 code units, as `QString`
//! does.

use super::{Act, Match, Run, RunnerInfo, cr};
use crate::apps::DesktopEntry;
use std::sync::Arc;

/// KRunner's `krunner_services`.
pub static INFO: RunnerInfo = RunnerInfo {
    rank: super::rank::SERVICES,
    name: "Applications",
    unique: true,
    weak: false,
};

const MAX_LENGTH: usize = 63;

/// `Bitap::Match`: the matched length and the distance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bitap {
    pub size: usize,
    pub distance: usize,
}

/// `Bitap::bitap`: approximate search of `pattern` in `name` within
/// `hamming` edits (Damerau-Levenshtein), returning the best match.
pub fn bitap(name: &[u16], pattern: &[u16], hamming: usize) -> Option<Bitap> {
    if name == pattern {
        return Some(Bitap {
            size: pattern.len(),
            distance: 0,
        });
    }
    if pattern.is_empty() || name.is_empty() || pattern.len() > MAX_LENGTH {
        return None;
    }
    let hd = hamming.min(pattern.len() - 1);
    // The pattern mask of a character: all ones, with the bits of the
    // pattern positions holding that character cleared.
    let mask = |c: u16| -> u64 {
        let mut m = !0u64;
        for (i, &p) in pattern.iter().enumerate() {
            if p == c {
                m &= !(1u64 << i);
            }
        }
        m
    };
    let mut best = Bitap {
        size: 0,
        distance: name.len(),
    };
    let start = !1u64;
    let mut bits = vec![start; hd + 1];
    let mut transpositions = bits.clone();
    let end = 1u64 << pattern.len();
    for (i, &c) in name.iter().enumerate() {
        let mut previous = bits[0];
        let m = mask(c);
        bits[0] |= m;
        bits[0] <<= 1;
        for j in 1..=hd {
            let bit = bits[j];
            let current = (bit | m) << 1;
            let substitute = previous << 1;
            let delete = bits[j - 1] << 1;
            let insert = previous;
            let transpose = (transpositions[j - 1] | (m << 1)) << 1;
            bits[j] = current & substitute & transpose & delete & insert;
            transpositions[j - 1] = (previous << 1) | m;
            previous = bit;
        }
        for (k, b) in bits.iter().enumerate() {
            if b & end == 0 {
                let size = (i + 1).min(pattern.len());
                if k < best.distance && best.size <= size {
                    best = Bitap { size, distance: k };
                }
            }
        }
    }
    (best.size > 0).then_some(best)
}

/// `Bitap::score`: matched share of the name, less 0.05 per edit.
pub fn bitap_score(name: &[u16], m: Bitap, hamming: usize) -> f64 {
    if name.is_empty() {
        return 0.0;
    }
    let penalty = m.distance as f64 / hamming as f64 / 10.0 / 2.0;
    (m.size as f64 / name.len() as f64 - penalty).max(0.0)
}

/// `Levenshtein::distance`.
pub fn levenshtein(name: &[u16], query: &[u16]) -> usize {
    if name == query {
        return 0;
    }
    let mut d0: Vec<usize> = (0..=query.len()).collect();
    let mut d1 = vec![0; query.len() + 1];
    for (i, &n) in name.iter().enumerate() {
        d1[0] = i + 1;
        for (j, &q) in query.iter().enumerate() {
            let deletion = d0[j + 1] + 1;
            let insertion = d1[j] + 1;
            let substitution = d0[j] + usize::from(n != q);
            d1[j + 1] = deletion.min(insertion).min(substitution);
        }
        std::mem::swap(&mut d0, &mut d1);
    }
    d0[query.len()]
}

/// `Levenshtein::score`.
pub fn levenshtein_score(name: &[u16], distance: usize) -> f64 {
    if distance == 0 {
        return 1.0;
    }
    if distance >= name.len() {
        return 0.0;
    }
    1.0 - distance as f64 / name.len() as f64
}

#[derive(Clone, Copy, Debug)]
struct Card {
    bitap_score: f64,
    levenshtein_score: f64,
    perfect: bool,
    complete: bool,
    starts_with: bool,
}

/// `makeScores`: one card per query item, or none if any item misses.
fn make_scores(string: &[u16], query: &[Vec<u16>]) -> Vec<Card> {
    if string.is_empty() {
        return Vec::new();
    }
    let mut cards = Vec::with_capacity(query.len());
    for q in query {
        let Some(b) = bitap(string, &q[..q.len().min(MAX_LENGTH)], 1) else {
            return Vec::new();
        };
        let perfect = b.distance == 0;
        let complete = b.size >= q.len();
        let starts_with = string.starts_with(q);
        let lev = levenshtein(string, q);
        cards.push(Card {
            bitap_score: bitap_score(string, b, 1)
                + if perfect { 4.0 } else { 0.0 }
                + if complete { 3.0 } else { 0.0 }
                + if starts_with { 2.0 } else { 0.0 },
            levenshtein_score: levenshtein_score(string, lev),
            perfect,
            complete,
            starts_with,
        });
    }
    cards
}

/// `makeScoreFromList`: every query item must start some keyword
/// completely; all such cards count.
fn make_score_from_list(query: &[Vec<u16>], strings: &[Vec<u16>]) -> Vec<Card> {
    let mut cards = Vec::new();
    for q in query {
        let mut found = false;
        for s in strings {
            for c in make_scores(s, std::slice::from_ref(q)) {
                if !c.starts_with || !c.complete {
                    continue;
                }
                found = true;
                cards.push(c);
            }
        }
        if !found {
            return Vec::new();
        }
    }
    cards
}

/// `QString::toLower`, as UTF-16.
fn lower16(s: &str) -> Vec<u16> {
    s.to_lowercase().encode_utf16().collect()
}

/// `KStringHandler::logicalLength`: CJK characters count twice.
pub fn logical_length(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            let wide = (0x1100..=0x115F).contains(&u)
                || (0x2E80..=0xA4CF).contains(&u)
                || (0xAC00..=0xD7A3).contains(&u)
                || (0xF900..=0xFAFF).contains(&u)
                || (0xFE30..=0xFE4F).contains(&u)
                || (0xFF00..=0xFF60).contains(&u)
                || (0xFFE0..=0xFFE6).contains(&u);
            if wide { 2 } else { 1 }
        })
        .sum()
}

/// A jump-list action of an application, prepared.
#[derive(Debug)]
struct JumpAction {
    id: String,
    text: String,
    icon: String,
    exec: String,
}

/// An application as the runner sees it, prepared once per index.
#[derive(Debug)]
pub struct Service {
    pub entry: Arc<DesktopEntry>,
    name: Vec<u16>,
    untranslated: Vec<u16>,
    generic: Vec<u16>,
    keywords: Vec<Vec<u16>>,
    categories: Vec<String>,
    /// `exec://` and the resolved command line.
    match_id: String,
    subtext: String,
    actions: Vec<JumpAction>,
}

/// KIO's `DesktopExecParser::resultingArguments`, as the runner uses it
/// for the match id: field codes expanded without files, the program
/// resolved, `env VAR=x` and the special Qt arguments dropped.
fn resolved_args(e: &DesktopEntry) -> Option<String> {
    let mut argv = crate::apps::command(e, None, &[]).ok()?;
    if argv
        .first()
        .is_some_and(|p| p.rsplit('/').next() == Some("env"))
    {
        argv.remove(0);
        while argv.first().is_some_and(|a| a.contains('=')) {
            argv.remove(0);
        }
        if let Some(p) = argv.first().and_then(|p| crate::apps::find_program(p)) {
            argv[0] = p.to_string_lossy().into_owned();
        }
        return Some(argv.join(" "));
    }
    for special in ["-qwindowtitle", "-qwindowicon", "--started-from-file"] {
        if let Some(i) = argv.iter().position(|a| a == special) {
            argv.remove(i);
            if i < argv.len() {
                argv.remove(i);
            }
        }
    }
    Some(argv.join(" "))
}

impl Service {
    pub fn new(entry: Arc<DesktopEntry>) -> Service {
        let e = &entry;
        let path = resolved_args(e)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| e.exec.clone());
        let subtext = if !e.generic_name.is_empty() && e.generic_name != e.name {
            e.generic_name.clone()
        } else {
            e.comment.clone()
        };
        Service {
            name: lower16(&e.name),
            untranslated: lower16(&e.untranslated_name),
            generic: lower16(&e.generic_name),
            keywords: e.keywords.iter().map(|k| lower16(k)).collect(),
            categories: e.categories.clone(),
            match_id: format!("exec://{path}"),
            subtext,
            actions: e
                .actions
                .iter()
                .map(|a| JumpAction {
                    id: a.id.clone(),
                    text: a.name.clone(),
                    icon: a.icon.clone(),
                    exec: a.exec.clone(),
                })
                .collect(),
            entry,
        }
    }

    /// `fuzzyScore`: the relevance and category relevance, if it matches.
    fn score(&self, query: &str, words: &[Vec<u16>]) -> Option<(f64, u8)> {
        if words.is_empty() {
            return None;
        }
        if eq_ci(&self.entry.name, query) {
            return Some((f64::MAX, cr::HIGHEST));
        }
        let cards: [(Vec<Card>, f64); 4] = [
            (make_scores(&self.name, words), 100.0),
            (make_scores(&self.untranslated, words), 75.0),
            (make_scores(&self.generic, words), 50.0),
            (make_score_from_list(words, &self.keywords), 25.0),
        ];
        let mut scores = 1u32;
        let mut total = 0.0f64;
        for (cs, weight) in &cards {
            if cs.iter().any(|c| c.starts_with) {
                total += 110.0 * weight;
                scores += 1;
            }
            if cs.iter().any(|c| c.perfect) {
                total += 100.0 * weight;
                scores += 1;
            }
            let mut weighted = 0.0;
            for c in cs {
                weighted += (c.bitap_score + c.levenshtein_score) * weight;
                scores += 1;
            }
            total += weighted;
        }
        total /= f64::from(scores);
        (total > 0.0).then_some((total, cr::MODERATE))
    }

    fn base(&self, relevance: f64, category_relevance: u8) -> Match {
        let e = &self.entry;
        Match {
            info: &INFO,
            id: self.match_id.clone(),
            text: e.name.clone(),
            subtext: self.subtext.clone(),
            icon: e.icon.clone(),
            category: String::new(),
            category_relevance,
            relevance,
            run: Run::App {
                id: e.id.clone(),
                action: None,
            },
            actions: Vec::new(),
            app: Some(e.id.clone()),
            multiline: false,
            image: None,
        }
    }
}

/// Case-insensitive equality (`QString::compare(.., CaseInsensitive)`).
fn eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `ServiceFinder::match` for the trimmed query: name, untranslated name,
/// generic name and keyword matches; categories from five letters; one
/// jump-list match group from three. Services are in KRunner's order
/// (here: the index's), which decides duplicates by `Exec`.
pub fn run(services: &[Service], query: &str) -> Vec<Match> {
    let query = query.to_lowercase();
    let words: Vec<Vec<u16>> = query
        .split(' ')
        .map(|w| w.encode_utf16().collect())
        .collect();
    let weighted_len = logical_length(&query);
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for s in services {
        let Some((relevance, cat)) = s.score(&query, &words) else {
            continue;
        };
        // `disqualify`: the first service per raw `Exec` wins.
        if !seen.insert(s.entry.exec.as_str()) {
            continue;
        }
        out.push(s.base(relevance, cat));
    }
    if weighted_len >= 5 {
        for s in services {
            // `disqualify` runs first, for every service: it marks them all.
            if !seen.insert(s.entry.exec.as_str()) {
                continue;
            }
            let contains = words.iter().all(|w| {
                let w = String::from_utf16_lossy(w);
                s.categories.iter().any(|c| c.to_lowercase().contains(&w))
            });
            if !contains {
                continue;
            }
            let mut relevance = if s.categories.iter().any(|c| eq_ci(c, &query)) {
                0.6
            } else {
                0.4
            };
            relevance += 0.04;
            out.push(s.base(relevance, cr::MODERATE));
        }
    }
    if weighted_len >= 3 {
        let mut seen_actions: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for s in services {
            if s.actions.is_empty() || s.entry.id == "systemsettings.desktop" {
                continue;
            }
            for a in &s.actions {
                if a.text.is_empty() || !seen_actions.insert(a.exec.as_str()) {
                    continue;
                }
                let lower = a.text.to_lowercase();
                let Some(at) = lower.find(&query) else {
                    continue;
                };
                let e = &s.entry;
                let (relevance, cat) = if lower == query {
                    (0.65, cr::HIGH)
                } else if at == 0 {
                    (0.55, cr::MODERATE)
                } else {
                    (0.5, cr::MODERATE)
                };
                out.push(Match {
                    info: &INFO,
                    // `setData(applications:<id>?action=<name>)` sets the id.
                    id: format!("applications:{}?action={}", e.id, a.id),
                    text: format!("{} - {}", a.text, e.name),
                    subtext: String::new(),
                    icon: if a.icon.is_empty() {
                        e.icon.clone()
                    } else {
                        a.icon.clone()
                    },
                    category: String::new(),
                    category_relevance: cat,
                    relevance,
                    run: Run::App {
                        id: e.id.clone(),
                        action: Some(a.id.clone()),
                    },
                    actions: Vec::<Act>::new(),
                    app: None,
                    multiline: false,
                    image: None,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn bitap_cases() {
        // Exact substring: distance 0, the pattern's length.
        assert_eq!(
            bitap(&u("konsole"), &u("kons"), 1),
            Some(Bitap {
                size: 4,
                distance: 0
            })
        );
        // One substitution.
        assert_eq!(
            bitap(&u("konsole"), &u("kpns"), 1),
            Some(Bitap {
                size: 4,
                distance: 1
            })
        );
        // One letter is exact only (the clamp).
        assert_eq!(bitap(&u("xa"), &u("b"), 1), None);
        assert!(bitap(&u("xa"), &u("ba"), 1).is_some());
        assert_eq!(bitap(&u("dolphin"), &u("zzz"), 1), None);
    }

    #[test]
    fn levenshtein_cases() {
        assert_eq!(levenshtein(&u("kitten"), &u("sitting")), 3);
        assert_eq!(levenshtein(&u("konsole"), &u("kon")), 4);
        assert_eq!(levenshtein_score(&u("konsole"), 4), 1.0 - 4.0 / 7.0);
    }

    fn entry(
        id: &str,
        name: &str,
        generic: &str,
        keywords: &[&str],
        exec: &str,
    ) -> Arc<DesktopEntry> {
        Arc::new(DesktopEntry {
            id: id.into(),
            name: name.into(),
            untranslated_name: name.into(),
            generic_name: generic.into(),
            keywords: keywords.iter().map(|k| (*k).into()).collect(),
            exec: exec.into(),
            ..DesktopEntry::default()
        })
    }

    /// The score by hand from the C++ formulas, for "kon" on Konsole
    /// (name and untranslated name "Konsole", generic "Terminal").
    #[test]
    fn score_by_hand() {
        let s = Service::new(entry(
            "org.kde.konsole.desktop",
            "Konsole",
            "Terminal",
            &[],
            "true",
        ));
        let words = vec![u("kon")];
        let (got, cat) = s.score("kon", &words).unwrap();
        // Name card: bitap (3/7) + perfect 4 + complete 3 + starts 2;
        // Levenshtein 4 of 7. Same for the untranslated name. The generic
        // name and keywords give no card.
        let card = 3.0 / 7.0 + 9.0 + (1.0 - 4.0 / 7.0);
        let total = 110.0 * 100.0
            + 100.0 * 100.0
            + card * 100.0
            + 110.0 * 75.0
            + 100.0 * 75.0
            + card * 75.0;
        let want = total / 7.0;
        assert!((got - want).abs() < 1e-9, "{got} vs {want}");
        assert_eq!(cat, cr::MODERATE);
        // The exact name is the maximum.
        assert_eq!(s.score("konsole", &[u("konsole")]).unwrap().0, f64::MAX);
    }

    #[test]
    fn prefix_beats_inner_and_duplicates_by_exec_drop() {
        let services: Vec<Service> = [
            entry("a.desktop", "Brasero", "Disc Burner", &[], "brasero"),
            entry("b.desktop", "Brave", "Web Browser", &[], "brave"),
            entry("c.desktop", "Zebra", "", &[], "zebra"),
            entry("d.desktop", "Brave Copy", "", &[], "brave"),
        ]
        .into_iter()
        .map(Service::new)
        .collect();
        let m = run(&services, "bra");
        let names: Vec<&str> = m.iter().map(|m| m.text.as_str()).collect();
        // "Brave Copy" shares Brave's Exec and comes later: disqualified.
        assert_eq!(names, ["Brasero", "Brave", "Zebra"]);
        let rel = |n: &str| m.iter().find(|x| x.text == n).unwrap().relevance;
        assert!(rel("Brave") > rel("Zebra"));
        // A trailing double space makes an empty word: nothing but exact names.
        assert!(run(&services, "bra  x").is_empty());
    }
}
