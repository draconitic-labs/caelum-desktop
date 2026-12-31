//! The overview's search. KWin's
//! overview shows KRunner's matches when no window matches its text; here
//! the compositor sends the text ([`Event::OverviewSearch`]) and the
//! launcher answers with its own search, then runs the match picked
//! ([`Event::OverviewRun`]).
//!
//! The overview asks every runner Kickoff asks (`runners`). The in-process
//! ones answer at once; the D-Bus runners and the off-thread ones
//! (calculator, Software Center, Dictionary, Spell Checker) answer later,
//! and each reply sends the whole list again for the same serial, merged
//! and ordered as Kickoff orders it, with the web search's fallback once
//! all have answered with nothing. An id keeps naming the same match in
//! every answer to a query, so the compositor can update its rows in place.
//! Each answer says whether more will follow (`pending`), and the last one
//! says not: the compositor's Enter waits for it as Kickoff's does.
//!
//! [`Event::OverviewSearch`]: caelum_ipc::Event::OverviewSearch
//! [`Event::OverviewRun`]: caelum_ipc::Event::OverviewRun

use std::sync::Mutex;

use caelum_ipc::SearchMatch;

use super::{Data, runners};

/// Milou lists this many at most.
const LIMIT: usize = 20;

/// The last serial answered and the last match run: with a launcher on
/// several panels, each gets the events; one answer and one run suffice.
static ANSWERED: Mutex<Option<u64>> = Mutex::new(None);
static RAN: Mutex<Option<(u64, String)>> = Mutex::new(None);
/// The query the overview shows, while its runners answer.
struct Query {
    serial: u64,
    text: String,
    native: Vec<runners::Match>,
    /// What the off-thread runners said so far.
    remote: Vec<runners::Match>,
    /// Off-thread runners were asked (else the first answer is the last).
    asked: bool,
    /// Every runner answered.
    done: bool,
    /// How many matches the last answer had.
    shown: usize,
    ids: Ids,
}
static QUERY: Mutex<Option<Query>> = Mutex::new(None);

/// The ids given in one query's answers: a match (its runner, its own id,
/// its text) and what it runs. An id names one match for the query's life.
type Ids = Vec<((u16, String, String), String, runners::Run)>;

/// Whether this launcher should answer `serial` (the first one asked does).
pub(super) fn first_answer(serial: u64) -> bool {
    let mut a = ANSWERED.lock().unwrap_or_else(|e| e.into_inner());
    if *a == Some(serial) {
        return false;
    }
    *a = Some(serial);
    true
}

/// Whether this launcher should run `id` for `serial` (once).
pub(super) fn first_run(serial: u64, id: &str) -> bool {
    let mut r = RAN.lock().unwrap_or_else(|e| e.into_inner());
    if r.as_ref().is_some_and(|(s, i)| *s == serial && i == id) {
        return false;
    }
    *r = Some((serial, id.to_owned()));
    true
}

/// The in-process runners' matches for `query`, best first, as the
/// launcher orders them; the query is kept under `serial` for the later
/// answers ([`remote`], [`finished`]) and for [`pick`]. `asked`: the
/// off-thread runners were asked, so more answers will follow.
pub(super) fn matches(d: &Data, serial: u64, query: &str, asked: bool) -> Vec<SearchMatch> {
    let mut q = Query::new(d, serial, query);
    q.asked = asked;
    let out = q.merged(d);
    *QUERY.lock().unwrap_or_else(|e| e.into_inner()) = Some(q);
    out
}

/// An off-thread runner's matches for `serial`: the whole answer again,
/// or nothing when the overview has asked something newer since.
pub(super) fn remote(d: &Data, serial: u64, ms: &[runners::Match]) -> Option<Vec<SearchMatch>> {
    let mut query = QUERY.lock().unwrap_or_else(|e| e.into_inner());
    query.as_mut().filter(|q| q.serial == serial).map(|q| q.add(d, ms))
}

/// Every runner answered `serial`: the last answer (none if the first was
/// the last already).
pub(super) fn finished(d: &Data, serial: u64) -> Option<Vec<SearchMatch>> {
    let mut query = QUERY.lock().unwrap_or_else(|e| e.into_inner());
    query.as_mut().filter(|q| q.serial == serial)?.finish(d)
}

/// What running match `id` of the answers to `serial` does.
pub(super) fn pick(serial: u64, id: &str) -> Option<runners::Run> {
    let query = QUERY.lock().unwrap_or_else(|e| e.into_inner());
    query.as_ref().filter(|q| q.serial == serial)?.pick(id)
}

impl Query {
    fn new(d: &Data, serial: u64, text: &str) -> Query {
        let env = runners::Env {
            can_sleep: d.caps.sleep,
            can_hibernate: d.caps.hibernate,
            can_restart: d.caps.restart,
            can_shut_down: d.caps.shut_down,
        };
        Query { serial, text: text.to_owned(), native: d.engine.native(text, &env), remote: Vec::new(), asked: false, done: false, shown: 0, ids: Vec::new() }
    }

    fn add(&mut self, d: &Data, ms: &[runners::Match]) -> Vec<SearchMatch> {
        self.remote.extend(ms.iter().cloned());
        self.merged(d)
    }

    /// The answer once more, marked last; with the web search's fallback
    /// when nothing matched.
    fn finish(&mut self, d: &Data) -> Option<Vec<SearchMatch>> {
        if self.done || !self.asked {
            return None;
        }
        self.done = true;
        Some(self.merged(d))
    }

    /// The matches so far, merged and ordered (`runners::results`),
    /// Milou's first [`LIMIT`].
    fn merged(&mut self, d: &Data) -> Vec<SearchMatch> {
        let mut all = self.native.clone();
        all.extend(self.remote.iter().cloned());
        let mut ms = runners::results(all);
        if ms.is_empty() && self.done {
            ms.extend(d.engine.fallback(&self.text));
        }
        ms.truncate(LIMIT);
        self.shown = ms.len();
        answer(&mut self.ids, ms)
    }

    fn pick(&self, id: &str) -> Option<runners::Run> {
        self.ids.iter().find(|(_, i, _)| i == id).map(|(_, _, run)| run.clone())
    }
}

/// The answer, with an id for each match. An application's id is its
/// desktop id; any other match keeps its runner's id, numbered from the
/// second on (`id#2`), since many runners give all their matches one id
/// and the overview picks by id. A match given an id in an earlier answer
/// to the query keeps it, and an id once given never names another match.
fn answer(ids: &mut Ids, ms: Vec<runners::Match>) -> Vec<SearchMatch> {
    let mut used: Vec<String> = Vec::with_capacity(ms.len());
    let mut out = Vec::with_capacity(ms.len());
    for m in ms {
        let base = m.app.clone().unwrap_or_else(|| m.id.clone());
        let key = (m.info.rank, base.clone(), m.text.clone());
        let id = match ids.iter_mut().find(|(k, id, _)| *k == key && !used.contains(id)) {
            Some((_, id, run)) => {
                *run = m.run.clone();
                id.clone()
            }
            None => {
                let mut id = base.clone();
                let mut n = 1;
                while ids.iter().any(|(_, i, _)| *i == id) {
                    n += 1;
                    id = format!("{base}#{n}");
                }
                ids.push((key, id.clone(), m.run.clone()));
                id
            }
        };
        out.push(shown(&m, id.clone()));
        used.push(id);
    }
    out
}

/// A match as KWin's overview draws it (Milou's `ResultDelegate.qml`,
/// plasma-milou 6.8): a multiline match's text is Qt StyledText there, so
/// `<br>` breaks the line and tags and entities are interpreted, and it
/// wraps; any other text is one line of plain text. The subtext is one
/// line of plain text: its first line, without an ellipsis (as rendered
/// with Qt 6.11).
fn shown(m: &runners::Match, id: String) -> SearchMatch {
    let text = if m.multiline { super::styled(&m.text) } else { m.text.clone() };
    let subtext = m.subtext.split('\n').next().unwrap_or_default().to_owned();
    SearchMatch { id, text, subtext, icon: m.icon.clone(), category: m.category().to_owned(), multiline: m.multiline }
}


#[cfg(test)]
mod tests {
    use super::*;

    static INFO: runners::RunnerInfo = runners::RunnerInfo { rank: 23, name: "Date and Time", unique: false, weak: false };

    fn m(text: &str, subtext: &str, multiline: bool) -> runners::Match {
        runners::Match {
            info: &INFO,
            id: "x".into(),
            text: text.into(),
            subtext: subtext.into(),
            icon: "clock".into(),
            category: String::new(),
            category_relevance: 50,
            relevance: 1.0,
            run: runners::Run::Copy(String::new()),
            actions: Vec::new(),
            app: None,
            multiline,
            image: None,
        }
    }

    /// A multiline match reaches the overview as lines of plain text, as
    /// Milou draws its StyledText; a one-line match keeps its text as is
    /// (Milou shows it as plain text, tags and all).
    #[test]
    fn multiline_text_is_plain_lines() {
        let s = shown(&m("Harare: 3:46 AM + 1 day<br>Paris: 1:46 AM &amp; <b>x</b>", "a\nb", true), "x".into());
        assert_eq!(s.text, "Harare: 3:46 AM + 1 day\nParis: 1:46 AM & x");
        assert_eq!(s.subtext, "a");
        assert!(s.multiline);
        assert_eq!(s.category, "Date and Time");
        let s = shown(&m("a <b>b</b> &amp;", "one", false), "x".into());
        assert_eq!((s.text.as_str(), s.subtext.as_str(), s.multiline), ("a <b>b</b> &amp;", "one", false));
    }

    /// Matches that share an id get distinct ones, so the overview's pick
    /// runs the match picked.
    #[test]
    fn ids_are_unique_in_an_answer() {
        let mut a = m("a", "", false);
        let mut b = m("b", "", false);
        let mut c = m("c", "", false);
        a.run = runners::Run::Copy("a".into());
        b.run = runners::Run::Copy("b".into());
        c.run = runners::Run::Copy("c".into());
        c.app = Some("org.kde.c.desktop".into());
        let mut ids = Ids::new();
        let out = answer(&mut ids, vec![a, b, c]);
        assert_eq!(out.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["x", "x#2", "org.kde.c.desktop"]);
        assert_eq!((ids[1].1.as_str(), &ids[1].2), ("x#2", &runners::Run::Copy("b".into())));
    }

    /// A later answer to the same query, with a match that ranks first:
    /// the matches already shown keep their ids, the new one takes a free
    /// one, and a match gone from the answer keeps its id for a pick.
    #[test]
    fn ids_stay_with_their_matches_across_answers() {
        let mut ids = Ids::new();
        let (a, b) = (m("a", "", false), m("b", "", false));
        let first = answer(&mut ids, vec![a.clone(), b.clone()]);
        assert_eq!(first.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["x", "x#2"]);
        let mut late = m("late", "", false);
        late.run = runners::Run::Copy("late".into());
        let second = answer(&mut ids, vec![late, b]);
        assert_eq!(second.iter().map(|s| (s.id.as_str(), s.text.as_str())).collect::<Vec<_>>(), [("x#3", "late"), ("x#2", "b")]);
        assert_eq!(ids.iter().map(|(_, id, _)| id.as_str()).collect::<Vec<_>>(), ["x", "x#2", "x#3"]);
    }

    /// The overview's exchange for one query: the in-process answer at
    /// once, then an off-thread runner's matches merged and ordered into
    /// the next answer, and the web search's fallback when every runner
    /// answered with nothing. (The query itself, not the shared slot, so
    /// that tests running together do not meet.)
    #[test]
    fn late_runners_send_the_list_again() {
        let d = Data {
            apps: Vec::new(),
            shown: 0,
            by_id: Default::default(),
            engine: runners::Engine::new(&[]),
            categories: Vec::new(),
            category_rows: Vec::new(),
            user: Default::default(),
            caps: Default::default(),
        };
        let mut q = Query::new(&d, 41, "10:00 AM utc to cet");
        q.asked = true;
        let first = q.merged(&d);
        assert!(!first.is_empty());
        static LATE: runners::RunnerInfo = runners::RunnerInfo { rank: 900, name: "Windows", unique: false, weak: false };
        let mut w = m("Konsole — ~", "", false);
        w.info = &LATE;
        w.id = "0_{uuid}".into();
        w.category_relevance = 100;
        w.relevance = 0.8;
        w.run = runners::Run::Copy("window".into());
        let second = q.add(&d, &[w]);
        assert_eq!(second.len(), first.len() + 1);
        assert_eq!(second[0].id, "0_{uuid}", "ranked first by its category relevance: {second:?}");
        assert_eq!(&second[1..], &first[..], "the earlier matches keep their ids and order");
        assert_eq!(q.pick("0_{uuid}"), Some(runners::Run::Copy("window".into())));
        assert!(q.pick(&first[0].id).is_some());
        assert_eq!(q.finish(&d), Some(second), "the last answer, as it stands");
        assert!(q.finish(&d).is_none(), "once");
        let mut none = Query::new(&d, 42, "qqqqzzzz");
        none.asked = true;
        assert!(none.merged(&d).is_empty());
        let fallback = none.finish(&d).expect("the last answer");
        assert_eq!(fallback.len(), d.engine.fallback("qqqqzzzz").map_or(0, |_| 1), "{fallback:?}");
        // Nothing off-thread asked: the first answer was the last.
        let mut alone = Query::new(&d, 43, "qqqqzzzz");
        alone.merged(&d);
        assert!(alone.finish(&d).is_none());
    }

    /// The Date and Time runner's conversions, through the engine the
    /// overview asks: no `<br>` arrives.
    #[test]
    fn conversions_arrive_without_markup() {
        let engine = runners::Engine::new(&[]);
        let env = runners::Env { can_sleep: false, can_hibernate: false, can_restart: false, can_shut_down: false };
        let ms = runners::results(engine.native("10:00 AM utc to cet", &env));
        let conv: Vec<SearchMatch> = ms.iter().filter(|m| m.multiline).map(|m| shown(m, m.id.clone())).collect();
        assert!(!conv.is_empty(), "no conversion for the query");
        for s in conv {
            assert!(s.multiline && s.text.contains('\n') && !s.text.contains('<'), "{s:?}");
        }
    }
}
