use super::*;
use std::net::TcpListener;

/// dict.org's replies to `DEFINE wn "<word>"`.
fn reply(word: &str) -> &'static [u8] {
    match word {
        "hello" => include_bytes!("hello.dict"),
        "run" => include_bytes!("run.dict"),
        "ice cream" => include_bytes!("ice-cream.dict"),
        "set" => include_bytes!("set.dict"),
        "zzzzqx" => include_bytes!("zzzzqx.dict"),
        _ => panic!("no reply recorded for {word:?}"),
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut c = s.chars();
    while let Some(x) = c.next() {
        if x != '\\' {
            out.push(x);
            continue;
        }
        match c.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

/// The oracle's answers (KRunner 6.32 running the installed Dictionary
/// runner against dict.org): query, then (text, relevance) per match.
fn oracle() -> Vec<(String, Vec<(String, f64)>)> {
    let mut cases: Vec<(String, Vec<(String, f64)>)> = Vec::new();
    for line in include_str!("oracle.txt").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f[0] == "Q" {
            cases.push((unescape(f[1]), Vec::new()));
            continue;
        }
        assert_eq!(
            (f[0], f[1], f[3], f[5]),
            ("krunner_dictionary", "50", "1", ICON)
        );
        let m = (unescape(f[6]), f[2].parse().unwrap());
        cases.last_mut().unwrap().1.push(m);
    }
    cases
}

/// Every sense KRunner offered, in its order, with its text and
/// relevance, from the same replies.
#[test]
fn matches_the_reference_oracle() {
    let config = Config::default();
    let mut compared = 0;
    for (q, want) in oracle() {
        let Some(word) = config.word(&q) else {
            assert!(want.is_empty(), "{q:?} is gated out but KRunner answered");
            continue;
        };
        let got = senses(&wn_to_html(word, reply(word)));
        assert_eq!(got.len(), want.len(), "{q:?}");
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g.0, w.0, "{q:?}");
            assert!((g.1 - w.1).abs() < 1e-15, "{q:?}: {} vs {}", g.1, w.1);
        }
        compared += want.len();
    }
    assert!(compared > 90, "{compared} matches compared");
}

#[test]
fn no_match() {
    let html = wn_to_html("zzzzqx", reply("zzzzqx"));
    assert_eq!(
        html,
        // The empty piece after the last "\r\n" opens an empty entry, as
        // `QByteArray::split` leaves it upstream.
        "<dl>\n<dt><b>zzzzqx</b></dt>\n<dd>No match found for zzzzqx</dd><dt><b></b></dt>\n<dd></dl>"
    );
    assert!(senses(&html).is_empty());
}

#[test]
fn engine_html() {
    let html = wn_to_html(
        "w",
        b"150 1\r\n151 \"w\" wn\r\nw\r\n     n 1: a {b} c {d}\r\n          e {f\r\n     2: g}\r\n.\r\n250 ok\r\n",
    );
    assert_eq!(
        html,
        "<dl>\n<dt><b>w\r</b></dt>\n<dd>\n<br>\n     n 1: a <a href=\"dict:b\">b</a> c <a href=\"dict:d\">d</a>\r          e {f\r\n<br>\n     2: g}\r</dd></dl>"
    );
    assert_eq!(
        senses(&html),
        [
            ("n: a b c d e {f".to_owned(), 0.5),
            ("n: g}".to_owned(), 0.0)
        ]
    );
    assert_eq!(strip_tags("a<b>c<d e"), "ac<d e");
    assert!(new_sense("x 9: y") && !new_sense("10: y") && new_sense("11:"));
}

/// The trigger word as `setTriggerWords` gates it (case-sensitive, at
/// least its own length) and `match` strips it.
#[test]
fn trigger_word() {
    let c = Config::default();
    assert_eq!(c.word("define hello"), Some("hello"));
    assert_eq!(c.word("define  two"), Some(" two"));
    assert_eq!(c.word("Define hello"), None);
    assert_eq!(c.word("define"), None);
    assert_eq!(c.word("hello"), None);
    let e = |k: &str, v: &str| HashMap::from([(k.to_owned(), v.to_owned())]);
    let c = Config::from_entries(&e("triggerWord", "what is"));
    assert_eq!(c.word("what is love"), Some("love"));
    let c = Config::from_entries(&e("triggerWord", ""));
    assert_eq!(c.word("hello"), Some("hello"));
    assert_eq!(Config::from_entries(&HashMap::new()), Config::default());
}

/// A DICT server on 127.0.0.1 that sends a greeting, expects `command`,
/// answers with `reply` and keeps the connection open until the client
/// closes it.
fn server(command: &'static str, reply: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(b"220 test <auth.mime> <1@test>\r\n").unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 256];
        while !got.ends_with(b"\n") {
            let n = s.read(&mut b).unwrap();
            assert!(n > 0, "closed before a command");
            got.extend_from_slice(&b[..n]);
        }
        assert_eq!(String::from_utf8(got).unwrap(), command);
        s.write_all(reply).unwrap();
        while s.read(&mut b).is_ok_and(|n| n > 0) {}
    });
    (addr, t)
}

#[test]
fn asks_the_server() {
    let (addr, t) = server("DEFINE wn \"hello\"\n", reply("hello"));
    let start = Instant::now();
    let got = lookup(&addr, "hello", &|| false);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "waited past the 250"
    );
    t.join().unwrap();
    assert_eq!(got.len(), 1);
    let m = &got[0];
    let text = "n: an expression of greeting; \"every morning they exchanged polite hellos\" [syn: hello, hullo, hi, howdy, {how- do-you-do}]";
    assert_eq!(
        (m.text.as_str(), m.relevance, m.multiline, m.icon.as_str()),
        (text, 0.0, true, ICON)
    );
    assert_eq!(m.category_relevance, cr::MODERATE);
    assert_eq!(
        m.run,
        Run::CopyNotify {
            text: format!("hello {text}"),
            summary: "Dictionary",
            body: "Definition for \"hello\" has been copied to clipboard".into(),
            icon: ICON,
        }
    );
}

/// A newer query abandons the lookup, as an invalid context does.
#[test]
fn stale_lookup_stops() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.write_all(b"220 test\r\n").unwrap();
        let mut b = [0u8; 256];
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        while s.read(&mut b).is_ok_and(|n| n > 0) {}
    });
    let start = Instant::now();
    let stale = || start.elapsed() > Duration::from_millis(300);
    assert!(lookup(&addr, "hello", &stale).is_empty());
    assert!(start.elapsed() < Duration::from_secs(5));
    t.join().unwrap();
}

/// Nothing listening: no matches, at once.
#[test]
fn no_server() {
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    assert!(lookup(&addr, "hello", &|| false).is_empty());
}
