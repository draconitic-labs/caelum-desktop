//! Public alerts in CAP 1.2 (as served by the FOSS Public Alert Server),
//! reduced to the fields the views and notifications use, with the same
//! rules as the original: actual alerts only, cancellations and expired or
//! green alerts dropped, and only alerts whose area contains the location.

use super::model::Alert;
use super::time::parse_instant;
use quick_xml::Reader;
use quick_xml::events::Event;

/// A parsed XML element: local name, direct text, child elements.
#[derive(Debug, Default)]
struct Node {
    name: String,
    text: String,
    children: Vec<Node>,
}

impl Node {
    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Trimmed text of the first child `name` (with its descendants' text).
    fn text_of(&self, name: &str) -> String {
        self.all(name)
            .next()
            .map(|n| n.full_text().trim().to_owned())
            .unwrap_or_default()
    }

    fn texts_of(&self, name: &str) -> Vec<String> {
        self.all(name)
            .map(|n| n.full_text().trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn full_text(&self) -> String {
        let mut s = self.text.clone();
        for c in &self.children {
            s.push_str(&c.full_text());
        }
        s
    }
}

fn local(name: &[u8]) -> String {
    let n = name.rsplit(|&b| b == b':').next().unwrap_or(name);
    String::from_utf8_lossy(n).into_owned()
}

/// Parses a document into its root element.
fn parse_xml(xml: &str) -> Option<Node> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<Node> = Vec::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => stack.push(Node {
                name: local(e.name().as_ref()),
                ..Node::default()
            }),
            Event::Empty(e) => {
                let node = Node {
                    name: local(e.name().as_ref()),
                    ..Node::default()
                };
                match stack.last_mut() {
                    Some(p) => p.children.push(node),
                    None => return Some(node),
                }
            }
            Event::Text(t) => {
                if let Some(p) = stack.last_mut() {
                    p.text.push_str(&t.xml10_content().ok()?);
                }
            }
            Event::GeneralRef(r) => {
                if let Some(p) = stack.last_mut() {
                    let name = r.decode().ok()?;
                    let ch = match &*name {
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "amp" => Some('&'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => r.resolve_char_ref().ok().flatten(),
                    };
                    if let Some(ch) = ch {
                        p.text.push(ch);
                    }
                }
            }
            Event::CData(c) => {
                if let Some(p) = stack.last_mut() {
                    p.text.push_str(&c.xml10_content().ok()?);
                }
            }
            Event::End(_) => {
                let node = stack.pop()?;
                match stack.last_mut() {
                    Some(p) => p.children.push(node),
                    None => return Some(node),
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// The awareness type (MeteoAlarm numbering) from free text, specific to
/// generic, for feeds without the `awareness_type` parameter (NWS).
pub fn awareness_from_text(text: &str) -> u8 {
    let has = |w: &str| text.contains(w);
    if has("tornado") {
        1
    } else if has("thunder") {
        3
    } else if has("blizzard") || has("snow") || has("ice") {
        2
    } else if has("avalanche") {
        9
    } else if has("coastal") || has("tsunami") || has("storm surge") {
        7
    } else if has("fire") || has("red flag") {
        8
    } else if has("fog") {
        4
    } else if has("heat") {
        5
    } else if has("cold") || has("freeze") || has("frost") || has("chill") {
        6
    } else if has("flood") {
        11
    } else if has("rain") {
        10
    } else if has("wind") {
        1
    } else {
        0
    }
}

/// Later of two ISO instants (by time, falling back to text order).
fn later(a: &str, b: &str) -> bool {
    match (parse_instant(a), parse_instant(b)) {
        (Some(x), Some(y)) => x > y,
        _ => a > b,
    }
}

fn earlier_iso(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => if later(a, b) { b } else { a }.to_owned(),
    }
}

fn point_in_polygon(lat: f64, lon: f64, poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (yi, xi) = poly[i];
        let (yj, xj) = poly[j];
        if (yi > lat) != (yj > lat) && lon < (xj - xi) * (lat - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (d_lat, d_lon) = ((lat2 - lat1).to_radians(), (lon2 - lon1).to_radians());
    let a = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().atan2((1.0 - a).sqrt())
}

fn pair(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once(',')?;
    Some((
        a.trim().parse().ok()?,
        b.trim().split(',').next()?.parse().ok()?,
    ))
}

fn area_contains(polys: &[String], circles: &[String], lat: f64, lon: f64) -> bool {
    polys.iter().any(|p| {
        let pts: Vec<_> = p.split_whitespace().filter_map(pair).collect();
        pts.len() >= 3 && point_in_polygon(lat, lon, &pts)
    }) || circles.iter().any(|c| {
        let mut parts = c.split_whitespace();
        match (
            parts.next().and_then(pair),
            parts.next().and_then(|r| r.parse::<f64>().ok()),
        ) {
            (Some((clat, clon)), Some(r)) => haversine_km(lat, lon, clat, clon) <= r,
            _ => false,
        }
    })
}

/// Parses one CAP document for a location; `None` when it does not apply
/// (not actual, cancelled, expired, green, or elsewhere).
pub fn parse(xml: &str, lat: f64, lon: f64, now: i64) -> Option<Alert> {
    let root = parse_xml(xml)?;
    let status = root.text_of("status");
    if !status.is_empty() && status != "Actual" {
        return None;
    }
    let infos: Vec<&Node> = root.all("info").collect();
    // A local-language block (not English) first, then English, then the first.
    let lang = |n: &&Node| n.text_of("language").to_lowercase();
    let info = infos
        .iter()
        .find(|n| {
            let l = lang(n);
            !l.is_empty() && !l.starts_with("en")
        })
        .or_else(|| infos.iter().find(|n| lang(n).starts_with("en")))
        .or_else(|| infos.first())?;

    let (mut color, mut level, mut kind, mut event_type) =
        (String::new(), 0i64, 0u8, String::new());
    let (mut expires, mut ending) = (String::new(), String::new());
    let mut areas: Vec<&Node> = Vec::new();
    let mut rtypes: Vec<String> = Vec::new();
    for inf in &infos {
        areas.extend(inf.all("area"));
        for rt in inf.texts_of("responseType") {
            if !rtypes.contains(&rt) {
                rtypes.push(rt);
            }
        }
        let e = inf.text_of("expires");
        if !e.is_empty() && (expires.is_empty() || later(&e, &expires)) {
            expires = e;
        }
        for p in inf.all("parameter") {
            let (name, value) = (p.text_of("valueName"), p.text_of("value"));
            if name.is_empty() || value.is_empty() {
                continue;
            }
            let mut parts = value.split(';').map(str::trim);
            match name.as_str() {
                "awareness_level" if color.is_empty() => {
                    level = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    color = parts.next().unwrap_or("").to_lowercase();
                }
                "awareness_type" if event_type.is_empty() => {
                    kind = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    event_type = parts.next().unwrap_or("").to_owned();
                }
                "eventEndingTime" if ending.is_empty() || later(&value, &ending) => ending = value,
                _ => {}
            }
        }
    }
    if rtypes.iter().any(|r| r == "AllClear") {
        return None;
    }
    // The real event end (NWS's `eventEndingTime`) beats `<expires>`, which
    // NWS uses as a refresh time.
    let alert_expires = [ending, info.text_of("expires"), expires]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if parse_instant(&alert_expires).is_some_and(|e| e < now) {
        return None;
    }
    if level <= 1 && color == "green" {
        return None;
    }
    let severity = info.text_of("severity");
    if color.is_empty() {
        color = match severity.to_lowercase().as_str() {
            "extreme" | "severe" => "red",
            "moderate" => "orange",
            "minor" => "yellow",
            _ => "",
        }
        .to_owned();
    }
    if kind == 0 {
        kind = ["event", "headline", "description"]
            .iter()
            .map(|k| awareness_from_text(&info.text_of(k).to_lowercase()))
            .find(|&k| k != 0)
            .unwrap_or(0);
    }

    let has_coords = lat.is_finite() && lon.is_finite();
    let mut matched: Vec<String> = Vec::new();
    let mut saw_geometry = false;
    for a in &areas {
        let (polys, circles) = (a.texts_of("polygon"), a.texts_of("circle"));
        saw_geometry |= !polys.is_empty() || !circles.is_empty();
        let desc = a.text_of("areaDesc");
        if has_coords && area_contains(&polys, &circles, lat, lon) && !matched.contains(&desc) {
            matched.push(desc);
        }
    }
    if has_coords && saw_geometry && matched.is_empty() {
        return None;
    }
    if matched.is_empty() {
        for a in &areas {
            let desc = a.text_of("areaDesc");
            if !desc.is_empty() && !matched.contains(&desc) {
                matched.push(desc);
            }
        }
    }

    let event = info.text_of("event");
    let headline = info.text_of("headline");
    let (onset, effective) = (info.text_of("onset"), info.text_of("effective"));
    let first = |xs: [&str; 3]| {
        xs.into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned()
    };
    Some(Alert {
        headline: first([&headline, &event, ""]),
        display_name: first([&event, &event_type, &headline]),
        severity,
        description: info.text_of("description"),
        event: first([&event, &event_type, ""]),
        area: matched.join(", "),
        color,
        awareness_type: kind,
        onset: earlier_iso(&onset, &effective),
        effective: first([&effective, &onset, ""]),
        expires: alert_expires,
        instruction: info.text_of("instruction"),
        web: info.text_of("web"),
        source: "FOSS Public Alert Server".into(),
        action: rtypes
            .iter()
            .filter(|r| *r != "AllClear")
            .cloned()
            .collect::<Vec<_>>()
            .join(", "),
        sender_name: info.text_of("senderName"),
    })
}

/// The area query's bounding box: ±0.05° around the location, four decimals.
pub fn area_query(base: &str, lat: f64, lon: f64) -> String {
    const PAD: f64 = 0.05;
    format!(
        "{base}/alert/area?min_lat={:.4}&max_lat={:.4}&min_lon={:.4}&max_lon={:.4}",
        lat - PAD,
        lat + PAD,
        lon - PAD,
        lon + PAD
    )
}

/// Keeps the first of alerts with the same name and onset, as the original.
pub fn dedup(alerts: &mut Vec<Alert>) {
    let mut seen = std::collections::HashSet::new();
    alerts.retain(|a| {
        let name = if a.display_name.is_empty() {
            &a.headline
        } else {
            &a.display_name
        };
        let onset = if a.onset.is_empty() {
            &a.effective
        } else {
            &a.onset
        };
        seen.insert(format!("{name}|{onset}"))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An NWS-style CAP document (made up, in NWS's shape).
    const NWS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
  <identifier>test-1</identifier><status>Actual</status><msgType>Alert</msgType>
  <info>
    <language>en-US</language><category>Met</category>
    <event>Winter Storm Warning</event><responseType>Prepare</responseType>
    <severity>Severe</severity>
    <effective>2026-12-12T03:00:00-05:00</effective>
    <onset>2026-12-12T18:00:00-05:00</onset>
    <expires>2026-12-12T12:00:00-05:00</expires>
    <senderName>NWS Detroit MI</senderName>
    <headline>Winter Storm Warning issued &amp; in effect</headline>
    <description>Heavy snow expected.</description>
    <instruction><![CDATA[Travel could be very difficult.]]></instruction>
    <parameter><valueName>eventEndingTime</valueName><value>2026-12-13T18:00:00-05:00</value></parameter>
    <area>
      <areaDesc>Wayne</areaDesc>
      <polygon>42.1,-83.3 42.5,-83.3 42.5,-82.8 42.1,-82.8 42.1,-83.3</polygon>
    </area>
    <area><areaDesc>Macomb</areaDesc><polygon>42.6,-82.9 42.9,-82.9 42.9,-82.5 42.6,-82.9</polygon></area>
  </info>
</alert>"#;

    #[test]
    fn nws_alert_for_the_location() {
        let now = parse_instant("2026-12-12T13:00:00-05:00").unwrap();
        let a = parse(NWS, 42.3314, -83.0458, now).unwrap();
        assert_eq!(a.display_name, "Winter Storm Warning");
        assert_eq!(a.headline, "Winter Storm Warning issued & in effect");
        assert_eq!(a.color, "red");
        assert_eq!(a.awareness_type, 2);
        assert_eq!(a.area, "Wayne");
        // The earlier of onset and effective; the event end beats <expires>.
        assert_eq!(a.onset, "2026-12-12T03:00:00-05:00");
        assert_eq!(a.expires, "2026-12-13T18:00:00-05:00");
        assert_eq!(a.instruction, "Travel could be very difficult.");
        assert_eq!(a.action, "Prepare");
        assert!(a.active(now));
        // Outside every polygon: not ours.
        assert!(parse(NWS, 44.0, -83.0458, now).is_none());
        // Ended.
        assert!(parse(NWS, 42.3314, -83.0458, now + 2 * 86_400).is_none());
        let test = NWS.replace("<status>Actual", "<status>Test");
        assert!(parse(&test, 42.3314, -83.0458, now).is_none());
    }

    #[test]
    fn helpers() {
        assert_eq!(awareness_from_text("red flag warning"), 8);
        assert_eq!(awareness_from_text("severe thunderstorm"), 3);
        assert!(
            area_query("https://alerts.kde.org", 42.3314, -83.0458).ends_with(
                "/alert/area?min_lat=42.2814&max_lat=42.3814&min_lon=-83.0958&max_lon=-82.9958"
            )
        );
        assert!(area_contains(
            &[],
            &["42.3,-83.1 10".into()],
            42.3314,
            -83.0458
        ));
    }
}
