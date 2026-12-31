//! KConfig files as kglobalacceld reads and writes them
//! (`kglobalshortcutsrc`, `kglobalshortcutsstaterc`): nested groups
//! `[a][b]`, entries escaped as `KConfigIniBackend` escapes them, string
//! lists joined by `,` with `\,` and `\\` inside an element. Written as
//! KConfig writes: groups and keys in byte order, a blank line between
//! groups. Groups this program does not touch are written back unchanged.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// Group path (joined by `\x1d`, as KConfig keys its groups) → entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ini {
    groups: BTreeMap<String, BTreeMap<String, String>>,
}

const SEP: char = '\x1d';

fn key_of(path: &[&str]) -> String {
    path.join(&SEP.to_string())
}

impl Ini {
    /// A missing file reads as empty.
    pub fn open(path: &Path) -> io::Result<Ini> {
        match std::fs::read_to_string(path) {
            Ok(t) => Ok(Ini::parse(&t)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Ini::default()),
            Err(e) => Err(e),
        }
    }

    pub fn parse(text: &str) -> Ini {
        let mut ini = Ini::default();
        let mut group = String::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                let mut parts = Vec::new();
                let mut rest = line;
                while let Some(start) = rest.strip_prefix('[') {
                    let Some(end) = start.find(']') else { break };
                    parts.push(unescape(&start[..end]));
                    rest = &start[end + 1..];
                }
                group = parts.join(&SEP.to_string());
                ini.groups.entry(group.clone()).or_default();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim_end();
            // `key[$e]` keeps the key; `key[de]` is a translation.
            let key = match key.find('[') {
                Some(i) if key[i..].starts_with("[$") => &key[..i],
                Some(_) => continue,
                None => key,
            };
            ini.groups
                .entry(group.clone())
                .or_default()
                .insert(unescape(key), unescape(value.trim_start()));
        }
        ini
    }

    pub fn get(&self, path: &[&str], key: &str) -> Option<&str> {
        self.groups.get(&key_of(path))?.get(key).map(String::as_str)
    }

    /// The entries of one group, in key order.
    pub fn entries(&self, path: &[&str]) -> impl Iterator<Item = (&str, &str)> {
        self.groups
            .get(&key_of(path))
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Paths of the groups directly below `path` (`[]` for the top level).
    pub fn children(&self, path: &[&str]) -> Vec<String> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            key_of(path) + &SEP.to_string()
        };
        let mut out: Vec<String> = Vec::new();
        for g in self.groups.keys() {
            if let Some(rest) = g.strip_prefix(&prefix)
                && !(path.is_empty() && g.is_empty())
            {
                let first = rest.split(SEP).next().unwrap_or("");
                if !out.iter().any(|o| o == first) {
                    out.push(first.to_owned());
                }
            }
        }
        out
    }

    pub fn set(&mut self, path: &[&str], key: &str, value: String) {
        self.groups
            .entry(key_of(path))
            .or_default()
            .insert(key.to_owned(), value);
    }

    pub fn remove(&mut self, path: &[&str], key: &str) {
        if let Some(g) = self.groups.get_mut(&key_of(path)) {
            g.remove(key);
        }
    }

    /// Deletes a group and every group below it (`KConfigGroup::deleteGroup`).
    pub fn delete_tree(&mut self, path: &[&str]) {
        let k = key_of(path);
        let below = k.clone() + &SEP.to_string();
        self.groups.retain(|g, _| *g != k && !g.starts_with(&below));
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for (g, entries) in &self.groups {
            // KConfig leaves out groups with no entries.
            if entries.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            if !g.is_empty() {
                for part in g.split(SEP) {
                    out.push('[');
                    out.push_str(&escape(part, Kind::Group));
                    out.push(']');
                }
                out.push('\n');
            }
            for (k, v) in entries {
                out.push_str(&escape(k, Kind::Key));
                out.push('=');
                out.push_str(&escape(v, Kind::Value));
                out.push('\n');
            }
        }
        out
    }

    /// Writes through a temporary file and a rename.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".caelum-tmp");
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(&tmp, path)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Group,
    Key,
    Value,
}

/// `KConfigIniBackend::stringToPrintable`.
fn escape(s: &str, kind: Kind) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, c) in s.chars().enumerate() {
        match c {
            ' ' if i == 0 && kind != Kind::Group => out.push_str("\\s"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '=' if kind == Kind::Key => out.push_str("\\x3d"),
            '[' | ']' if kind != Kind::Value => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 32 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    if kind != Kind::Group && out.len() > 1 && out.ends_with(' ') {
        out.pop();
        out.push_str("\\s");
    }
    out
}

/// `KConfigIniBackend::printableToString`.
fn unescape(s: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(b's') => out.push(b' '),
            Some(b't') => out.push(b'\t'),
            Some(b'n') => out.push(b'\n'),
            Some(b'r') => out.push(b'\r'),
            Some(b'\\') => out.push(b'\\'),
            Some(b'x') => {
                let hex: Vec<u8> = bytes.by_ref().take(2).collect();
                match std::str::from_utf8(&hex)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(v) => out.push(v),
                    None => out.extend_from_slice(&hex),
                }
            }
            // Kept for the list reader (`\,`).
            Some(other) => out.extend_from_slice(&[b'\\', other]),
            None => out.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `KConfigGroup::readEntry(key, QStringList())`.
pub fn split_list(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    if s == "\\0" {
        return vec![String::new()];
    }
    let mut out = vec![String::new()];
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(n) => out.last_mut().expect("never empty").push(n),
                None => out.last_mut().expect("never empty").push('\\'),
            },
            ',' => out.push(String::new()),
            c => out.last_mut().expect("never empty").push(c),
        }
    }
    out
}

/// `KConfigGroup::writeEntry(key, QStringList)`.
pub fn join_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [""] => "\\0".to_owned(),
        _ => items
            .iter()
            .map(|i| i.replace('\\', "\\\\").replace(',', "\\,"))
            .collect::<Vec<_>>()
            .join(","),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_of_a_shortcuts_file() {
        let text = "[ActivityManager]\n_k_friendly_name=Activity Manager\nswitch-to-activity-3adb=none,none,Switch to activity \"Default\"\n\n\
                    [kmix]\n_k_friendly_name=Audio Volume\nmic_mute=Microphone Mute\\tMeta+Volume Mute,Microphone Mute\\tMeta+Volume Mute,Mute Microphone\n\n\
                    [kwin]\nView Zoom In=Meta++\\tMeta+=,Meta++\\tMeta+=,Zoom In\n_k_friendly_name=KWin\n\n\
                    [kwin][$InverseAction]\nView Zoom In=View Zoom Out\n";
        let ini = Ini::parse(text);
        assert_eq!(ini.to_text(), text);
        let v = ini.get(&["kmix"], "mic_mute").unwrap();
        assert_eq!(
            split_list(v),
            [
                "Microphone Mute\tMeta+Volume Mute",
                "Microphone Mute\tMeta+Volume Mute",
                "Mute Microphone"
            ]
        );
        assert_eq!(ini.children(&[]), ["ActivityManager", "kmix", "kwin"]);
        assert_eq!(ini.children(&["kwin"]), ["$InverseAction"]);
    }

    #[test]
    fn lists_and_escapes() {
        let items = ["Ctrl+,", "a\\b", "Close, now"];
        let joined = join_list(&items);
        assert_eq!(joined, "Ctrl+\\,,a\\\\b,Close\\, now");
        let mut ini = Ini::default();
        ini.set(&["g"], "k", joined.clone());
        ini.set(&["g"], " odd=key", " lead".into());
        let text = ini.to_text();
        assert_eq!(
            text,
            "[g]\n\\sodd\\x3dkey=\\slead\nk=Ctrl+\\\\,,a\\\\\\\\b,Close\\\\, now\n"
        );
        let back = Ini::parse(&text);
        assert_eq!(split_list(back.get(&["g"], "k").unwrap()), items);
        assert_eq!(back.get(&["g"], " odd=key"), Some(" lead"));
        ini.delete_tree(&["g"]);
        assert_eq!(ini.to_text(), "");
    }
}
