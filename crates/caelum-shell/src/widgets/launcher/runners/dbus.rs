//! Runners in other processes (KRunner's `dbusrunner.cpp`): every
//! `krunner/dbusplugins/*.desktop` enabled by default (File Search through
//! Baloo, Browser Tabs and History, Activities, KWin's Windows, any
//! application's own) is asked over the session bus with the
//! `org.kde.krunner1` interface. Calls run on the shell's bus thread; each
//! service's matches are delivered as they arrive.

use super::{Act, Match, Run, RunnerInfo, rank};
use regex_lite::Regex;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use wisp::image::Image;
use zbus::zvariant::{OwnedValue, Value};

const IFACE: &str = "org.kde.krunner1";

/// `RemoteMatch`: id, text, icon name, category relevance, relevance,
/// properties.
type RemoteMatch = (
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, OwnedValue>,
);
/// `KRunner::Action`: id, text, icon name.
type RemoteAction = (String, String, String);

/// A D-Bus runner from its desktop file.
#[derive(Debug)]
pub struct Runner {
    pub info: &'static RunnerInfo,
    /// The bus name; a trailing `*` matches every name with that prefix.
    service: String,
    path: String,
    /// `X-Plasma-Runner-Min-Letter-Count` and `-Match-Regex`.
    gate: Gate,
    /// `X-Plasma-API=DBus2`: asks `Config()` before its first match.
    api2: bool,
    actions_once: bool,
    /// What the Help Runner reads of it.
    pub help: super::help::Help,
}

/// `RunnerManager`'s gate before a runner is asked: at least
/// `min_letters` UTF-16 units, and the match expression found in the
/// query. `DBus2` runners take theirs from `Config()`.
#[derive(Clone, Debug, Default)]
struct Gate {
    min_letters: usize,
    regex: Option<Regex>,
}

impl Gate {
    fn passes(&self, q: &str) -> bool {
        super::letters(q) >= self.min_letters && self.regex.as_ref().is_none_or(|r| r.is_match(q))
    }

    /// `DBusRunner::requestConfig`: the reply's keys in `QVariantMap` order
    /// (Actions, MatchRegex, MinLetterCount, TriggerWords), so trigger
    /// words override both (`AbstractRunner::setTriggerWords`).
    fn configure(&mut self, c: &HashMap<String, OwnedValue>) {
        let mut keys: Vec<&String> = c.keys().collect();
        keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for k in keys {
            let v = Some(&c[k]);
            match k.as_str() {
                "MatchRegex" => self.regex = compile(&string(v)),
                "MinLetterCount" => self.min_letters = int(v).max(0) as usize,
                "TriggerWords" => {
                    let words = strings(v);
                    let mut min = 0;
                    for w in &words {
                        let n = super::letters(w);
                        if min == 0 || n < min {
                            min = n;
                        }
                    }
                    self.min_letters = min;
                    let alts: Vec<String> = words.iter().map(|w| regex_lite::escape(w)).collect();
                    self.regex = compile(&format!("^{}", alts.join("|")));
                }
                _ => {}
            }
        }
    }
}

/// `QRegularExpression` as `setMatchRegex` keeps it: none when empty or
/// invalid. regex-lite matches PCRE2's defaults for what it supports
/// (ASCII `\d` and `\w`, unanchored search); a pattern it cannot compile
/// (look-around, back-references) is no check, so that runner is asked
/// more often than KRunner would ask it, never less.
fn compile(pattern: &str) -> Option<Regex> {
    if pattern.is_empty() {
        return None;
    }
    Regex::new(pattern).ok()
}

#[derive(Default)]
struct State {
    /// `m_actions` per runner and service.
    actions: HashMap<(u16, String), Vec<RemoteAction>>,
    /// Services asked for actions (`m_requestedActionServices`).
    asked: HashSet<(u16, String)>,
    /// Runners that asked this session (`m_actionsForSessionRequested`).
    asked_this_session: HashSet<u16>,
    /// Services `Match` went to this session, for `Teardown`.
    matched: HashSet<(u16, String, String)>,
    /// `DBus2` runners' gates once `Config()` answered.
    config: HashMap<u16, Gate>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A `krunner/dbusplugins` desktop file as `parseMetaDataFromDesktopFile`
/// reads it through KConfig: the last of a repeated key wins, values are
/// unescaped, flags are KConfig booleans.
fn parse(text: &str, rank: u16) -> Option<Runner> {
    let mut group = "";
    let mut kv: HashMap<&str, String> = HashMap::new();
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            group = l;
        } else if group == "[Desktop Entry]"
            && let Some((k, v)) = l.split_once('=')
        {
            kv.insert(k.trim(), super::kconfig_unescape(v.trim()));
        }
    }
    let get = |k: &str| kv.get(k).map(String::as_str);
    let api = get("X-Plasma-API")?;
    if !matches!(api, "DBus" | "DBus2")
        || !super::kconfig_bool(get("X-KDE-PluginInfo-EnabledByDefault"), false)
    {
        return None;
    }
    let service = get("X-Plasma-DBusRunner-Service")?.to_owned();
    let path = get("X-Plasma-DBusRunner-Path")
        .unwrap_or("/runner")
        .to_owned();
    if service.is_empty() || path.is_empty() {
        return None;
    }
    let info = Box::leak(Box::new(RunnerInfo {
        rank,
        name: Box::leak(get("Name").unwrap_or("").to_owned().into_boxed_str()),
        unique: super::kconfig_bool(get("X-Plasma-Runner-Unique-Results"), false),
        weak: super::kconfig_bool(get("X-Plasma-Runner-Weak-Results"), false),
    }));
    Some(Runner {
        info,
        service,
        path,
        gate: Gate {
            min_letters: get("X-Plasma-Runner-Min-Letter-Count")
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or(0)
                .max(0) as usize,
            regex: compile(get("X-Plasma-Runner-Match-Regex").unwrap_or("")),
        },
        api2: api == "DBus2",
        actions_once: super::kconfig_bool(get("X-Plasma-Request-Actions-Once"), false),
        help: help(&get),
    })
}

/// `KConfigGroup::readEntry` of a list: `,` separates the items, `\`
/// keeps the next character.
fn list(v: Option<&str>) -> Vec<String> {
    let Some(v) = v.filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    if v == "\\0" {
        return vec![String::new()];
    }
    let (mut out, mut item, mut quoted) = (Vec::new(), String::new(), false);
    for c in v.chars() {
        if quoted {
            item.push(c);
            quoted = false;
        } else if c == '\\' {
            quoted = true;
        } else if c == ',' {
            out.push(std::mem::take(&mut item));
        } else {
            item.push(c);
        }
    }
    out.push(item);
    out
}

/// The metadata `parseMetaDataFromDesktopFile` keeps for the Help Runner,
/// and `DBusRunner`'s syntaxes: each query with the description at its
/// index, or none. (`X-Plasma-ShowDesciptionInOverview` is not kept.)
fn help<'a>(get: &impl Fn(&str) -> Option<&'a str>) -> super::help::Help {
    let descriptions = list(get("X-Plasma-Runner-Syntax-Descriptions"));
    super::help::Help {
        id: get("X-KDE-PluginInfo-Name").unwrap_or("").to_owned(),
        name: get("Name").unwrap_or("").to_owned(),
        description: get("Comment").unwrap_or("").to_owned(),
        icon: get("Icon").unwrap_or("").to_owned(),
        config: get("X-KDE-ConfigModule").is_some_and(|v| !v.is_empty()),
        show_description: false,
        syntaxes: list(get("X-Plasma-Runner-Syntaxes"))
            .into_iter()
            .enumerate()
            .map(|(i, q)| super::help::Syntax {
                queries: vec![q],
                description: descriptions.get(i).cloned().unwrap_or_default(),
            })
            .collect(),
    }
}

/// The enabled D-Bus runners (`RunnerManager::runnerMetaDataList`: the
/// first file of each name across the data directories), read once.
pub fn runners() -> &'static [Runner] {
    static R: OnceLock<Vec<Runner>> = OnceLock::new();
    R.get_or_init(|| {
        let mut dirs = vec![caelum_config::paths::data_home()];
        let data = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        dirs.extend(data.split(':').map(Into::into));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for d in dirs {
            let Ok(rd) = std::fs::read_dir(Path::new(&d).join("krunner/dbusplugins")) else {
                continue;
            };
            let mut files: Vec<_> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
                .collect();
            files.sort();
            for f in files {
                if !seen.insert(f.file_name().map(|n| n.to_owned())) {
                    continue;
                }
                let rank = rank::DBUS + out.len() as u16;
                if let Some(mut r) = std::fs::read_to_string(&f)
                    .ok()
                    .and_then(|t| parse(&t, rank))
                {
                    // Without `X-KDE-PluginInfo-Name`, the plugin id is
                    // the file's base name.
                    if r.help.id.is_empty() {
                        r.help.id = f
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                    }
                    out.push(r);
                }
            }
        }
        out
    })
}

fn strings(v: Option<&OwnedValue>) -> Vec<String> {
    match v.map(|v| &**v) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| match x {
                Value::Str(s) => Some(s.as_str().to_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn string(v: Option<&OwnedValue>) -> String {
    match v.map(|v| &**v) {
        Some(Value::Str(s)) => s.as_str().to_owned(),
        _ => String::new(),
    }
}

/// `QVariant::toInt()` of a D-Bus value.
fn int(v: Option<&OwnedValue>) -> i64 {
    match v.map(|v| &**v) {
        Some(Value::U8(n)) => (*n).into(),
        Some(Value::I16(n)) => (*n).into(),
        Some(Value::U16(n)) => (*n).into(),
        Some(Value::I32(n)) => (*n).into(),
        Some(Value::U32(n)) => (*n).into(),
        Some(Value::I64(n)) => *n,
        Some(Value::U64(n)) => *n as i64,
        Some(Value::F64(n)) => n.round() as i64,
        Some(Value::Bool(b)) => (*b).into(),
        Some(Value::Str(s)) => s.as_str().trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// `QVariant::toBool()` of a D-Bus value.
fn boolean(v: Option<&OwnedValue>) -> bool {
    match v.map(|v| &**v) {
        Some(Value::Bool(b)) => *b,
        Some(Value::F64(n)) => *n != 0.0,
        Some(Value::Str(s)) => {
            let s = s.as_str();
            !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false")
        }
        _ => int(v) != 0,
    }
}

/// `DBusRunner::decodeImage` of an `icon-data` property signed
/// `(iiibiiay)`: 8 bits per sample, 3 (RGB) or 4 (RGBA, straight alpha)
/// channels, under 2048 pixels each way. Rows past the end of short data
/// stay transparent (KRunner leaves them uninitialised).
fn image(v: Option<&OwnedValue>) -> Option<Image> {
    let v = v?;
    if v.value_signature().to_string() != "(iiibiiay)" {
        return None;
    }
    let (w, h, stride, _alpha, bits, channels, data): (i32, i32, i32, bool, i32, i32, Vec<u8>) =
        v.try_clone().ok()?.try_into().ok()?;
    if !(1..2048).contains(&w)
        || !(1..2048).contains(&h)
        || stride <= 0
        || bits != 8
        || !matches!(channels, 3 | 4)
    {
        return None;
    }
    let (w, h, stride, ch) = (w as usize, h as usize, stride as usize, channels as usize);
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        let Some(row) = data.get(y * stride..y * stride + w * ch) else {
            break;
        };
        for (x, px) in row.chunks_exact(ch).enumerate() {
            let a = if ch == 4 { px[3] } else { 255 };
            rgba[(y * w + x) * 4..][..4].copy_from_slice(&[px[0], px[1], px[2], a]);
        }
    }
    Some(Image::from_rgba(w as u32, h as u32, &rgba))
}

/// `DBusRunner::convertMatches`.
fn convert(
    r: &'static Runner,
    service: &str,
    raw: Vec<RemoteMatch>,
    actions: &[RemoteAction],
) -> Vec<Match> {
    raw.into_iter()
        .map(|(id, text, icon, category_relevance, relevance, props)| {
            let run = |action: Option<String>| Run::Remote {
                service: service.to_owned(),
                path: r.path.clone(),
                id: id.clone(),
                action,
            };
            let wanted = props
                .contains_key("actions")
                .then(|| strings(props.get("actions")));
            let acts = actions
                .iter()
                .filter(|a| wanted.as_ref().is_none_or(|w| w.contains(&a.0)))
                .map(|a| Act {
                    text: a.1.clone(),
                    icon: a.2.clone(),
                    run: run(Some(a.0.clone())),
                })
                .collect();
            // A decoded `icon-data` takes the icon name's place.
            let image = props.get("icon-data").and_then(|v| image(Some(v)));
            Match {
                info: r.info,
                id: id.clone(),
                text,
                subtext: string(props.get("subtext")),
                icon: if image.is_some() { String::new() } else { icon },
                category: string(props.get("category")),
                category_relevance: category_relevance.clamp(0, 100) as u8,
                relevance: relevance.max(0.0),
                run: run(None),
                actions: acts,
                app: None,
                multiline: boolean(props.get("multiline")),
                image,
            }
        })
        .collect()
}

async fn call<R>(
    conn: &zbus::Connection,
    service: &str,
    path: &str,
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> Option<R>
where
    R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
{
    let reply = conn
        .call_method(Some(service), path, Some(IFACE), method, body)
        .await
        .ok()?;
    reply.body().deserialize::<R>().ok()
}

/// The services a runner asks: its name, or every current name with the
/// wildcard's prefix.
async fn services(conn: &zbus::Connection, r: &Runner) -> Vec<String> {
    let Some(prefix) = r.service.strip_suffix('*') else {
        return vec![r.service.clone()];
    };
    let names: Vec<String> = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await
        .ok()
        .and_then(|m| m.body().deserialize().ok())
        .unwrap_or_default();
    let mut v: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with(prefix))
        .collect();
    v.sort();
    v
}

/// One runner's matches for `q`, each service's delivered on arrival.
async fn match_runner(
    r: &'static Runner,
    q: String,
    deliver: Arc<dyn Fn(Vec<Match>) + Send + Sync>,
) {
    let Ok(conn) = crate::bus::connection(crate::bus::Bus::Session).await else {
        return;
    };
    let rank = r.info.rank;
    let services = services(&conn, r).await;
    if r.api2 {
        let have = state().config.contains_key(&rank);
        if !have {
            // Asked of the first service; its `Actions` count as asked.
            let mut gate = r.gate.clone();
            if let Some(first) = services.first() {
                let c: HashMap<String, OwnedValue> = call(&conn, first, &r.path, "Config", &())
                    .await
                    .unwrap_or_default();
                gate.configure(&c);
                let actions = c
                    .get("Actions")
                    .and_then(|v| v.try_clone().ok())
                    .and_then(|v| Vec::<RemoteAction>::try_from(v).ok());
                if let Some(a) = actions {
                    let key = (rank, first.clone());
                    let mut s = state();
                    s.actions.insert(key.clone(), a);
                    s.asked.insert(key);
                }
            }
            state().config.insert(rank, gate);
        }
        let gate = state().config.get(&rank).cloned().unwrap_or_default();
        if !gate.passes(&q) {
            return;
        }
    }
    let session_done = !state().asked_this_session.insert(rank);
    let mut tasks = Vec::new();
    for s in services {
        let key = (rank, s.clone());
        let ask = if session_done {
            false
        } else if r.actions_once {
            state().asked.insert(key.clone())
        } else {
            true
        };
        state().matched.insert((rank, s.clone(), r.path.clone()));
        let (conn, q, deliver) = (conn.clone(), q.clone(), deliver.clone());
        tasks.push(crate::bus::spawn(async move {
            if ask
                && let Some(a) = call::<Vec<RemoteAction>>(&conn, &s, &r.path, "Actions", &()).await
            {
                state().actions.insert(key.clone(), a);
            }
            let Some(raw) =
                call::<Vec<RemoteMatch>>(&conn, &s, &r.path, "Match", &(q.as_str(),)).await
            else {
                return;
            };
            let actions = state().actions.get(&key).cloned().unwrap_or_default();
            deliver(convert(r, &s, raw, &actions));
        }));
    }
    for t in tasks {
        t.await;
    }
}

/// The `done` callback, taken by whichever runner answers last.
type Done = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Asks every runner in `runners` that `q` passes the gate of. `deliver`
/// gets each service's matches; `done` runs once all have answered.
/// Returns whether any runner was asked (`done` runs either way).
pub fn query_in(
    runners: &'static [Runner],
    q: &str,
    deliver: impl Fn(Vec<Match>) + Send + Sync + 'static,
    done: impl FnOnce() + Send + 'static,
) -> bool {
    let asked: Vec<&'static Runner> = runners
        .iter()
        .filter(|r| r.api2 || r.gate.passes(q))
        .collect();
    let done: Done = Arc::new(Mutex::new(Some(Box::new(done))));
    let finish = {
        let done = done.clone();
        move || {
            if let Some(f) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                f();
            }
        }
    };
    if asked.is_empty() {
        finish();
        return false;
    }
    let left = Arc::new(AtomicUsize::new(asked.len()));
    let deliver: Arc<dyn Fn(Vec<Match>) + Send + Sync> = Arc::new(deliver);
    for r in asked {
        let (q, deliver, left, finish) =
            (q.to_owned(), deliver.clone(), left.clone(), finish.clone());
        crate::bus::spawn(async move {
            match_runner(r, q, deliver).await;
            if left.fetch_sub(1, Ordering::AcqRel) == 1 {
                finish();
            }
        })
        .detach();
    }
    true
}

/// `query_in` over the installed runners.
pub fn query(
    q: &str,
    deliver: impl Fn(Vec<Match>) + Send + Sync + 'static,
    done: impl FnOnce() + Send + 'static,
) -> bool {
    query_in(runners(), q, deliver, done)
}

/// The end of a match session (the launcher closed): `Teardown()` to
/// every service asked this session, and actions may be asked again.
pub fn teardown() {
    let matched: Vec<_> = {
        let mut s = state();
        s.asked_this_session.clear();
        s.matched.drain().collect()
    };
    for (_, service, path) in matched {
        crate::bus::call_noreply(
            crate::bus::Bus::Session,
            service,
            path,
            IFACE,
            "Teardown",
            (),
        );
    }
}

/// `DBusRunner::run`: an xdg-activation token for the service, then
/// `Run(matchId, actionId)`. The token comes from the compositor over its
/// socket (a short blocking request, so on a thread of its own).
pub fn run(service: &str, path: &str, id: &str, action: Option<&str>) {
    let call = RunCall {
        service: service.to_owned(),
        path: path.to_owned(),
        id: id.to_owned(),
        action: action.unwrap_or("").to_owned(),
    };
    let _ = crate::thread::Builder::new()
        .name("caelum-runner-run".into())
        .spawn(move || send_run(call, crate::apps::activation_token()));
}

struct RunCall {
    service: String,
    path: String,
    id: String,
    action: String,
}

/// `SetActivationToken(token)` when there is a token, then `Run`: sent in
/// that order on one connection, no replies awaited (KRunner's
/// `QDBus::NoBlock` calls).
fn send_run(c: RunCall, token: Option<String>) {
    crate::bus::spawn(async move {
        let Ok(conn) = crate::bus::connection(crate::bus::Bus::Session).await else {
            return;
        };
        if let Some(t) = token {
            send(&conn, &c.service, &c.path, "SetActivationToken", &(t,)).await;
        }
        send(&conn, &c.service, &c.path, "Run", &(c.id, c.action)).await;
    })
    .detach();
}

async fn send(
    conn: &zbus::Connection,
    service: &str,
    path: &str,
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) {
    let msg = zbus::Message::method_call(path, method)
        .and_then(|b| b.destination(service))
        .and_then(|b| b.interface(IFACE))
        .and_then(|b| b.build(body));
    if let Ok(m) = msg {
        let _ = conn.send(&m).await;
    }
}

#[cfg(test)]
mod tests;
