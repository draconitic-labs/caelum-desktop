//! Date and Time (kdeplasma-addons `runners/datetime/datetimerunner.cpp`):
//! `date` and `time` for here; `date <zone>` and `time <zone>` for another
//! time zone; `<time> <zone> in <zone>` converts a time (either zone may be
//! left out for the system's, either the time for now). Zones are found as
//! the runner finds them through Qt: by city, territory or zone.tab
//! comment, long name, abbreviation or offset name, from a table generated
//! off Qt 6.11.3 (`datetime/zones.rs`), with offsets, daylight time and
//! abbreviations from the tz database (jiff reads the files Qt reads).
//! Dates and times are in QLocale's en_US formats. Running a match puts
//! its value in the search field (KRunner's query-string update).

use super::{Match, Run, RunnerInfo, rank};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use std::sync::OnceLock;

#[rustfmt::skip]
mod zones;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::DATETIME,
    name: "Date and Time",
    unique: false,
    weak: false,
};

/// `conversionWords` as the runner's expression `\s(to|in|as|at|>|->)\s`
/// (PCRE2's `\s` is ASCII, as regex-lite's).
fn conversion() -> &'static regex_lite::Regex {
    static R: OnceLock<regex_lite::Regex> = OnceLock::new();
    R.get_or_init(|| regex_lite::Regex::new(r"\s(to|in|as|at|>|->)\s").expect("valid"))
}

/// A zone of `QTimeZone::availableTimeZoneIds()` but the `UTC±hh:mm`
/// ones the runner skips.
struct Zone {
    id: &'static str,
    territory: &'static str,
    comment: &'static str,
    standard: &'static str,
    daylight: &'static str,
    tz: TimeZone,
}

impl Zone {
    /// `displayName(at, LongName)`: the daylight name while daylight time
    /// is in effect (checked against Qt for every zone, winter and summer).
    fn long(&self, dst: bool) -> &'static str {
        if dst && !self.daylight.is_empty() {
            self.daylight
        } else {
            self.standard
        }
    }
}

fn zones() -> &'static [Zone] {
    static Z: OnceLock<Vec<Zone>> = OnceLock::new();
    Z.get_or_init(|| {
        zones::ZONES
            .iter()
            .filter_map(|&(id, territory, comment, standard, daylight)| {
                Some(Zone {
                    id,
                    territory,
                    comment,
                    standard,
                    daylight,
                    tz: TimeZone::get(id).ok()?,
                })
            })
            .collect()
    })
}

/// `QTimeZone::displayName(at, OffsetName)`: `UTC+hh:mm`.
fn offset_name(secs: i32) -> String {
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.unsigned_abs();
    let mut s = format!("UTC{sign}{:02}:{:02}", a / 3600, a / 60 % 60);
    if !a.is_multiple_of(60) {
        s += &format!(":{:02}", a % 60);
    }
    s
}

fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Qt's case-insensitive comparison of one UTF-16 unit.
fn fold(u: u16) -> u16 {
    let Some(c) = char::from_u32(u.into()) else {
        return u;
    };
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) if (x as u32) < 0x1_0000 => x as u16,
        _ => u,
    }
}

/// `QString::count(needle, Qt::CaseInsensitive)`: overlapping matches.
fn count_ci(hay: &[u16], needle: &[u16]) -> usize {
    if needle.is_empty() {
        return hay.len() + 1;
    }
    hay.windows(needle.len())
        .filter(|w| w.iter().zip(needle).all(|(a, b)| fold(*a) == fold(*b)))
        .count()
}

fn contains_ci(hay: &str, needle: &[u16]) -> bool {
    count_ci(&units(hay), needle) > 0
}

/// The runner's relevance, `(count * term length - indexOf) / length`.
/// Its `indexOf(term, Qt::CaseInsensitive)` passes the flag as the start
/// position (0), so the search is case-sensitive and -1 when the case
/// differs. `QueryMatch::setRelevance` keeps it at 0 or more.
fn relevance(name: &str, term: &[u16]) -> f64 {
    let z = units(name);
    let at = if term.is_empty() {
        0
    } else {
        z.windows(term.len())
            .position(|w| w == term)
            .map_or(-1, |p| p as i64)
    };
    (count_ci(&z, term) as f64 * term.len() as f64 - at as f64) / z.len().max(1) as f64
}

/// The reference date and time of `matchingTimeZones` (a parsed time,
/// maybe with a date); what is missing is now in each zone.
#[derive(Clone, Copy, Default)]
struct At {
    date: Option<Date>,
    time: Option<Time>,
}

impl At {
    fn instant(self, tz: &TimeZone, now: Timestamp) -> Timestamp {
        if self.date.is_none() && self.time.is_none() {
            return now;
        }
        let here = now.to_zoned_datetime(tz.clone());
        let dt = DateTime::from_parts(
            self.date.unwrap_or(here.date()),
            self.time.unwrap_or(here.time()),
        );
        dt.to_zoned_datetime(tz.clone())
            .map_or(now, |z| z.timestamp())
    }
}

/// `DateTimeRunner::matchingTimeZones`: each zone under the first of its
/// names the term is in; a name found again takes the later zone (the
/// runner's `QHash`). No term: the system zone under its abbreviation.
fn matching_zones(term: &str, at: At, now: Timestamp, sys: &TimeZone) -> Vec<(String, TimeZone)> {
    let mut out: Vec<(String, TimeZone)> = Vec::new();
    let mut put = |k: String, tz: &TimeZone| match out.iter_mut().find(|(x, _)| *x == k) {
        Some(e) => e.1 = tz.clone(),
        None => out.push((k, tz.clone())),
    };
    if term.is_empty() {
        let ts = at.instant(sys, now);
        put(sys.to_offset_info(ts).abbreviation().to_owned(), sys);
        return out;
    }
    let t = units(term);
    for z in zones() {
        let city = z.id[z.id.find('/').map_or(0, |i| i + 1)..].replace('_', " ");
        if contains_ci(&city, &t) {
            put(city, &z.tz);
            continue;
        }
        if contains_ci(z.territory, &t) || contains_ci(z.comment, &t) {
            let region = if z.comment.is_empty() {
                z.territory.to_owned()
            } else {
                format!("{} - {}", z.territory, z.comment)
            };
            put(region, &z.tz);
            continue;
        }
        let info = z.tz.to_offset_info(at.instant(&z.tz, now));
        let long = z.long(info.dst().is_dst());
        if contains_ci(long, &t) {
            put(long.to_owned(), &z.tz);
            continue;
        }
        // The short name is the abbreviation (as Qt gives it for every
        // zone), so its exact match is covered here.
        let abbr = info.abbreviation();
        if contains_ci(abbr, &t) {
            put(format!("{long} ({abbr})"), &z.tz);
            continue;
        }
        let off = offset_name(info.offset().seconds());
        let o = units(&off);
        if o.len() == t.len() && count_ci(&o, &t) == 1 {
            put(off, &z.tz);
        }
    }
    out
}

/// QLocale en_US `LongFormat` date: "Saturday, December 12, 2026".
fn long_date(d: Date) -> String {
    d.strftime("%A, %B %-d, %Y").to_string()
}

/// QLocale en_US `ShortFormat` time, `h:mm\u{202f}Ap`: "3:46 AM".
fn short_time(t: Time) -> String {
    t.strftime("%-I:%M\u{202f}%p").to_string()
}

/// `KFormat::formatSpelloutDuration` in English.
fn spellout(msecs: u64) -> String {
    const DAY: u64 = 86_400_000;
    const HOUR: u64 = 3_600_000;
    const MINUTE: u64 = 60_000;
    let (days, ms) = (msecs / DAY, msecs % DAY);
    let (hours, ms) = (ms / HOUR, ms % HOUR);
    let (minutes, ms) = (ms / MINUTE, ms % MINUTE);
    let seconds = (ms as f64 / 1000.0).round() as u64;
    if seconds == 60 {
        return spellout(msecs - ms + MINUTE);
    }
    let n = |n: u64, unit: &str| {
        if n == 1 {
            format!("1 {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    match (days, hours, minutes, seconds) {
        (d, h, ..) if d > 0 && h > 0 => format!("{} and {}", n(d, "day"), n(h, "hour")),
        (d, ..) if d > 0 => n(d, "day"),
        (_, h, m, _) if h > 0 && m > 0 => format!("{} and {}", n(h, "hour"), n(m, "minute")),
        (_, h, ..) if h > 0 => n(h, "hour"),
        (.., m, s) if m > 0 && s > 0 => format!("{} and {}", n(m, "minute"), n(s, "second")),
        (.., m, _) if m > 0 => n(m, "minute"),
        (.., s) => n(s, "second"),
    }
}

/// Calendar days from `a` to `b` (`QDateTime::daysTo`).
fn days(a: Date, b: Date) -> i64 {
    a.until(b).map_or(0, |s| s.get_days().into())
}

/// "4 hours later", "1 day earlier", or `same`.
fn difference(n: i64, unit_ms: u64, same: &str) -> String {
    let s = spellout(n.unsigned_abs() * unit_ms);
    match n.signum() {
        1 => format!("{s} later"),
        -1 => format!("{s} earlier"),
        _ => same.to_owned(),
    }
}

/// A time and the days it lies after or before: "2:00 AM + 1 day".
fn time_day(time: &str, days: i64) -> String {
    let d = spellout(days.unsigned_abs() * 86_400_000);
    match days.signum() {
        1 => format!("{time} + {d}"),
        -1 => format!("{time} - {d}"),
        _ => time.to_owned(),
    }
}

/// A wall clock read in the system zone (`QDateTime(date, time)`), in
/// milliseconds since the epoch.
fn local_ms(d: DateTime, sys: &TimeZone) -> i64 {
    d.to_zoned_datetime(sys.clone())
        .map_or(0, |z| z.timestamp().as_millisecond())
}

/// The runner's rounding of `QDateTime::secsTo` (whole seconds) to whole
/// minutes.
fn minutes(from_ms: i64, to_ms: i64) -> i64 {
    (((to_ms - from_ms) / 1000) as f64 / 60.0).round() as i64
}

fn m(text: String, data: String, relevance: f64, icon: &str) -> Match {
    Match {
        info: &INFO,
        id: String::new(),
        text,
        subtext: String::new(),
        icon: icon.into(),
        category: String::new(),
        category_relevance: super::cr::MODERATE,
        relevance: relevance.max(0.0),
        run: Run::Query(data),
        actions: Vec::new(),
        app: None,
        multiline: true,
        image: None,
    }
}

/// `term` without its first `n` UTF-16 units.
fn after(term: &str, n: usize) -> String {
    String::from_utf16_lossy(units(term).get(n..).unwrap_or(&[]))
}

fn starts_with_word(term: &str, word: &str) -> bool {
    term.get(..word.len() + 1)
        .is_some_and(|p| p[..word.len()].eq_ignore_ascii_case(word) && p.ends_with(' '))
}

/// Loads the zone table (600 zone files) ahead of the first query that
/// needs it; the launcher calls it off the UI thread.
pub fn warm() {
    zones();
}

pub fn run(term: &str, out: &mut Vec<Match>) {
    run_at(term, Timestamp::now(), &TimeZone::system(), out);
}

fn run_at(term: &str, now: Timestamp, sys: &TimeZone, out: &mut Vec<Match>) {
    let local = now.to_zoned_datetime(sys.clone());
    if term.eq_ignore_ascii_case("date") {
        let d = long_date(local.date());
        out.push(m(
            format!("Today's date is {d}"),
            d,
            1.0,
            "view-calendar-day",
        ));
    } else if starts_with_word(term, "date") {
        let t = after(&conversion().replace_all(term, " "), 5);
        let tu = units(&t);
        for (name, tz) in matching_zones(&t, At::default(), now, sys) {
            let there = now.to_zoned_datetime(tz);
            let d = long_date(there.date());
            let diff = difference(
                days(local.date(), there.date()),
                86_400_000,
                "no date difference",
            );
            let rel = relevance(&name, &tu);
            out.push(m(
                format!("{name}: {d} ({diff})"),
                d,
                rel,
                "view-calendar-day",
            ));
        }
    } else if term.eq_ignore_ascii_case("time") {
        // en_US LongFormat, `h:mm:ss\u{202f}Ap tttt`: the zone's long name.
        let info = sys.to_offset_info(now);
        let name = sys
            .iana_name()
            .and_then(|id| zones().iter().find(|z| z.id == id))
            .map_or(info.abbreviation(), |z| z.long(info.dst().is_dst()));
        let s = format!("{} {name}", local.time().strftime("%-I:%M:%S\u{202f}%p"));
        out.push(m(format!("Current time is {s}"), s, 1.0, "clock"));
    } else if starts_with_word(term, "time") {
        let t = after(&conversion().replace_all(term, " "), 5);
        let tu = units(&t);
        for (name, tz) in matching_zones(&t, At::default(), now, sys) {
            let there = now.to_zoned_datetime(tz);
            let time = short_time(there.time());
            let day = time_day(&time, days(local.date(), there.date()));
            let diff = difference(
                minutes(now.as_millisecond(), local_ms(there.datetime(), sys)),
                60_000,
                "no time difference",
            );
            let rel = relevance(&name, &tu);
            out.push(m(format!("{name}: {day} ({diff})"), time, rel, "clock"));
        }
    } else {
        convert(term, now, sys, out);
    }
}

/// `QLocale(en_US).toTime(s, ShortFormat)` of all of `s`, as Qt 6.11
/// parses `h:mm\u{202f}Ap`: an hour of one or two digits up to 12, two
/// digits of minutes, one space (plain, no-break or narrow no-break), AM
/// or PM in any case.
fn parse_time(s: &str) -> Option<Time> {
    let c: Vec<char> = s.chars().collect();
    let colon = c.iter().position(|&x| x == ':')?;
    let number = |r: &[char]| {
        r.iter()
            .try_fold(0i8, |n, c| Some(n * 10 + c.to_digit(10)? as i8))
    };
    if !(1..=2).contains(&colon) || c.len() != colon + 6 {
        return None;
    }
    let (h, rest) = (number(&c[..colon])?, &c[colon + 1..]);
    let min = number(&rest[..2])?;
    if !matches!(rest[2], ' ' | '\u{a0}' | '\u{202f}') {
        return None;
    }
    let pm = match rest[3..]
        .iter()
        .collect::<String>()
        .to_ascii_uppercase()
        .as_str()
    {
        "AM" => false,
        "PM" => true,
        _ => return None,
    };
    if h > 12 || min > 59 {
        return None;
    }
    Time::new(h % 12 + if pm { 12 } else { 0 }, min, 0, 0).ok()
}

/// `toDateTime(s, ShortFormat)`, `M/d/yy h:mm\u{202f}Ap`: a two-digit
/// year is in the 1900s (Qt's default base year).
fn parse_date_time(s: &str) -> Option<(Date, Time)> {
    let (date, time) = s.split_once([' ', '\u{a0}', '\u{202f}'])?;
    let time = parse_time(time)?;
    let parts: Vec<&str> = date.split('/').collect();
    let [mo, d, y] = parts[..] else {
        return None;
    };
    let num = |s: &str, len: std::ops::RangeInclusive<usize>| {
        (len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<i16>().ok())
            .flatten()
    };
    let (mo, d, y) = (num(mo, 1..=2)?, num(d, 1..=2)?, num(y, 2..=2)?);
    Some((Date::new(1900 + y, mo as i8, d as i8).ok()?, time))
}

/// The conversion branch: a time (and date) at the start, then zones on
/// either side of a conversion word.
fn convert(term: &str, now: Timestamp, sys: &TimeZone, out: &mut Vec<Match>) {
    let u = units(term);
    // From the short time format's length (7) to the short date-time
    // format's plus 8 (22): the first prefix that parses.
    let mut at = At::default();
    let mut used = 0;
    for n in 7..=u.len().min(22) {
        let Ok(s) = String::from_utf16(&u[..n]) else {
            continue;
        };
        if let Some((d, t)) = parse_date_time(&s) {
            at = At {
                date: Some(d),
                time: Some(t),
            };
        } else if let Some(t) = parse_time(&s) {
            at.time = Some(t);
        } else {
            continue;
        }
        used = n;
        break;
    }
    let zones_term = after(term, used);
    let word = conversion().find(&zones_term);
    if at.time.is_none() && word.is_none() {
        return;
    }
    let (from_term, to_term) = match word {
        Some(w) => (zones_term[..w.start()].trim(), zones_term[w.end()..].trim()),
        None => (zones_term.trim(), ""),
    };
    if from_term.is_empty() && to_term.is_empty() {
        return;
    }
    let (fu, tu) = (units(from_term), units(to_term));
    let to_zones = matching_zones(to_term, at, now, sys);
    for (from_name, from_tz) in matching_zones(from_term, at, now, sys) {
        let here = now.to_zoned_datetime(from_tz.clone());
        let wall = DateTime::from_parts(
            at.date.unwrap_or(here.date()),
            at.time.unwrap_or(here.time()),
        );
        let Ok(from) = wall.to_zoned_datetime(from_tz) else {
            continue;
        };
        let from_time = short_time(from.time());
        for (to_name, to_tz) in &to_zones {
            let to = from.timestamp().to_zoned_datetime(to_tz.clone());
            let to_time = short_time(to.time());
            let day = time_day(&to_time, days(from.date(), to.date()));
            let diff = difference(
                minutes(local_ms(from.datetime(), sys), local_ms(to.datetime(), sys)),
                60_000,
                "no time difference",
            );
            let rel = relevance(to_name, &tu) / 2.0 + relevance(&from_name, &fu) / 2.0;
            out.push(m(
                format!("{to_name}: {day} ({diff})<br>{from_name}: {from_time}"),
                to_time,
                rel,
                "clock",
            ));
        }
    }
}

#[cfg(test)]
mod tests;
