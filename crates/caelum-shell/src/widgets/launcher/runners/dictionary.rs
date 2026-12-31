//! Dictionary (kdeplasma-addons `runners/dictionary`, over the DICT engine
//! of `dict/dictengine.cpp`): `define <word>` asks dict.org for the word
//! in WordNet (RFC 2229, `DEFINE wn "<word>"` on port 2628) once 400 ms
//! pass without a newer query, and offers each sense as a multiline match
//! ("n: an expression of greeting; …"), the first the most relevant.
//! Running one copies "<word> <sense>" and says so in a notification. It
//! needs the network, as in Plasma.
//!
//! The engine's quirks are kept: a reply ends at the first "250", "550",
//! "501" or "503" anywhere in it (so "552 no match" waits out the 30 s
//! timer), and links (`{word}`) are found line by line. Where KRunner
//! would wait forever (a refused connection, a reply cut off), Caelum
//! answers with nothing or with what arrived.

use super::worker::{Reply, Worker};
use super::{Match, Run, RunnerInfo, cr, rank};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::DICTIONARY,
    name: "Dictionary",
    unique: false,
    weak: false,
};

const SERVER: &str = "dict.org:2628";
/// `m_dictNames`.
const DATABASES: &[&str] = &["wn"];
/// `m_definitionResponses`.
const FINAL: [&[u8]; 4] = [b"250", b"550", b"501", b"503"];
/// `QTimer::singleShot(400)` before asking.
const SETTLE: Duration = Duration::from_millis(400);
/// `m_definitionTimer`: a reply ends after this long without data.
const IDLE: Duration = Duration::from_secs(30);
/// How long to try each of the server's addresses.
const CONNECT: Duration = Duration::from_secs(5);
const ICON: &str = "accessories-dictionary";

/// `krunnerrc` `[Runners][krunner_dictionary]`, as `reloadConfiguration`
/// reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// `triggerWord` (default "define") and a space; empty when set empty,
    /// and then every query is looked up.
    trigger: String,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            trigger: "define ".into(),
        }
    }
}

impl Config {
    pub fn load() -> Config {
        Config::from_entries(&super::krunnerrc("krunner_dictionary"))
    }

    /// The trigger word and its space (empty when unset).
    pub fn trigger(&self) -> &str {
        &self.trigger
    }

    fn from_entries(e: &HashMap<String, String>) -> Config {
        let mut trigger = e
            .get("triggerWord")
            .cloned()
            .unwrap_or_else(|| "define".into());
        if !trigger.is_empty() {
            trigger.push(' ');
        }
        Config { trigger }
    }

    /// `RunnerManager`'s gate (`setTriggerWords`: the trigger's length and
    /// `^trigger`, case-sensitive) and the start of `match`: the word.
    fn word<'a>(&self, q: &'a str) -> Option<&'a str> {
        let w = if self.trigger.is_empty() {
            q
        } else if super::letters(q) < super::letters(&self.trigger) {
            return None;
        } else {
            q.strip_prefix(self.trigger.as_str())?
        };
        (!w.is_empty()).then_some(w)
    }
}

/// `DictEngine::requestDefinition`: on the server's first data (dropped)
/// the `DEFINE` commands go out pipelined, then the reply is read until it
/// holds a final code, the server closes, or [`IDLE`] passes. `None` when
/// there is no connection or `stale()` says a newer query came (the
/// engine aborts its socket then).
fn fetch(server: &str, word: &str, stale: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let addrs: Vec<_> = server.to_socket_addrs().ok()?.collect();
    let mut s = addrs
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, CONNECT).ok())?;
    s.set_read_timeout(Some(Duration::from_millis(100))).ok()?;
    let mut buf = [0u8; 16 * 1024];
    let waiting = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    };
    let start = Instant::now();
    loop {
        if stale() || start.elapsed() >= IDLE {
            return None;
        }
        match s.read(&mut buf) {
            Ok(0) => return None,
            Ok(_) => break,
            Err(e) if waiting(&e) => {}
            Err(_) => return None,
        }
    }
    let cmd: String = DATABASES
        .iter()
        .map(|d| format!("DEFINE {d} \"{word}\"\n"))
        .collect();
    s.write_all(cmd.as_bytes()).ok()?;
    let mut data = Vec::new();
    let mut last = Instant::now();
    loop {
        if stale() {
            return None;
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if FINAL.iter().any(|c| data.windows(c.len()).any(|w| w == *c)) {
                    break;
                }
                last = Instant::now();
            }
            Err(e) if waiting(&e) => {
                if last.elapsed() >= IDLE {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    Some(data)
}

/// `wnToHtml`: the reply as the engine's HTML.
fn wn_to_html(word: &str, text: &[u8]) -> String {
    let mut def = String::from("<dl>\n");
    let mut first = true;
    for raw in text.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(raw);
        if line.starts_with("151") {
            first = true;
            continue;
        }
        if line.starts_with('.') {
            def += "</dd>";
            continue;
        }
        if line.starts_with("552") || line.starts_with("501") {
            def += &format!("<dt><b>{word}</b></dt>\n<dd>No match found for {word}</dd>");
            continue;
        }
        if line.starts_with("150") || line.starts_with("250") {
            continue;
        }
        let line = links(&line);
        if first {
            def += &format!("<dt><b>{line}</b></dt>\n<dd>");
            first = false;
        } else {
            if new_sense(&line) {
                def += "\n<br>\n";
            }
            // The engine bolds up to the last "N:"; the runner drops tags.
            def += &line;
        }
    }
    def += "</dl>";
    def
}

/// `{(.*?)}` on one line: each a `dict:` link.
fn links(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open + 1..].find('}') else {
            break;
        };
        let inner = &rest[open + 1..open + 1 + close];
        out += &rest[..open];
        out += &format!("<a href=\"dict:{inner}\">{inner}</a>");
        rest = &rest[open + close + 2..];
    }
    out + rest
}

/// `([1-9]{1,2}:)` somewhere in the line.
fn new_sense(line: &str) -> bool {
    let b = line.as_bytes();
    (1..b.len()).any(|i| b[i] == b':' && (b'1'..=b'9').contains(&b[i - 1]))
}

/// `DictionaryRunner::match` after the definition arrived: the senses, as
/// (text, relevance).
fn senses(html: &str) -> Vec<(String, f64)> {
    let mut defs = strip_tags(&html.replace('\r', ""));
    while defs.contains("  ") {
        defs = defs.replace("  ", " ");
    }
    let mut lines: Vec<&str> = defs.split('\n').filter(|l| !l.is_empty()).collect();
    if lines.len() < 2 {
        return Vec::new();
    }
    lines.remove(0);
    let n = lines.len() as f64;
    let re = part_of_speech();
    let mut last = String::new();
    let mut item = 0;
    let mut out = Vec::new();
    for line in &lines {
        let Some(c) = re.captures(line) else {
            continue;
        };
        if let Some(p) = c.get(1).filter(|p| !p.is_empty()) {
            last = p.as_str().to_owned();
        }
        item += 1;
        let text = format!("{last}: {}", &c[2]);
        out.push((text, 1.0 - item as f64 / n));
    }
    out
}

/// `remove(QRegularExpression("<[^>]*>"))`.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        out += &rest[..open];
        rest = &rest[open + close + 1..];
    }
    out + rest
}

fn part_of_speech() -> &'static regex_lite::Regex {
    static R: OnceLock<regex_lite::Regex> = OnceLock::new();
    R.get_or_init(|| {
        regex_lite::Regex::new(r"(?: ([a-z]{1,5})){0,1} [0-9]{1,2}: (.*)").expect("valid")
    })
}

fn m(word: &str, text: String, relevance: f64) -> Match {
    Match {
        info: &INFO,
        id: String::new(),
        subtext: String::new(),
        icon: ICON.into(),
        category: String::new(),
        category_relevance: cr::MODERATE,
        relevance: relevance.max(0.0),
        run: Run::CopyNotify {
            text: format!("{word} {text}"),
            summary: INFO.name,
            body: format!("Definition for \"{word}\" has been copied to clipboard"),
            icon: ICON,
        },
        text,
        actions: Vec::new(),
        app: None,
        multiline: true,
        image: None,
    }
}

/// The senses of `word` from `server`, or none when the query went stale.
fn lookup(server: &str, word: &str, stale: &dyn Fn() -> bool) -> Vec<Match> {
    let Some(reply) = fetch(server, word, stale) else {
        return Vec::new();
    };
    if stale() {
        return Vec::new();
    }
    senses(&wn_to_html(word, &reply))
        .into_iter()
        .map(|(t, r)| m(word, t, r))
        .collect()
}

/// Bumped by every query, so a lookup knows a newer one came
/// (`RunnerContext::isValid`).
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Asks for `q` on the runner's thread when the trigger word starts it;
/// false (and `reply` dropped unrun) otherwise.
pub fn query(config: &Config, q: &str, reply: Reply) -> bool {
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let Some(word) = config.word(q) else {
        return false;
    };
    static W: OnceLock<Worker> = OnceLock::new();
    let w = W.get_or_init(|| {
        Worker::new("caelum-dictionary", |(), job| {
            let Some((generation, word)) = job.split_once('\t') else {
                return Vec::new();
            };
            let generation: u64 = generation.parse().unwrap_or(0);
            let stale = || GENERATION.load(Ordering::Acquire) != generation;
            crate::thread::sleep(SETTLE);
            if stale() {
                return Vec::new();
            }
            lookup(SERVER, word, &stale)
        })
    });
    w.ask(&format!("{generation}\t{word}"), reply);
    true
}

#[cfg(test)]
mod tests;
