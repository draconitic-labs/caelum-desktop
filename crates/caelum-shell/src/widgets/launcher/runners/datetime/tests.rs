use super::*;

fn at(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap()
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut c = s.chars();
    while let Some(x) = c.next() {
        match (x, x == '\\') {
            (_, true) => match c.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            },
            _ => out.push(x),
        }
    }
    out
}

/// (text, data, icon, relevance) sorted by text.
/// A match as the oracle prints it: text, data, icon, relevance.
type Answer = (String, String, String, f64);

fn answers(q: &str, now: Timestamp, sys: &TimeZone) -> Vec<Answer> {
    let mut out = Vec::new();
    run_at(q, now, sys, &mut out);
    let mut v: Vec<_> = out
        .into_iter()
        .map(|m| {
            assert!(m.multiline && m.category_relevance == super::super::cr::MODERATE);
            let Run::Query(data) = m.run else {
                panic!("not a query update")
            };
            (m.text, data, m.icon, m.relevance)
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// Every query the reference oracle answered (KRunner 6.32 running the
/// installed Date and Time runner), at the instant it was asked, in the
/// system zone it had. The runner reads the clock a moment after the
/// recorded instant, so a second later is accepted too.
#[test]
fn matches_the_reference_oracle() {
    let mut cases: Vec<(String, i64, String, Vec<Answer>)> = Vec::new();
    for line in include_str!("oracle.txt").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f[0] == "Q" {
            cases.push((
                unescape(f[1]),
                f[2].parse().unwrap(),
                f[3].to_owned(),
                Vec::new(),
            ));
            continue;
        }
        let data = unescape(f[4].strip_prefix("org.kde.datetime_").unwrap());
        let m = (unescape(f[6]), data, f[5].to_owned(), f[2].parse().unwrap());
        cases.last_mut().unwrap().3.push(m);
    }
    assert!(cases.len() > 70);
    let mut matched = 0;
    for (q, ms, zone, mut want) in cases {
        want.sort_by(|a, b| a.0.cmp(&b.0));
        let sys = TimeZone::get(&zone).unwrap();
        let same = |got: &Vec<Answer>| {
            got.len() == want.len()
                && got.iter().zip(&want).all(|(g, w)| {
                    (&g.0, &g.1, &g.2) == (&w.0, &w.1, &w.2) && (g.3 - w.3).abs() < 1e-12
                })
        };
        let got = answers(&q, at(ms), &sys);
        if !same(&got) {
            let later = answers(&q, at(ms + 1000), &sys);
            assert!(same(&later), "{q:?}\n got {got:#?}\nwant {want:#?}");
        }
        matched += want.len();
    }
    assert!(matched > 300, "{matched} matches compared");
}

/// What Qt 6.11 accepts as en_US short times and date-times (probed with
/// QLocale::toTime and toDateTime).
#[test]
fn short_formats() {
    let t = |h, m| Some(Time::new(h, m, 0, 0).unwrap());
    for (s, want) in [
        ("12:00 PM", t(12, 0)),
        ("12:00 pm", t(12, 0)),
        ("12:00\u{202f}PM", t(12, 0)),
        ("9:30\u{a0}AM", t(9, 30)),
        ("9:30 aM", t(9, 30)),
        ("01:05 PM", t(13, 5)),
        ("0:30 AM", t(0, 30)),
        ("0:30 PM", t(12, 30)),
        ("12:30 AM", t(0, 30)),
        ("12:59 PM", t(12, 59)),
        ("12:00PM", None),
        ("12:00 P", None),
        ("1:5 PM", None),
        ("13:00 PM", None),
        ("13:00", None),
        ("12:00  PM", None),
        ("9:30\tAM", None),
        ("12:60 PM", None),
        ("9:30 a.m.", None),
        (" 9:30 AM", None),
        ("9.30 AM", None),
        ("011:00 AM", None),
        ("+1:00 AM", None),
        ("24:00 AM", None),
    ] {
        assert_eq!(parse_time(s), want, "{s:?}");
    }
    let dt = |y, mo, d, h, m| Some((Date::new(y, mo, d).unwrap(), Time::new(h, m, 0, 0).unwrap()));
    for (s, want) in [
        ("1/2/26 9:30 AM", dt(1926, 1, 2, 9, 30)),
        ("01/02/26 9:30 AM", dt(1926, 1, 2, 9, 30)),
        ("1/2/26\u{202f}9:30 AM", dt(1926, 1, 2, 9, 30)),
        ("2/29/24 9:30 AM", dt(1924, 2, 29, 9, 30)),
        ("2/29/23 9:30 AM", None),
        ("2/30/26 9:30 AM", None),
        ("12/31/2026 9:30 AM", None),
        ("1/2/26, 9:30 AM", None),
        ("1/2/26  9:30 AM", None),
        ("1/2/6 9:30 AM", None),
        ("0/2/26 9:30 AM", None),
        ("13/2/26 9:30 AM", None),
        ("1/2/26 19:30", None),
    ] {
        assert_eq!(parse_date_time(s), want, "{s:?}");
    }
}

#[test]
fn spelled_out() {
    for (ms, want) in [
        (1000, "1 second"),
        (0, "0 seconds"),
        (59_600, "1 minute"),
        (90_000, "1 minute and 30 seconds"),
        (3_600_000, "1 hour"),
        (7 * 3_600_000, "7 hours"),
        (18 * 3_600_000 + 45 * 60_000, "18 hours and 45 minutes"),
        (86_400_000, "1 day"),
        (26 * 3_600_000, "1 day and 2 hours"),
        (2 * 86_400_000 + 30 * 60_000, "2 days"),
    ] {
        assert_eq!(spellout(ms), want, "{ms}");
    }
}

/// Every zone's long name, abbreviation and offset name against Qt's, in
/// winter and summer: run on demand with the output of
/// tools/zones-check.cpp in `CAELUM_QT_ZONES`.
#[test]
#[ignore]
fn qt_zone_names() {
    let path = std::env::var("CAELUM_QT_ZONES").expect("CAELUM_QT_ZONES");
    let text = std::fs::read_to_string(path).unwrap();
    let mut n = 0;
    for line in text.lines().filter(|l| l.matches('\t').count() == 7) {
        let f: Vec<&str> = line.split('\t').collect();
        if f[0].starts_with("UTC+") || f[0].starts_with("UTC-") {
            continue;
        }
        let z = zones().iter().find(|z| z.id == f[0]).expect(f[0]);
        let info =
            z.tz.to_offset_info(Timestamp::from_second(f[1].parse().unwrap()).unwrap());
        let got = (
            info.offset().seconds().to_string(),
            (info.dst().is_dst() as u8).to_string(),
            info.abbreviation().to_owned(),
            z.long(info.dst().is_dst()).to_owned(),
            offset_name(info.offset().seconds()),
        );
        let want = (
            f[2].into(),
            f[3].into(),
            f[4].into(),
            f[5].into(),
            f[7].into(),
        );
        assert_eq!(got, want, "{line}");
        n += 1;
    }
    assert_eq!(n, 2 * zones().len());
}
