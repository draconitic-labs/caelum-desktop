//! Places (plasma-workspace `runners/places/placesrunner.cpp`): the
//! entries of `KFilePlacesModel` whose text contains the query, or all of
//! them for "places". The model is Dolphin's `user-places.xbel` (hidden
//! entries included, as the model keeps them) plus mounted volumes under
//! `/run/media/$USER`; unmounted devices are not listed.

use super::{Match, Run, RunnerInfo, cr, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::PLACES,
    name: "Places",
    unique: false,
    weak: false,
};

#[derive(Clone, Debug)]
pub struct Entry {
    text: String,
    icon: String,
    url: String,
    group: &'static str,
}

/// `KFilePlacesItem::groupType` by URL.
fn group(url: &str) -> &'static str {
    let scheme = url.split(':').next().unwrap_or("");
    match scheme {
        "file" | "trash" => "Places",
        "recentlyused" | "timeline" => "Recent",
        "baloosearch" => "Search For",
        "tags" => "Tags",
        _ => "Remote",
    }
}

fn parse(xml: &str) -> Vec<Entry> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, opts) else {
        return Vec::new();
    };
    let meta = |b: roxmltree::Node, tag: &str| {
        b.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == tag)
            .map(|n| {
                (
                    n.text().unwrap_or("").trim().to_owned(),
                    n.attribute("name").map(str::to_owned),
                )
            })
    };
    let mut out = Vec::new();
    for b in doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("bookmark"))
    {
        let Some(url) = b.attribute("href") else {
            continue;
        };
        if meta(b, "UDI").is_some() || meta(b, "OnlyInApp").is_some_and(|(t, _)| !t.is_empty()) {
            continue;
        }
        let title = b
            .children()
            .find(|n| n.has_tag_name("title"))
            .and_then(|n| n.text())
            .unwrap_or("")
            .trim()
            .to_owned();
        let icon = meta(b, "icon")
            .and_then(|(_, n)| n)
            .unwrap_or_else(|| "folder".into());
        out.push(Entry {
            text: title,
            icon,
            url: url.to_owned(),
            group: group(url),
        });
    }
    out
}

/// Mount points under `/run/media/$USER` (from `/proc/self/mountinfo`).
fn volumes() -> Vec<Entry> {
    let user = std::env::var("USER").unwrap_or_default();
    let base = format!("/run/media/{user}/");
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut out = Vec::new();
    for l in info.lines() {
        let Some(mp) = l.split(' ').nth(4) else {
            continue;
        };
        // mountinfo escapes blanks as octal.
        let mp = mp
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        if let Some(name) = mp.strip_prefix(&base)
            && !name.contains('/')
        {
            out.push(Entry {
                text: name.to_owned(),
                icon: "drive-harddisk".into(),
                url: format!("file://{mp}"),
                group: "Devices",
            });
        }
    }
    out
}

pub fn load() -> Vec<Entry> {
    let file = caelum_config::paths::data_home().join("user-places.xbel");
    let mut v = std::fs::read_to_string(file)
        .map(|t| parse(&t))
        .unwrap_or_default();
    v.extend(volumes());
    v
}

pub fn run(places: &[Entry], term: &str, out: &mut Vec<Match>) {
    let t = term.to_lowercase();
    let all = t == "places";
    for p in places {
        let text = p.text.to_lowercase();
        let (cat, relevance) = if (all && !p.text.is_empty()) || text == t {
            (cr::HIGHEST, if all { 0.9 } else { 1.0 })
        } else if text.contains(&t) {
            (cr::HIGH, 0.7)
        } else {
            continue;
        };
        out.push(Match {
            info: &INFO,
            id: String::new(),
            text: p.text.clone(),
            subtext: if p.group == INFO.name {
                String::new()
            } else {
                p.group.to_owned()
            },
            icon: p.icon.clone(),
            category: String::new(),
            category_relevance: cat,
            relevance,
            run: Run::Open(p.url.clone()),
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_hidden_entries() {
        let xml = r#"<?xml version="1.0"?><xbel xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks">
<bookmark href="file:///home/u"><title>Home</title><info><metadata owner="http://freedesktop.org"><bookmark:icon name="user-home"/></metadata></info></bookmark>
<bookmark href="remote:/"><title>Network</title></bookmark>
<bookmark href="recentlyused:/files"><title>Recent Files</title><info><metadata owner="http://www.kde.org"><IsHidden>true</IsHidden></metadata></info></bookmark>
</xbel>"#;
        let v = parse(xml);
        assert_eq!(v.len(), 3);
        let mut out = Vec::new();
        run(&v, "re", &mut out);
        let got: Vec<(&str, &str)> = out
            .iter()
            .map(|m| (m.text.as_str(), m.subtext.as_str()))
            .collect();
        assert_eq!(got, [("Recent Files", "Recent")]);
        out.clear();
        run(&v, "places", &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].icon, "user-home");
    }
}
