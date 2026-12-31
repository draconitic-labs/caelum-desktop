//! A reader for KDE's KConfig files (`kdeglobals`, `kwinrc`, ...), used by
//! the Plasma importer.
//!
//! Groups nest as `[A][B][C]`; keys may carry flags (`key[$e]`) or a locale
//! (`key[de]`). Locale variants are skipped, flags are dropped, and values
//! are unescaped (`\t`, `\n`, `\s`, `\\`, `\xNN`).

use std::collections::HashMap;
use std::path::Path;

/// One parsed file: group path → key → value.
#[derive(Debug, Default, Clone)]
pub struct KConfig {
    groups: HashMap<Vec<String>, HashMap<String, String>>,
    order: Vec<Vec<String>>,
}

impl KConfig {
    /// Reads `path`; a missing or unreadable file gives an empty config.
    pub fn open(path: &Path) -> KConfig {
        std::fs::read_to_string(path).map(|t| KConfig::parse(&t)).unwrap_or_default()
    }

    pub fn parse(text: &str) -> KConfig {
        let mut cfg = KConfig::default();
        let mut group: Vec<String> = Vec::new();
        for raw in text.lines() {
            let line = raw.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                group = parse_group(line.trim_end());
                if !cfg.groups.contains_key(&group) {
                    cfg.order.push(group.clone());
                }
                cfg.groups.entry(group.clone()).or_default();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let key = key.trim_end();
            let key = match key.find('[') {
                // `key[$e]` keeps the key; `key[de_DE]` is a translation.
                Some(i) if key[i..].starts_with("[$") => &key[..i],
                Some(_) => continue,
                None => key,
            };
            cfg.groups.entry(group.clone()).or_default().insert(key.to_owned(), unescape(value));
        }
        cfg
    }

    /// The value of `key` in the group at `path`.
    pub fn get(&self, path: &[&str], key: &str) -> Option<&str> {
        let path: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
        self.groups.get(&path)?.get(key).map(String::as_str)
    }

    /// Every key of one group.
    pub fn group(&self, path: &[&str]) -> Option<&HashMap<String, String>> {
        let path: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
        self.groups.get(&path)
    }

    /// Group paths in file order.
    pub fn groups(&self) -> impl Iterator<Item = &[String]> {
        self.order.iter().map(Vec::as_slice)
    }
}

/// Several files read as one, the first holding the key winning, as KConfig
/// cascades a user file over `kdedefaults` and system defaults.
#[derive(Debug, Default)]
pub struct Cascade(pub Vec<KConfig>);

impl Cascade {
    pub fn get(&self, path: &[&str], key: &str) -> Option<&str> {
        self.0.iter().find_map(|c| c.get(path, key))
    }
}

fn parse_group(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.strip_prefix('[') {
        let Some(end) = start.find(']') else { break };
        parts.push(unescape(&start[..end]));
        rest = &start[end + 1..];
    }
    parts
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('s') => out.push(' '),
            Some('\\') => out.push('\\'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                match u8::from_str_radix(&hex, 16) {
                    Ok(b) => out.push(char::from(b)),
                    Err(_) => out.push_str(&hex),
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_keys_and_escapes() {
        let c = KConfig::parse(
            "# comment\n[General]\nAccentColor=146,110,228\nName[de]=Ignored\n\n[Containments][28][General]\nAppletOrder=29;63\n\
             [kwin]\nWalk Through Windows=Alt+Tab\\tMeta+Tab,Alt+Tab\\tMeta+Tab,Walk\nPath[$e]=$HOME/x\n",
        );
        assert_eq!(c.get(&["General"], "AccentColor"), Some("146,110,228"));
        assert_eq!(c.get(&["General"], "Name"), None);
        assert_eq!(c.get(&["Containments", "28", "General"], "AppletOrder"), Some("29;63"));
        assert_eq!(c.get(&["kwin"], "Walk Through Windows"), Some("Alt+Tab\tMeta+Tab,Alt+Tab\tMeta+Tab,Walk"));
        assert_eq!(c.get(&["kwin"], "Path"), Some("$HOME/x"));
        assert_eq!(c.groups().count(), 3);
    }

    #[test]
    fn cascade_prefers_first() {
        let user = KConfig::parse("[Icons]\nTheme=mine\n");
        let defaults = KConfig::parse("[Icons]\nTheme=breeze-dark\n[KDE]\nwidgetStyle=Breeze\n");
        let c = Cascade(vec![user, defaults]);
        assert_eq!(c.get(&["Icons"], "Theme"), Some("mine"));
        assert_eq!(c.get(&["KDE"], "widgetStyle"), Some("Breeze"));
    }
}
