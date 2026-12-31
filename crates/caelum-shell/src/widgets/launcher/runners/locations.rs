//! Locations (plasma-workspace `runners/locations/locationrunner.cpp`): an
//! existing path opens in its application; a URL with a scheme "Go to" it
//! (or "Launch with" the scheme's handler). The query goes through the
//! part of KIO's `kshorturifilter` that matters here: `~` and `$VAR`
//! expansion, `file:` URLs, and a bare `www.` host or dotted host with a
//! common top-level domain becoming `https://`.

use super::{Match, Run, RunnerInfo, cr, rank};
use std::path::Path;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::LOCATIONS,
    name: "Locations",
    unique: true,
    weak: false,
};

const TLDS: &[&str] = &[
    "com", "org", "net", "edu", "gov", "io", "dev", "app", "info", "co", "me", "tv", "xyz", "de",
    "uk", "fr", "jp", "ru", "br", "ca", "au", "nl", "eu", "us", "ch", "it", "es", "se", "no", "pl",
];

/// `$VAR` and `${VAR}` at the start of a path.
fn env_expand(s: &str) -> String {
    let Some(rest) = s.strip_prefix('$') else {
        return s.to_owned();
    };
    let (name, tail) = if let Some(r) = rest.strip_prefix('{') {
        match r.split_once('}') {
            Some((n, t)) => (n, t),
            None => return s.to_owned(),
        }
    } else {
        let end = rest.find('/').unwrap_or(rest.len());
        (&rest[..end], &rest[end..])
    };
    match std::env::var(name) {
        Ok(v) => format!("{v}{tail}"),
        Err(_) => s.to_owned(),
    }
}

/// The URL `kshorturifilter` makes of the query, if any.
fn filter(term: &str) -> Option<String> {
    let t = term.trim();
    if t.starts_with('/') || t.starts_with('~') || t.starts_with('$') {
        let p = env_expand(&super::shell::tilde(t));
        return p.starts_with('/').then(|| format!("file://{p}"));
    }
    if let Some((scheme, _)) = t.split_once(':')
        && !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        && !t.contains(' ')
    {
        return Some(t.to_owned());
    }
    if !t.contains(' ') {
        let host = t.split('/').next().unwrap_or(t);
        let tld = host.rsplit('.').next().unwrap_or("").to_lowercase();
        if host.contains('.') && (host.starts_with("www.") || TLDS.contains(&tld.as_str())) {
            return Some(format!("https://{t}"));
        }
    }
    None
}

/// Protocols KIO knows (`KProtocolInfo::isKnownProtocol`) that the runner
/// offers as "Go to".
const KNOWN: &[(&str, &str)] = &[
    ("http", "text-html"),
    ("https", "text-html"),
    ("ftp", "folder-remote"),
    ("sftp", "folder-remote"),
    ("smb", "folder-remote"),
    ("fish", "folder-remote"),
    ("webdav", "folder-remote"),
    ("davs", "folder-remote"),
    ("trash", "user-trash"),
    ("remote", "folder-remote"),
    ("recentlyused", "document-open-recent"),
    ("desktop", "user-desktop"),
];

pub fn run(term: &str, mimes: &crate::desktop_icons::mime::MimeDb, out: &mut Vec<Match>) {
    if let Some(first) = super::shell::split_args(term).and_then(|v| v.into_iter().next()) {
        let p = super::shell::tilde(&first);
        if crate::apps::find_program(&p).is_some() && p.contains('/') {
            return;
        }
    }
    let Some(url) = filter(term) else { return };
    let m = |text: String, icon: &str, cat: u8, relevance: f64, id: String| Match {
        info: &INFO,
        id,
        text,
        subtext: String::new(),
        icon: icon.into(),
        category: String::new(),
        category_relevance: cat,
        relevance,
        run: Run::Open(url.clone()),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    };
    if let Some(path) = url.strip_prefix("file://") {
        let p = Path::new(path);
        if p.exists() {
            let icon = if p.is_file() {
                mimes
                    .icons(&mimes.for_name(path))
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "unknown".into())
            } else {
                "system-file-manager".into()
            };
            out.push(m(
                format!("Open {term}"),
                &icon,
                cr::HIGHEST,
                1.0,
                url.clone(),
            ));
        }
        return;
    }
    let scheme = url.split(':').next().unwrap_or("").to_lowercase();
    let (text, icon) = if let Some((_, icon)) = KNOWN.iter().find(|(s, _)| *s == scheme) {
        (format!("Go to {url}"), (*icon).to_owned())
    } else {
        let idx = crate::apps::index();
        let desktops = crate::apps::desktop_names();
        let Some(e) =
            crate::apps::default_for(&format!("x-scheme-handler/{scheme}"), &idx, &desktops)
                .and_then(|id| idx.get(&id).cloned())
        else {
            return;
        };
        (format!("Launch with {}", e.name), e.icon.clone())
    };
    let text = if scheme == "mailto" {
        format!("Send email to {}", url.split_once(':').map_or("", |x| x.1))
    } else {
        text
    };
    // An `https://host` URL gets the id with a trailing slash.
    let id = if scheme == "https" && !url["https://".len()..].contains('/') {
        format!("{url}/")
    } else {
        url.clone()
    };
    out.push(m(text, &icon, cr::LOW, 0.7, id));
}

#[cfg(test)]
mod tests {
    use super::filter;

    #[test]
    fn short_uris() {
        assert_eq!(filter("kde.org").as_deref(), Some("https://kde.org"));
        assert_eq!(
            filter("www.example.test").as_deref(),
            Some("https://www.example.test")
        );
        assert_eq!(filter("notes.txt"), None);
        assert_eq!(filter("firefox"), None);
        assert_eq!(filter("mailto:a@b.c").as_deref(), Some("mailto:a@b.c"));
        assert_eq!(filter("/etc").as_deref(), Some("file:///etc"));
        assert!(filter("~/x").unwrap().starts_with("file:///"));
    }
}
