//! The Places tab: Dolphin's places (`~/.local/share/user-places.xbel`)
//! and recently used files (`~/.local/share/recently-used.xbel`).

use std::path::Path;

/// A place or a recent file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub title: String,
    pub icon: String,
    /// A URL (`file:///home/x`, `trash:/`, `remote:/`).
    pub url: String,
}

fn metadata<'a>(b: roxmltree::Node<'a, 'a>, tag: &str) -> Option<roxmltree::Node<'a, 'a>> {
    b.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == tag)
}

/// `%xx` decoding for display names.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(Ok(v)) = s.get(i + 1..i + 3).map(|h| u8::from_str_radix(h, 16))
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The places Dolphin shows under "Places" and "Remote", in its order:
/// bookmarks that are not hidden, not device entries and not limited to
/// one application.
pub fn parse_places(xml: &str) -> Vec<Place> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, opts) else {
        return Vec::new();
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
        let flag = |tag: &str| {
            metadata(b, tag)
                .and_then(|n| n.text())
                .is_some_and(|t| t.trim() == "true")
        };
        if flag("IsHidden")
            || metadata(b, "UDI").is_some()
            || metadata(b, "OnlyInApp")
                .and_then(|n| n.text())
                .is_some_and(|t| !t.trim().is_empty())
        {
            continue;
        }
        let title = b
            .children()
            .find(|n| n.has_tag_name("title"))
            .and_then(|n| n.text())
            .unwrap_or("")
            .trim()
            .to_owned();
        let icon = metadata(b, "icon")
            .and_then(|n| n.attribute("name"))
            .unwrap_or("folder")
            .to_owned();
        let title = if title.is_empty() {
            percent_decode(url.rsplit('/').next().unwrap_or(url))
        } else {
            title
        };
        out.push(Place {
            title,
            icon,
            url: url.to_owned(),
        });
    }
    out
}

/// The `limit` most recently modified files of a `recently-used.xbel`
/// that still exist, newest first, with an icon from their mime type.
pub fn parse_recent(xml: &str, limit: usize) -> Vec<Place> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(xml, opts) else {
        return Vec::new();
    };
    let mut items: Vec<(&str, &str, String)> = doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("bookmark"))
        .filter_map(|b| {
            let href = b.attribute("href")?;
            // ISO 8601 UTC timestamps sort as strings.
            let when = b
                .attribute("modified")
                .or(b.attribute("visited"))
                .unwrap_or("");
            let mime = metadata(b, "mime-type")
                .and_then(|n| n.attribute("type"))
                .unwrap_or("")
                .to_owned();
            Some((href, when, mime))
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(a.1));
    let mut out = Vec::new();
    for (href, _, mime) in items {
        if out.len() >= limit {
            break;
        }
        let Some(path) = href.strip_prefix("file://") else {
            continue;
        };
        let path = percent_decode(path);
        if !Path::new(&path).exists() {
            continue;
        }
        let title = Path::new(&path)
            .file_name()
            .map_or(path.clone(), |n| n.to_string_lossy().into_owned());
        let icon = if mime.is_empty() {
            "text-x-generic".to_owned()
        } else {
            mime.replace('/', "-")
        };
        out.push(Place {
            title,
            icon,
            url: href.to_owned(),
        });
    }
    out
}

pub fn load_places() -> Vec<Place> {
    let file = caelum_config::paths::data_home().join("user-places.xbel");
    let found = std::fs::read_to_string(file)
        .map(|t| parse_places(&t))
        .unwrap_or_default();
    if !found.is_empty() {
        return found;
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    vec![Place {
        title: "Home".into(),
        icon: "user-home".into(),
        url: format!("file://{home}"),
    }]
}

pub fn load_recent(limit: usize) -> Vec<Place> {
    let file = caelum_config::paths::data_home().join("recently-used.xbel");
    std::fs::read_to_string(file)
        .map(|t| parse_recent(&t, limit))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_skip_hidden_devices_and_app_only_entries() {
        let xml = r#"<?xml version="1.0"?><!DOCTYPE xbel>
<xbel xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks">
 <bookmark href="file:///home/u"><title>Home</title><info><metadata owner="http://freedesktop.org"><bookmark:icon name="user-home"/></metadata></info></bookmark>
 <bookmark href="file:///home/u/Old"><title>Old</title><info><metadata owner="http://www.kde.org"><IsHidden>true</IsHidden></metadata></info></bookmark>
 <bookmark href="file:///media/x"><title>USB</title><info><metadata owner="http://www.kde.org"><UDI>/org/x</UDI></metadata></info></bookmark>
 <bookmark href="file:///home/u/Only"><title>Only</title><info><metadata owner="http://www.kde.org"><OnlyInApp>kate</OnlyInApp></metadata></info></bookmark>
 <bookmark href="trash:/"><title>Trash</title><info><metadata owner="http://freedesktop.org"><bookmark:icon name="user-trash"/></metadata></info></bookmark>
 <bookmark href="file:///home/u/My%20Stuff"><title></title></bookmark>
</xbel>"#;
        let p = parse_places(xml);
        let t: Vec<(&str, &str)> = p
            .iter()
            .map(|p| (p.title.as_str(), p.icon.as_str()))
            .collect();
        assert_eq!(
            t,
            [
                ("Home", "user-home"),
                ("Trash", "user-trash"),
                ("My Stuff", "folder")
            ]
        );
    }

    #[test]
    fn recent_files_newest_first_existing_only() {
        let home = std::env::var("HOME").unwrap();
        let xml = format!(
            r#"<xbel version="1.0" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
 <bookmark href="file://{home}" added="2026-01-01T00:00:00Z" modified="2026-01-01T00:00:00Z"><info><metadata owner="http://freedesktop.org"><mime:mime-type type="inode/directory"/></metadata></info></bookmark>
 <bookmark href="file:///nonexistent/caelum/x.txt" modified="2026-12-01T00:00:00Z"/>
 <bookmark href="file:///etc" modified="2026-06-01T00:00:00Z"><info><metadata owner="http://freedesktop.org"><mime:mime-type type="inode/directory"/></metadata></info></bookmark>
</xbel>"#
        );
        let r = parse_recent(&xml, 10);
        assert_eq!(
            r.iter().map(|p| p.url.as_str()).collect::<Vec<_>>(),
            ["file:///etc".to_owned(), format!("file://{home}")]
        );
        assert_eq!(r[0].icon, "inode-directory");
        assert_eq!(parse_recent(&xml, 1).len(), 1);
    }
}
