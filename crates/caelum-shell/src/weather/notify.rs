//! Which weather notifications are due, with the original's rules and
//! words: today and tomorrow summaries, rain and snow starting or ending,
//! the UV index, geomagnetic activity, and public alerts (repeating until
//! dismissed or postponed).
//!
//! The engine is pure: [`Engine::evaluate`] takes the clock and a snapshot
//! and returns notices; the service sends them. Its state (which notices
//! were sent, what was done with each alert) persists in
//! `~/.local/state/caelum/weather-notify.json`, so a restart repeats
//! nothing; on first run it starts from the Plasma widget's own record.

use super::model::{Alert, color_priority, g_scale, kp_for_date};
use super::text::{condition, icon_name, js_number};
use super::time::{Date, Local};
use super::{NotifySettings, Options, Weather};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Which notification a notice replaces (one per kind, as the original
/// keeps one notification object per kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Alert,
    Today,
    Tomorrow,
    Rain,
    Snow,
    Uv,
    Space,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub kind: Kind,
    pub title: String,
    /// May hold `<b>` markup (alerts).
    pub body: String,
    /// An icon name or an absolute path.
    pub icon: String,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u8,
    /// Stays until acted on, with Dismiss and Postpone (repeating alerts).
    pub persistent: bool,
    /// The alert this notice is about.
    pub fingerprint: Option<String>,
}

/// What the original keeps per alert (its JSON field names, so its saved
/// state reads as is).
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AlertEntry {
    pub dismissed: bool,
    pub next_due_ms: i64,
    pub expires_ms: i64,
    pub shown_once: bool,
    pub awareness_type: u8,
}

/// The persisted state.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Once-only keys (`today:2026-12-12`, `rain-start:<ms>`) → when sent (ms).
    pub sent: BTreeMap<String, i64>,
    /// Alert fingerprint → entry.
    pub alerts: BTreeMap<String, AlertEntry>,
    /// The last UV notice: date and value, for "an increase from yesterday".
    pub uv_last: Option<(String, f64)>,
    /// The last geomagnetic notice: date and Kp.
    pub space_last: Option<(String, f64)>,
}

/// Sent keys older than this are forgotten.
const SENT_MAX_AGE_MS: i64 = 3 * 86_400_000;
/// Repeat interval for alert types without their own.
const DEFAULT_REPEAT_MIN: i64 = 30;
/// The original evaluated every 30 s; a repeat due within this is due now,
/// so repeats stay on the fetch grid instead of waking just after it.
const SLACK_MS: i64 = 30_000;

pub fn state_path() -> PathBuf {
    crate::files::state_dir().join("weather-notify.json")
}

impl State {
    /// The saved state, or on first run the Plasma widget's record from the
    /// imported config.
    pub fn load(options: &Options) -> State {
        match std::fs::read(state_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => State::from_plasma(options),
        }
    }

    pub fn from_plasma(o: &Options) -> State {
        fn json<T: serde::de::DeserializeOwned + Default>(o: &Options, k: &str) -> T {
            o.plasma(k)
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default()
        }
        let last = |date: &str, value: &str| {
            let d = o.plasma(date).filter(|d| Date::parse(d).is_some())?;
            let v: f64 = o.plasma(value)?.parse().ok()?;
            Some((d.to_owned(), v))
        };
        State {
            sent: json(o, "notificationSentKeys"),
            alerts: json(o, "alertNotificationState"),
            uv_last: last("notificationUvLastDate", "notificationUvLastValue"),
            space_last: last(
                "notificationSpaceWeatherLastDate",
                "notificationSpaceWeatherLastKp",
            ),
        }
    }

    pub fn save(&self) {
        if let Ok(bytes) = serde_json::to_vec(self)
            && let Err(e) = crate::files::write_atomic(&state_path(), &bytes)
        {
            eprintln!("caelum-shell: weather notifications: {e}");
        }
    }

    fn prune(&mut self, now_ms: i64) {
        self.sent.retain(|_, &mut t| t >= now_ms - SENT_MAX_AGE_MS);
        self.alerts
            .retain(|_, e| e.expires_ms == 0 || e.expires_ms >= now_ms);
    }
}

/// The notification rules with their state.
pub struct Engine {
    pub state: State,
    pub settings: NotifySettings,
    /// The original's alert icons live in the installed plasmoid.
    pub icon_dir: Option<PathBuf>,
    dirty: bool,
}

/// Where the original's bundled icons are installed, if they are.
pub fn plasmoid_icon_dir() -> Option<PathBuf> {
    let rel = "plasma/plasmoids/org.kde.plasma.advanced-weather-widget/contents/icons";
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::files::home().join(".local/share"));
    std::iter::once(data_home)
        .chain(
            std::env::var("XDG_DATA_DIRS")
                .unwrap_or_else(|_| "/usr/local/share:/usr/share".into())
                .split(':')
                .map(PathBuf::from),
        )
        .map(|d| d.join(rel))
        .find(|d| d.is_dir())
}

/// The local day's minute and date at `now_ms` for the forecast's offset.
fn local(now_ms: i64, offset: i32) -> Local {
    Local::from_unix(now_ms.div_euclid(1000), offset)
}

fn is_storm(code: i32) -> bool {
    matches!(code, 95 | 96 | 99)
}

fn is_snow(code: i32) -> bool {
    (71..=77).contains(&code) || code == 85 || code == 86
}

fn is_rain_or_storm(code: i32) -> bool {
    is_storm(code) || (51..=67).contains(&code) || (80..=82).contains(&code)
}

/// One hour of the rain/snow window.
#[derive(Clone, Copy, Debug)]
struct Sample {
    ms: i64,
    code: i32,
    wet: bool,
    snow: bool,
}

/// The next change of `field` after now: `(time, code, code before)`.
fn transition(
    samples: &[Sample],
    now_ms: i64,
    want_start: bool,
    field: fn(&Sample) -> bool,
) -> Option<(i64, i32, i32)> {
    let past = samples.iter().take_while(|s| s.ms <= now_ms).last();
    let (mut active, mut prev_code) = past.map_or((false, -1), |s| (field(s), s.code));
    if !want_start && !active {
        return None;
    }
    for s in samples.iter().filter(|s| s.ms > now_ms) {
        let now_active = field(s);
        if want_start && !active && now_active || !want_start && active && !now_active {
            return Some((s.ms, s.code, prev_code));
        }
        active = now_active;
        prev_code = s.code;
    }
    None
}

fn day_part(target_ms: i64, now_ms: i64, offset: i32) -> &'static str {
    if target_ms - now_ms <= 3 * 3_600_000 {
        return "in the next hours";
    }
    match local(target_ms, offset).hour() {
        6..12 => "this morning",
        12..18 => "this afternoon",
        _ => "tonight",
    }
}

fn lowercase_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

fn condition_priority(code: i32) -> i32 {
    match code {
        95 | 96 | 99 => 6,
        // 80–82 (showers) fall in the snow band here, as in the original.
        71..=86 => 5,
        51..=67 => 4,
        45 | 48 => 3,
        3 => 2,
        2 => 1,
        _ => 0,
    }
}

fn condition_phrase(code: i32) -> &'static str {
    match code {
        96 | 99 => "showers and thunderstorms",
        95 => "thunderstorms",
        85 | 86 => "snow showers",
        71..=77 => "snow",
        80..=82 => "showers",
        56 | 57 | 66 | 67 => "freezing rain",
        61..=65 => "rain",
        51 | 53 | 55 => "drizzle",
        45 | 48 => "fog",
        3 => "overcast skies",
        2 => "cloudy skies",
        1 => "a few clouds",
        _ => "clear skies",
    }
}

fn trend(curr: f64, last: Option<&(String, f64)>, today: Date) -> &'static str {
    match last {
        Some((d, prev)) if *d == today.pred().iso() && *prev >= 0.0 => {
            if curr > prev + 0.05 {
                "an increase from yesterday"
            } else if curr < prev - 0.05 {
                "a decrease from yesterday"
            } else {
                "similar to yesterday"
            }
        }
        _ => "",
    }
}

fn uv_level(uv: f64) -> &'static str {
    if uv <= 2.0 {
        "low"
    } else if uv <= 5.0 {
        "moderate"
    } else if uv <= 7.0 {
        "high"
    } else if uv <= 10.0 {
        "very high"
    } else {
        "extreme"
    }
}

fn kp_level(g: &str) -> &'static str {
    match g
        .trim()
        .trim_start_matches(['G', 'g'])
        .parse::<u8>()
        .unwrap_or(0)
    {
        0 => "quiet",
        1 => "minor",
        2 => "moderate",
        3 => "strong",
        4 => "severe",
        _ => "extreme",
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn severity_label(s: &str) -> String {
    match s.trim().to_lowercase().as_str() {
        "extreme" => "EXTREME".into(),
        "severe" | "red" => "SEVERE".into(),
        "moderate" | "orange" => "MODERATE".into(),
        "minor" | "yellow" => "MINOR".into(),
        "unknown" => "UNKNOWN".into(),
        "green" => "MINIMAL".into(),
        _ => s.to_uppercase(),
    }
}

fn severity_mark(color: &str, severity: &str) -> &'static str {
    if severity.eq_ignore_ascii_case("extreme") {
        return "🟣";
    }
    match color.to_lowercase().as_str() {
        "red" => "🔴",
        "orange" => "🟠",
        "yellow" => "🟡",
        _ => "",
    }
}

/// `12/12/26 1:05 PM` (US) or `2026-12-12 13:05`.
fn stamp(iso: &str, offset: i32, h12: bool) -> String {
    let Some(t) = super::time::parse_instant(iso) else {
        return String::new();
    };
    let l = Local::from_unix(t, offset);
    let d = l.date;
    if h12 {
        format!(
            "{}/{}/{:02} {}",
            d.month,
            d.day,
            d.year.rem_euclid(100),
            super::time::clock(l.minute, true)
        )
    } else {
        format!("{} {}", d.iso(), super::time::clock(l.minute, false))
    }
}

impl Engine {
    pub fn new(options: &Options) -> Engine {
        Engine {
            state: State::load(options),
            settings: options.notifications(),
            icon_dir: plasmoid_icon_dir(),
            dirty: false,
        }
    }

    /// Saves the state if it changed since the last save.
    pub fn save_if_changed(&mut self) {
        if std::mem::take(&mut self.dirty) {
            self.state.save();
        }
    }

    fn once(&mut self, key: String, now_ms: i64) -> bool {
        if self.state.sent.contains_key(&key) {
            return false;
        }
        self.state.sent.insert(key, now_ms);
        self.dirty = true;
        true
    }

    fn type_setting(&self, kind: u8) -> (bool, i64) {
        let t = if kind == 12 { 10 } else { kind };
        let s = (t != 0)
            .then(|| self.settings.alert_types.get(&t.to_string()))
            .flatten();
        let enabled = s.and_then(|s| s.enabled).unwrap_or(true);
        let minutes = s
            .and_then(|s| s.minutes.as_ref())
            .and_then(|m| {
                m.as_i64()
                    .or_else(|| m.as_str().and_then(|v| v.trim().parse().ok()))
            })
            .unwrap_or(DEFAULT_REPEAT_MIN);
        (t == 0 || enabled, minutes.clamp(1, 720))
    }

    fn color_allowed(&self, a: &Alert) -> bool {
        let s = &self.settings;
        if a.severity.eq_ignore_ascii_case("extreme") {
            return s.alert_purple;
        }
        match a.color.to_lowercase().as_str() {
            "red" => s.alert_red,
            "orange" => s.alert_orange,
            "yellow" => s.alert_yellow,
            _ => true,
        }
    }

    fn alert_icon(&self, kind: u8) -> String {
        let named = match kind {
            2 | 9 => Some("weather-snow"),
            3 => Some("weather-storm"),
            4 => Some("weather-fog"),
            10 | 12 => Some("weather-showers"),
            _ => None,
        };
        if let Some(n) = named {
            return n.into();
        }
        let stem = match kind {
            1 => "strong-wind",
            5 => "hot",
            6 => "snowflake-cold",
            7 => "small-craft-advisory",
            8 => "fire",
            11 => "flood",
            _ => "storm-warning",
        };
        self.bundled(stem)
    }

    /// A bundled flat-colour icon of the original, else a theme icon.
    fn bundled(&self, stem: &str) -> String {
        self.icon_dir
            .as_ref()
            .map(|d| d.join(format!("flat-color/32/wi-{stem}.svg")))
            .filter(|p| p.is_file())
            .map_or_else(
                || "weather-storm".into(),
                |p| p.to_string_lossy().into_owned(),
            )
    }

    fn alert_notice(&self, a: &Alert, w: &Weather, offset: i32) -> Notice {
        let loc = w.location.name.trim();
        let loc = if loc.is_empty() { "your location" } else { loc };
        let title = match a.area.trim() {
            "" => loc.to_owned(),
            area => format!("{loc}, {area}"),
        };
        let mut lines = Vec::new();
        let severity = if a.severity.trim().is_empty() {
            a.color.trim()
        } else {
            a.severity.trim()
        };
        if !severity.is_empty() {
            let mark = severity_mark(&a.color, &a.severity);
            let mark = if mark.is_empty() {
                String::new()
            } else {
                format!("{mark} ")
            };
            lines.push(format!(
                "<b>Severity:</b> {mark}{}",
                escape(&severity_label(severity))
            ));
        }
        let name = [&a.display_name, &a.headline]
            .into_iter()
            .find(|s| !s.is_empty());
        lines.push(format!(
            "<b>Headline:</b> {}",
            escape(name.map_or("Weather alert", |s| s.as_str()))
        ));
        let h12 = w.units.h12;
        let onset = stamp(
            if a.onset.is_empty() {
                &a.effective
            } else {
                &a.onset
            },
            offset,
            h12,
        );
        let expires = stamp(&a.expires, offset, h12);
        let range = match (onset.is_empty(), expires.is_empty()) {
            (false, false) => format!("{onset} – {expires}"),
            (false, true) => format!("from {onset}"),
            (true, false) => format!("until {expires}"),
            (true, true) => String::new(),
        };
        if !range.is_empty() {
            lines.push(format!("<b>Effective:</b> {range}"));
        }
        if !a.instruction.trim().is_empty() {
            lines.push(format!(
                "<b>Instruction:</b> {}",
                escape(a.instruction.trim())
            ));
        }
        let provider = if a.sender_name.trim().is_empty() {
            a.source.trim()
        } else {
            a.sender_name.trim()
        };
        if !provider.is_empty() {
            lines.push(format!("<b>Provider:</b> {}", escape(provider)));
        }
        let urgency = if self.settings.alert_critical || color_priority(&a.color) >= 3 {
            2
        } else if color_priority(&a.color) >= 1 {
            1
        } else {
            0
        };
        Notice {
            kind: Kind::Alert,
            title,
            body: lines.join("\n"),
            icon: self.alert_icon(a.awareness_type),
            urgency,
            persistent: self.settings.alert_repeat,
            fingerprint: Some(a.fingerprint()),
        }
    }

    fn alerts(&mut self, w: &Weather, now_ms: i64, offset: i32, out: &mut Vec<Notice>) {
        if !self.settings.alerts {
            if !self.state.alerts.is_empty() {
                self.state.alerts.clear();
                self.dirty = true;
            }
            return;
        }
        let now = now_ms.div_euclid(1000);
        for a in &w.alerts {
            if !a.active(now) || !self.color_allowed(a) {
                continue;
            }
            let (enabled, repeat_min) = self.type_setting(a.awareness_type);
            if !enabled {
                continue;
            }
            let fp = a.fingerprint();
            let expires_ms = a.expires_unix().map_or(0, |e| e * 1000);
            let fresh = !self.state.alerts.contains_key(&fp);
            let repeat = self.settings.alert_repeat;
            let entry = self.state.alerts.entry(fp).or_default();
            if entry.expires_ms != expires_ms || entry.awareness_type != a.awareness_type {
                entry.expires_ms = expires_ms;
                entry.awareness_type = a.awareness_type;
                self.dirty = true;
            }
            let due =
                fresh || (repeat && !entry.dismissed && now_ms + SLACK_MS >= entry.next_due_ms);
            if due {
                entry.shown_once = true;
                entry.next_due_ms = now_ms + repeat_min * 60_000;
                self.dirty = true;
                out.push(self.alert_notice(a, w, offset));
            }
        }
    }

    /// Dismiss: no repeats for this alert.
    pub fn dismiss(&mut self, fingerprint: &str) {
        if let Some(e) = self.state.alerts.get_mut(fingerprint) {
            e.dismissed = true;
            self.dirty = true;
        }
    }

    /// Postpone: next reminder halfway to the alert's end, between a minute
    /// and the type's repeat interval.
    pub fn postpone(&mut self, fingerprint: &str, now_ms: i64) {
        let Some(kind) = self.state.alerts.get(fingerprint).map(|e| e.awareness_type) else {
            return;
        };
        let max_ms = self.type_setting(kind).1 * 60_000;
        let e = self
            .state
            .alerts
            .get_mut(fingerprint)
            .expect("checked above");
        let until = e.expires_ms - now_ms;
        let wait = if e.expires_ms == 0 || until <= 0 {
            max_ms
        } else {
            max_ms.min((until / 2).max(60_000))
        };
        e.dismissed = false;
        e.next_due_ms = now_ms + wait;
        self.dirty = true;
    }

    /// Every notice due at `now_ms`, in the original's order.
    pub fn evaluate(&mut self, w: &Weather, now_ms: i64) -> Vec<Notice> {
        let mut out = Vec::new();
        let Some(f) = &w.forecast else {
            return out;
        };
        let offset = f.utc_offset;
        let now_local = local(now_ms, offset);
        let loc = w.location.name.trim();
        let loc = if loc.is_empty() { "your location" } else { loc }.to_owned();
        let night = w.is_night(now_ms.div_euclid(1000));
        let s = self.settings.clone();

        self.alerts(w, now_ms, offset, &mut out);

        let high_low = |label: &str, cond: &str, d: &super::Day| {
            format!(
                "{label} will be {} with a low of {} and a high of {}.",
                lowercase_first(cond),
                w.units.temp(d.min),
                w.units.temp(d.max)
            )
        };
        if let (Some(t), Some(d)) = (s.today, f.days.first())
            && now_local.minute >= t
            && self.once(format!("today:{}", d.date.iso()), now_ms)
        {
            out.push(Notice {
                kind: Kind::Today,
                title: format!("{loc} - Today"),
                body: high_low("Today", condition(d.code, false), d),
                icon: icon_name(d.code, night, false),
                urgency: 1,
                persistent: false,
                fingerprint: None,
            });
        }

        // Today and tomorrow, hour by hour.
        let tomorrow_date = now_local.date.succ();
        let samples: Vec<Sample> = f
            .hours
            .iter()
            .filter(|h| h.local.date == now_local.date || h.local.date == tomorrow_date)
            .map(|h| Sample {
                ms: h.time * 1000,
                code: h.code,
                wet: is_rain_or_storm(h.code) || (!is_snow(h.code) && h.precip_mm >= 0.2),
                snow: is_snow(h.code),
            })
            .collect();

        if let (Some(t), Some(d)) = (s.tomorrow, f.days.get(1))
            && now_local.minute >= t
            && self.once(format!("tomorrow:{}", d.date.iso()), now_ms)
        {
            // The most notable part of the day, if notable (fog or worse).
            let parts = [
                ("Morning", 6..12),
                ("Afternoon", 12..18),
                ("Tonight", 18..24),
            ];
            let mut winner: Option<(&str, i32, i32)> = None;
            for (label, range) in parts {
                let best = f
                    .hours_on(d.date)
                    .filter(|h| range.contains(&h.local.hour()))
                    .fold(None, |b: Option<(i32, i32)>, h| {
                        let p = condition_priority(h.code);
                        if b.is_none_or(|(bp, _)| p > bp) {
                            Some((p, h.code))
                        } else {
                            b
                        }
                    });
                if let Some((p, code)) = best
                    && p >= 3
                    && winner.is_none_or(|(_, wp, _)| p > wp)
                {
                    winner = Some((label, p, code));
                }
            }
            let cond = match winner {
                Some((label, _, code)) => format!("{label} {}", condition_phrase(code)),
                None => condition(d.code, false).to_owned(),
            };
            out.push(Notice {
                kind: Kind::Tomorrow,
                title: format!("{loc} - Tomorrow"),
                body: high_low("Tomorrow", &cond, d),
                icon: icon_name(d.code, false, false),
                urgency: 1,
                persistent: false,
                fingerprint: None,
            });
        }

        // Rain and snow, up to tomorrow 06:00.
        let cutoff = (now_local.date.days() * 86_400 - i64::from(offset) + 30 * 3600) * 1000;
        for (enabled, snow) in [(s.rain, false), (s.snow, true)] {
            if !enabled || samples.is_empty() {
                continue;
            }
            let field: fn(&Sample) -> bool = if snow { |s| s.snow } else { |s| s.wet };
            let start = transition(&samples, now_ms, true, field).filter(|e| e.0 < cutoff);
            let end = transition(&samples, now_ms, false, field).filter(|e| e.0 < cutoff);
            let (prefix, kind) = if snow {
                ("snow", Kind::Snow)
            } else {
                ("rain", Kind::Rain)
            };
            let label = |code: i32| {
                if snow {
                    "Snow"
                } else if is_storm(code) {
                    "Thunderstorms"
                } else {
                    "Rain"
                }
            };
            if let Some((t, code, _)) = start.filter(|s| end.is_none_or(|e| s.0 <= e.0)) {
                if self.once(format!("{prefix}-start:{t}"), now_ms) {
                    let l = label(code);
                    out.push(Notice {
                        kind,
                        title: format!("{l} expected"),
                        body: format!("{l} possible {}.", day_part(t, now_ms, offset)),
                        icon: icon_name(code, night, false),
                        urgency: 1,
                        persistent: false,
                        fingerprint: None,
                    });
                }
            } else if let Some((t, _, prev)) = end
                && self.once(format!("{prefix}-end:{t}"), now_ms)
            {
                let l = label(prev);
                out.push(Notice {
                    kind,
                    title: format!("{l} ending"),
                    body: format!("{l} expected to end {}.", day_part(t, now_ms, offset)),
                    icon: icon_name(prev, night, false),
                    urgency: 1,
                    persistent: false,
                    fingerprint: None,
                });
            }
        }

        if let (Some(t), Some(d)) = (s.uv, f.days.first())
            && now_local.minute >= t
        {
            let uv = if d.uv_max.is_nan() {
                f.current.uv
            } else {
                d.uv_max
            };
            if !uv.is_nan() && self.once(format!("uv-today:{}", d.date.iso()), now_ms) {
                let tr = trend(uv, self.state.uv_last.as_ref(), d.date);
                let mut body = format!(
                    "UV will be {} ({})",
                    uv_level(uv),
                    js_number((uv * 10.0).round() / 10.0)
                );
                if !tr.is_empty() {
                    body = format!("{body}, {tr}");
                }
                self.state.uv_last = Some((d.date.iso(), uv));
                out.push(Notice {
                    kind: Kind::Uv,
                    title: "UV index".into(),
                    body: body + ".",
                    icon: "weather-clear".into(),
                    urgency: 1,
                    persistent: false,
                    fingerprint: None,
                });
            }
        }

        if let Some(t) = s.space
            && now_local.minute >= t
        {
            let today = now_local.date;
            let forecast = kp_for_date(&w.kp_forecast, today);
            let current = w.space.as_ref().map(|s| s.kp).filter(|k| !k.is_nan());
            let kp = forecast.map(|f| f.0).or(current);
            if let Some(kp) = kp
                && self.once(format!("space-today:{}", today.iso()), now_ms)
            {
                let g = forecast.map_or_else(|| g_scale(kp).to_owned(), |f| f.1.to_owned());
                let tr = trend(kp, self.state.space_last.as_ref(), today);
                let mut body =
                    format!("Geomagnetic activity will be {} (Kp {kp:.1})", kp_level(&g));
                if !tr.is_empty() {
                    body = format!("{body}, {tr}");
                }
                self.state.space_last = Some((today.iso(), kp));
                out.push(Notice {
                    kind: Kind::Space,
                    title: "Geomagnetic activity".into(),
                    body: body + ".",
                    icon: "weather-clear-night".into(),
                    urgency: 1,
                    persistent: false,
                    fingerprint: None,
                });
            }
        }

        let before = (self.state.sent.len(), self.state.alerts.len());
        self.state.prune(now_ms);
        if before != (self.state.sent.len(), self.state.alerts.len()) {
            self.dirty = true;
        }
        out
    }

    /// Whether the geomagnetic notice is due today and still unsent (so the
    /// service fetches NOAA's Kp forecast for it).
    pub fn wants_kp(&self, w: &Weather, now_ms: i64) -> bool {
        let (Some(t), Some(f)) = (self.settings.space, &w.forecast) else {
            return false;
        };
        let l = local(now_ms, f.utc_offset);
        l.minute >= t
            && !self
                .state
                .sent
                .contains_key(&format!("space-today:{}", l.date.iso()))
    }

    /// The next instant after `now_ms` at which a notice could become due
    /// that the fetch schedule does not already cover: daily times off the
    /// 15 min grid, alert repeats and postpones, alerts starting.
    pub fn next_instant(&self, w: &Weather, now_ms: i64, grid_ms: i64) -> Option<i64> {
        let f = w.forecast.as_ref()?;
        let offset = i64::from(f.utc_offset);
        let mut best: Option<i64> = None;
        let mut consider = |t: i64| {
            // On the grid, the fetch at the slot start covers it.
            if t > now_ms && t.rem_euclid(grid_ms) != 0 {
                best = Some(best.map_or(t, |b: i64| b.min(t)));
            }
        };
        let today = local(now_ms, f.utc_offset).date;
        for (minute, key) in [
            (self.settings.today, "today"),
            (self.settings.tomorrow, "tomorrow"),
            (self.settings.uv, "uv-today"),
            (self.settings.space, "space-today"),
        ] {
            let Some(m) = minute else { continue };
            for day in [today, today.succ()] {
                let t = (day.days() * 86_400 + i64::from(m) * 60 - offset) * 1000;
                let date = if key == "tomorrow" { day.succ() } else { day };
                if !self
                    .state
                    .sent
                    .contains_key(&format!("{key}:{}", date.iso()))
                {
                    consider(t);
                    break;
                }
            }
        }
        if self.settings.alerts {
            for a in &w.alerts {
                if let Some(onset) = a.onset_unix() {
                    consider(onset * 1000);
                }
                if let Some(e) = self.state.alerts.get(&a.fingerprint())
                    && self.settings.alert_repeat
                    && !e.dismissed
                {
                    consider(e.next_due_ms - SLACK_MS);
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::parse_forecast;
    use super::super::model::tests::FORECAST;
    use super::*;
    use crate::weather::{Location, Units};

    fn weather() -> Weather {
        Weather {
            location: Location {
                name: "Detroit, United States".into(),
                ..Location::default()
            },
            units: Units {
                imperial: true,
                h12: true,
            },
            forecast: parse_forecast(&serde_json::from_str(FORECAST).unwrap()),
            ..Weather::default()
        }
    }

    fn engine() -> Engine {
        Engine {
            state: State::default(),
            settings: NotifySettings::default(),
            icon_dir: None,
            dirty: false,
        }
    }

    fn at(s: &str) -> i64 {
        super::super::time::parse_instant(s).unwrap() * 1000
    }

    #[test]
    fn daily_notices_once_after_their_time() {
        let w = weather();
        let mut e = engine();
        // 07:59 local: nothing; the rain start tomorrow is past the cutoff.
        let early = e.evaluate(&w, at("2026-12-12T07:59:00-05:00"));
        assert!(early.is_empty(), "{early:?}");
        let n = e.evaluate(&w, at("2026-12-12T08:00:02-05:00"));
        let kinds: Vec<Kind> = n.iter().map(|n| n.kind).collect();
        assert_eq!(kinds, [Kind::Today, Kind::Uv]);
        assert_eq!(n[0].title, "Detroit, United States - Today");
        assert_eq!(
            n[0].body,
            "Today will be overcast with a low of 34° and a high of 47°."
        );
        assert_eq!(n[0].icon, "weather-many-clouds");
        assert_eq!(n[1].body, "UV will be moderate (2.6).");
        assert!(e.evaluate(&w, at("2026-12-12T08:15:02-05:00")).is_empty());
        let n = e.evaluate(&w, at("2026-12-12T20:00:02-05:00"));
        // Tomorrow 14:00 has code 63 (rain, priority 4): the afternoon. Its
        // rain start is past tomorrow 06:00, so no rain notice yet.
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].kind, Kind::Tomorrow);
        assert_eq!(
            n[0].body,
            "Tomorrow will be afternoon rain with a low of 38° and a high of 43°."
        );
        // The next day's UV compares with this one.
        assert_eq!(e.state.uv_last, Some(("2026-12-12".into(), 2.6)));
    }

    #[test]
    fn rain_start_and_end() {
        let mut w = weather();
        let f = w.forecast.as_mut().unwrap();
        let base = f.hours[0].clone();
        f.hours = (0..24)
            .map(|h| {
                let mut x = base.clone();
                x.local.minute = h * 60;
                x.time = x.local.to_unix(f.utc_offset);
                x.code = if (15..18).contains(&h) { 95 } else { 3 };
                x.precip_mm = 0.0;
                x
            })
            .collect();
        let mut e = engine();
        e.settings.today = None;
        e.settings.uv = None;
        let n = e.evaluate(&w, at("2026-12-12T09:00:02-05:00"));
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Thunderstorms expected");
        assert_eq!(n[0].body, "Thunderstorms possible this afternoon.");
        assert!(
            e.state
                .sent
                .contains_key(&format!("rain-start:{}", at("2026-12-12T15:00:00-05:00")))
        );
        assert!(e.evaluate(&w, at("2026-12-12T13:00:02-05:00")).is_empty());
        let n = e.evaluate(&w, at("2026-12-12T15:30:02-05:00"));
        assert_eq!(n[0].title, "Thunderstorms ending");
        assert_eq!(
            n[0].body,
            "Thunderstorms expected to end in the next hours."
        );
    }

    fn alert() -> Alert {
        Alert {
            headline: "Winter Storm Warning issued".into(),
            display_name: "Winter Storm Warning".into(),
            severity: "Severe".into(),
            color: "red".into(),
            awareness_type: 2,
            area: "Wayne".into(),
            onset: "2026-12-12T03:00:00-05:00".into(),
            effective: "2026-12-12T03:00:00-05:00".into(),
            expires: "2026-12-13T18:00:00-05:00".into(),
            instruction: "Stay <home>.".into(),
            source: "FOSS Public Alert Server".into(),
            sender_name: "NWS Detroit MI".into(),
            ..Alert::default()
        }
    }

    #[test]
    fn alerts_repeat_until_dismissed() {
        let mut w = weather();
        w.alerts = vec![alert()];
        let mut e = engine();
        e.settings.today = None;
        e.settings.uv = None;
        let t0 = at("2026-12-12T09:00:02-05:00") + 600;
        let n = e.evaluate(&w, t0);
        assert_eq!(n.len(), 1);
        let a = &n[0];
        assert_eq!(a.title, "Detroit, United States, Wayne");
        assert_eq!(
            a.body,
            "<b>Severity:</b> 🔴 SEVERE\n<b>Headline:</b> Winter Storm Warning\n\
             <b>Effective:</b> 12/12/26 3:00 AM – 12/13/26 6:00 PM\n\
             <b>Instruction:</b> Stay &lt;home&gt;.\n<b>Provider:</b> NWS Detroit MI"
        );
        assert_eq!(
            (a.urgency, a.persistent, a.icon.as_str()),
            (2, true, "weather-snow")
        );
        // Not again at the next fetch, again 30 min on (the fetch at :30:02
        // is within the slack of :30:02.6).
        assert!(e.evaluate(&w, t0 + 15 * 60_000 - 600).is_empty());
        assert_eq!(e.evaluate(&w, t0 + 30 * 60_000 - 600).len(), 1);
        let fp = alert().fingerprint();
        e.dismiss(&fp);
        assert!(e.evaluate(&w, t0 + 120 * 60_000).is_empty());
        // Postpone: min(30 min, max(1 min, half the time left)).
        let t1 = at("2026-12-13T17:50:00-05:00");
        e.postpone(&fp, t1);
        assert_eq!(e.state.alerts[&fp].next_due_ms, t1 + 5 * 60_000);
        assert_eq!(
            e.next_instant(&w, t1, 900_000),
            Some(t1 + 5 * 60_000 - SLACK_MS)
        );
        // Expired alerts are forgotten.
        e.evaluate(&w, at("2026-12-14T00:00:00-05:00"));
        assert!(e.state.alerts.is_empty());
    }

    #[test]
    fn seeded_from_plasma_and_next_instants() {
        let mut o = Options::default();
        let today = "today:2026-12-12".to_owned();
        o.plasma_config.insert(
            "General/notificationSentKeys".into(),
            format!("{{\"{today}\":{}}}", at("2026-12-12T08:00:30-05:00")),
        );
        o.plasma_config
            .insert("General/notificationUvLastDate".into(), "2026-12-11".into());
        o.plasma_config
            .insert("General/notificationUvLastValue".into(), "2.1".into());
        o.plasma_config
            .insert("General/notificationTodayTime".into(), "07:10".into());
        let s = State::from_plasma(&o);
        assert!(s.sent.contains_key(&today));
        let mut e = Engine {
            state: s,
            settings: o.notifications(),
            icon_dir: None,
            dirty: false,
        };
        let w = weather();
        let now = at("2026-12-12T06:00:00-05:00");
        // Today's summary went out under Plasma; 07:10 tomorrow is next
        // (08:00 and 20:00 are on the fetch grid).
        assert_eq!(
            e.next_instant(&w, now, 900_000),
            Some(at("2026-12-13T07:10:00-05:00"))
        );
        let n = e.evaluate(&w, at("2026-12-12T08:00:02-05:00"));
        assert_eq!(n.len(), 1);
        assert_eq!(
            n[0].body,
            "UV will be moderate (2.6), an increase from yesterday."
        );
    }
}
