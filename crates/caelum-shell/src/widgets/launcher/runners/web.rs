//! Web Search Keywords (plasma-workspace `runners/webshortcuts` with KIO's
//! `urifilters/ikws`): `key:term` or `!key term` searches the provider
//! with that key; and when a query finishes with no match at all, the
//! default provider (`DefaultWebShortcut`, DuckDuckGo) is offered.

use super::{Act, Match, Run, RunnerInfo, cr, rank};
use std::path::Path;

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::WEB,
    name: "Web Search Keywords",
    unique: false,
    weak: false,
};

/// A `kf6/searchproviders/*.desktop` file.
#[derive(Clone, Debug)]
pub struct Provider {
    /// The file name without `.desktop` (`desktopEntryName`).
    entry: String,
    name: String,
    keys: Vec<String>,
    query: String,
    icon: String,
}

/// The providers and settings, as `KURISearchFilterEngine::loadConfig`.
#[derive(Clone, Debug, Default)]
pub struct Web {
    providers: Vec<Provider>,
    delimiter: char,
    enabled: bool,
    default: String,
    /// `PreferredWebShortcuts` (KIO's defaults when unset).
    preferred: Vec<String>,
    /// The default browser's private-window action: (menu text, exec).
    private: Option<(String, String)>,
}

fn kv(text: &str, group: &str) -> Vec<(String, String)> {
    let mut inside = false;
    let mut out = Vec::new();
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            inside = l == group;
        } else if inside && let Some((k, v)) = l.split_once('=') {
            out.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    out
}

impl Web {
    pub fn load() -> Web {
        let mut dirs = vec![caelum_config::paths::data_home().join("kf6/searchproviders")];
        let data = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        dirs.extend(
            data.split(':')
                .map(|d| Path::new(d).join("kf6/searchproviders")),
        );
        let mut providers: Vec<Provider> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for d in dirs {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            files.sort();
            for p in files {
                let Some(entry) = p.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                    continue;
                };
                if p.extension().is_none_or(|e| e != "desktop") || !seen.insert(entry.clone()) {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                let f = kv(&text, "[Desktop Entry]");
                let get = |k: &str| f.iter().find(|x| x.0 == k).map(|x| x.1.clone());
                if get("Hidden").is_some_and(|h| h == "true") {
                    continue;
                }
                providers.push(Provider {
                    entry,
                    name: get("Name").unwrap_or_default(),
                    keys: get("Keys")
                        .unwrap_or_default()
                        .split(',')
                        .map(|k| k.trim().to_owned())
                        .filter(|k| !k.is_empty())
                        .collect(),
                    query: get("Query").unwrap_or_default().replace("\\\\", "\\"),
                    icon: get("Icon").unwrap_or_default(),
                });
            }
        }
        let rc =
            std::fs::read_to_string(caelum_config::paths::config_home().join("kuriikwsfilterrc"))
                .unwrap_or_default();
        let general = kv(&rc, "[General]");
        let get = |k: &str| general.iter().find(|x| x.0 == k).map(|x| x.1.clone());
        let idx = crate::apps::index();
        let desktops = crate::apps::desktop_names();
        let private = crate::apps::default_for("x-scheme-handler/http", &idx, &desktops)
            .and_then(|id| idx.get(&id).cloned())
            .and_then(|e| {
                e.actions.iter().find_map(|a| {
                    let l = a.name.to_lowercase();
                    if l.contains("private") {
                        Some(("Search in private window".to_owned(), a.exec.clone()))
                    } else if l.contains("incognito") {
                        Some(("Search in incognito window".to_owned(), a.exec.clone()))
                    } else {
                        None
                    }
                })
            });
        Web {
            providers,
            delimiter: get("KeywordDelimiter")
                .and_then(|d| d.chars().next())
                .unwrap_or(':'),
            enabled: get("EnableWebShortcuts").is_none_or(|v| v != "false"),
            default: get("DefaultWebShortcut").unwrap_or_else(|| "duckduckgo".into()),
            preferred: match get("PreferredWebShortcuts") {
                Some(v) => v
                    .split(',')
                    .map(|e| e.trim().to_owned())
                    .filter(|e| !e.is_empty())
                    .collect(),
                None => ["google", "youtube", "yahoo", "wikipedia", "wikit"]
                    .map(String::from)
                    .to_vec(),
            },
            private,
        }
    }

    /// `WebshortcutRunner::loadSyntaxes`: KAutoWebSearch's preferred
    /// providers (deduplicated, sorted, the default provider first, those
    /// installed), each as `<first key><delimiter>:q:`, then the first
    /// one's bang form.
    #[cfg(not(target_os = "wasi"))]
    pub fn syntaxes(&self) -> Vec<super::help::Syntax> {
        let mut fav: Vec<String> = Vec::new();
        for e in &self.preferred {
            if !fav.contains(e) {
                fav.push(e.clone());
            }
        }
        fav.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        if !self.default.is_empty() {
            fav.retain(|e| *e != self.default);
            fav.insert(0, self.default.clone());
        }
        let providers: Vec<&Provider> = fav
            .iter()
            .filter_map(|e| self.providers.iter().find(|p| p.entry == *e))
            .collect();
        let key = |p: &Provider| p.keys.first().cloned().unwrap_or_default();
        let mut out: Vec<super::help::Syntax> = providers
            .iter()
            .map(|p| super::help::Syntax {
                queries: vec![format!("{}{}:q:", key(p), self.delimiter)],
                description: format!("Opens \"{}\" in a web browser with the query :q:.", p.name),
            })
            .collect();
        if let Some(p) = providers.first() {
            out.push(super::help::Syntax {
                queries: vec![format!("!{} :q:", key(p))],
                description: "Search using the DuckDuckGo bang syntax".into(),
            });
        }
        out
    }

    fn by_key(&self, key: &str) -> Option<&Provider> {
        if key.is_empty() || !self.enabled {
            return None;
        }
        self.providers
            .iter()
            .find(|p| p.keys.iter().any(|k| k == key))
    }

    /// The provider's URL for `term`: `\{@}` the term, `\{0}` the query.
    fn url(p: &Provider, term: &str, whole: &str) -> String {
        p.query
            .replace("\\{@}", &encode(term))
            .replace("\\{0}", &encode(whole))
    }

    fn found(&self, p: &Provider, term: &str, whole: &str, key: &str) -> Match {
        let url = Web::url(p, term, whole);
        let actions = self
            .private
            .iter()
            .map(|(text, exec)| {
                let mut argv = crate::apps::split_exec(exec).unwrap_or_default();
                argv.retain(|a| !matches!(a.as_str(), "%u" | "%U"));
                argv.push(url.clone());
                Act {
                    text: text.clone(),
                    icon: "view-private".into(),
                    run: Run::Exec {
                        env: Vec::new(),
                        argv,
                        terminal: false,
                    },
                }
            })
            .collect();
        Match {
            info: &INFO,
            id: format!("WebShortcut:{key}"),
            text: format!("Search {} for {}", p.name, term),
            subtext: String::new(),
            icon: if p.icon.is_empty() {
                "edit-web-search".into()
            } else {
                p.icon.clone()
            },
            category: String::new(),
            category_relevance: cr::HIGHEST,
            relevance: 0.9,
            run: Run::Open(url),
            actions,
            app: None,
            multiline: false,
            image: None,
        }
    }

    /// `WebshortcutRunner::match`.
    pub fn run(&self, term: &str, out: &mut Vec<Match>) {
        // `!key rest`: the first `!` followed by non-blanks.
        if let Some(at) = term.find('!') {
            let key: String = term[at + 1..].chars().take_while(|c| *c != ' ').collect();
            if let Some(p) = self.by_key(&key) {
                let rest = format!("{}{}", &term[..at], &term[at + 1 + key.len()..]);
                out.push(self.found(p, rest.trim(), term, &key));
                return;
            }
        }
        if let Some((key, rest)) = term.split_once(self.delimiter)
            && !key.contains(' ')
            && let Some(p) = self.by_key(key)
        {
            out.push(self.found(p, rest, term, &format!("{key}{}", self.delimiter)));
        }
    }

    /// The match the runner adds when a query ends with no matches.
    pub fn fallback(&self, term: &str) -> Option<Match> {
        let p = self
            .providers
            .iter()
            .find(|p| p.entry == self.default || p.keys.contains(&self.default))?;
        Some(self.found(p, term, term, &self.default))
    }
}

/// `QUrl::toPercentEncoding`: everything but unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web() -> Web {
        Web {
            providers: vec![
                Provider {
                    entry: "google".into(),
                    name: "Google".into(),
                    keys: vec!["g".into(), "gg".into()],
                    query: "https://www.google.com/search?q=\\{@}&ie=UTF-8".into(),
                    icon: String::new(),
                },
                Provider {
                    entry: "duckduckgo".into(),
                    name: "DuckDuckGo".into(),
                    keys: vec!["dd".into()],
                    query: "https://duckduckgo.com/?q=\\{@}&t=kde".into(),
                    icon: String::new(),
                },
            ],
            delimiter: ':',
            enabled: true,
            default: "duckduckgo".into(),
            preferred: vec!["google".into(), "youtube".into()],
            private: None,
        }
    }

    /// The help's syntaxes: the default provider, then the preferred ones
    /// that exist, then the bang form.
    #[test]
    fn syntaxes_of_the_preferred_providers() {
        let s = web().syntaxes();
        let q: Vec<&str> = s.iter().map(|s| s.queries[0].as_str()).collect();
        assert_eq!(q, ["dd::q:", "g::q:", "!dd :q:"]);
        assert_eq!(
            s[1].description,
            "Opens \"Google\" in a web browser with the query :q:."
        );
    }

    #[test]
    fn keys_bangs_and_the_fallback() {
        let w = web();
        let mut out = Vec::new();
        w.run("gg:rust lang", &mut out);
        assert_eq!(out[0].text, "Search Google for rust lang");
        assert_eq!(
            out[0].run,
            Run::Open("https://www.google.com/search?q=rust%20lang&ie=UTF-8".into())
        );
        out.clear();
        w.run("!dd caelum", &mut out);
        assert_eq!(out[0].text, "Search DuckDuckGo for caelum");
        out.clear();
        w.run("nokey:x", &mut out);
        assert!(out.is_empty());
        assert_eq!(
            w.fallback("zzqx").unwrap().text,
            "Search DuckDuckGo for zzqx"
        );
    }
}
