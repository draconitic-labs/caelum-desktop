//! Keys in the three notations that meet here: Qt key codes on the
//! kglobalaccel wire (`Qt::Key | Qt::KeyboardModifier`, up to four to a
//! `QKeySequence`), their portable text in `kglobalshortcutsrc`
//! (`Meta+Shift+K`, `Volume Up`, `Ctrl+X, Ctrl+Y`), and Caelum's notation
//! with XKB keysym names (`Super+Shift+k`, `XF86AudioRaiseVolume`), which
//! the compositor matches. The tables come from Qt and xkbcommon
//! (`keytable.rs`); the rules from `QKeySequence` (`qkeysequence.cpp`),
//! `QXkbCommon::keysymToQtKey` and kglobalacceld's `normalizeSequence`.

use crate::keytable::{QT_NAMES, XKB_NAMES, XKB_QT};

pub const SHIFT: u32 = 0x0200_0000;
pub const CTRL: u32 = 0x0400_0000;
pub const ALT: u32 = 0x0800_0000;
pub const META: u32 = 0x1000_0000;
pub const KEYPAD: u32 = 0x2000_0000;
const GROUP: u32 = 0x4000_0000;
const MODS: u32 = SHIFT | CTRL | ALT | META | KEYPAD | GROUP;

const KEY_TAB: u32 = 0x0100_0001;
const KEY_BACKTAB: u32 = 0x0100_0002;
const KEY_PRINT: u32 = 0x0100_0009;
const KEY_SHIFT: u32 = 0x0100_0020;
const KEY_CONTROL: u32 = 0x0100_0021;
const KEY_META: u32 = 0x0100_0022;
const KEY_ALT: u32 = 0x0100_0023;
const KEY_F1: u32 = 0x0100_0030;
const KEY_F35: u32 = 0x0100_0052;
const KEY_SUPER_L: u32 = 0x0100_0053;
const KEY_SUPER_R: u32 = 0x0100_0054;
const KEY_ESCAPE: u32 = 0x0100_0000;
const KEY_UNKNOWN: u32 = 0x01ff_ffff;

const XKB_F1: u32 = 0xffbe;
const XKB_F35: u32 = 0xffe0;
const XKB_KP_0: u32 = 0xffb0;
const XKB_KP_9: u32 = 0xffb9;

/// One key of a sequence: the key and its modifiers.
pub fn key_of(code: u32) -> u32 {
    code & !MODS
}

pub fn mods_of(code: u32) -> u32 {
    code & MODS
}

/// The modifier a modifier key is (`Utils::keyToModifier`).
fn modifier_bit(key: u32) -> u32 {
    match key {
        KEY_SHIFT => SHIFT,
        KEY_CONTROL => CTRL,
        KEY_ALT => ALT,
        KEY_META | KEY_SUPER_L | KEY_SUPER_R => META,
        _ => 0,
    }
}

/// kglobalacceld's `normalizeKey` for one key: a modifier key becomes
/// modifier-only, written with the last modifier as the key (Shift, then
/// Alt, Control, Meta: Qt cannot hold a key-less combination); Backtab is
/// Shift+Tab.
pub fn normalize_key(code: u32) -> u32 {
    let (key, mods) = (key_of(code), mods_of(code));
    if key == KEY_BACKTAB {
        return mods | SHIFT | KEY_TAB;
    }
    let bit = match key {
        KEY_SUPER_L | KEY_SUPER_R => 0,
        k => modifier_bit(k),
    };
    if bit == 0 && key != 0 {
        return code;
    }
    let m = mods | bit;
    for (b, k) in [
        (SHIFT, KEY_SHIFT),
        (ALT, KEY_ALT),
        (CTRL, KEY_CONTROL),
        (META, KEY_META),
    ] {
        if m & b != 0 {
            return (m & !b) | k;
        }
    }
    code
}

/// A sequence normalized; empty keys dropped.
pub fn normalize(seq: &[u32]) -> Vec<u32> {
    seq.iter()
        .filter(|&&c| c != 0)
        .map(|&c| normalize_key(c))
        .collect()
}

/// `QKeySequence::toString(PortableText)` of one key.
fn key_text(code: u32) -> Option<String> {
    let (key, mods) = (key_of(code), mods_of(code));
    if key == 0 || key == KEY_UNKNOWN {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for (b, n) in [
        (META, "Meta"),
        (CTRL, "Ctrl"),
        (ALT, "Alt"),
        (SHIFT, "Shift"),
        (KEYPAD, "Num"),
    ] {
        if mods & b != 0 {
            parts.push(n.to_owned());
        }
    }
    let name = if key < KEY_ESCAPE && key != 0x20 {
        char::from_u32(key)?.to_uppercase().collect()
    } else if (KEY_F1..=KEY_F35).contains(&key) {
        format!("F{}", key - KEY_F1 + 1)
    } else if let Some((_, n)) = QT_NAMES.iter().find(|(k, _)| *k == key) {
        (*n).to_owned()
    } else {
        char::from_u32(key)?.to_string()
    };
    parts.push(name);
    Some(parts.join("+"))
}

/// A sequence as `kglobalshortcutsrc` writes it (keys joined by `, `).
pub fn to_portable(seq: &[u32]) -> Option<String> {
    let keys: Option<Vec<String>> = seq
        .iter()
        .filter(|&&c| c != 0)
        .map(|&c| key_text(c))
        .collect();
    keys.filter(|k| !k.is_empty()).map(|k| k.join(", "))
}

/// `QKeySequencePrivate::decodeString(PortableText)` of one key.
fn decode_key(s: &str) -> Option<u32> {
    let lower = s.to_lowercase();
    let mut code = 0;
    let mut rest = lower.as_str();
    // Modifiers are the `name+` prefixes; a lone `+` is the key.
    loop {
        let trimmed = rest.trim_start();
        let found = [
            ("ctrl+", CTRL),
            ("shift+", SHIFT),
            ("alt+", ALT),
            ("meta+", META),
            ("num+", KEYPAD),
        ]
        .into_iter()
        .find(|(p, _)| trimmed.starts_with(p) && trimmed.len() > p.len());
        match found {
            Some((p, b)) => {
                code |= b;
                rest = &trimmed[p.len()..];
            }
            None => break,
        }
    }
    let key = rest.trim();
    if key.is_empty() {
        return None;
    }
    let mut chars = key.chars();
    let k = match (chars.next(), chars.next()) {
        (Some(c), None) => c.to_uppercase().next().map(u32::from)?,
        _ if key.starts_with('f')
            && key[1..].parse::<u32>().is_ok_and(|n| (1..=35).contains(&n)) =>
        {
            KEY_F1 + key[1..].parse::<u32>().ok()? - 1
        }
        _ => QT_NAMES
            .iter()
            .find(|(_, n)| n.to_lowercase() == key)
            .map(|(k, _)| *k)?,
    };
    Some(code | k)
}

/// `QKeySequence::fromString(PortableText)`: up to four keys separated by
/// commas (`Ctrl+X, Ctrl+Y`; `Ctrl+,` is the comma key). `none` and empty
/// text give `None`, as does a key Qt would not know.
pub fn from_portable(s: &str) -> Option<Vec<u32>> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut keys = Vec::new();
    let mut rest = s;
    while !rest.is_empty() && keys.len() < 4 {
        // Qt's assign: the first comma that is not the last character
        // (`Ctrl+,`) splits; `,,` keeps the first comma as the key.
        let mut split = rest.find(',').filter(|&p| p + 1 < rest.len());
        if let Some(p) = split
            && rest.as_bytes()[p + 1] == b','
        {
            split = Some(p + 1);
        }
        let (part, next) = match split {
            Some(p) => (
                &rest[..p],
                rest[p + 1..].strip_prefix(' ').unwrap_or(&rest[p + 1..]),
            ),
            None => (rest, ""),
        };
        keys.push(decode_key(part)?);
        rest = next;
    }
    Some(keys)
}

/// The canonical XKB name of a keysym (`U%04X` for a Unicode one).
fn keysym_name(sym: u32) -> Option<String> {
    if let Some((n, _)) = XKB_NAMES.iter().find(|(_, v)| *v == sym) {
        return Some((*n).to_owned());
    }
    if (XKB_F1..=XKB_F35).contains(&sym) {
        return Some(format!("F{}", sym - XKB_F1 + 1));
    }
    if (XKB_KP_0..=XKB_KP_9).contains(&sym) {
        return Some(format!("KP_{}", sym - XKB_KP_0));
    }
    (sym >= 0x0100_0100).then(|| format!("U{:04X}", sym - 0x0100_0000))
}

/// The keysym an XKB name means (case-sensitive first, as xkbcommon).
fn keysym_from_name(name: &str) -> Option<u32> {
    if let Some((_, v)) = XKB_NAMES.iter().find(|(n, _)| *n == name) {
        return Some(*v);
    }
    if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
        && (1..=35).contains(&n)
    {
        return Some(XKB_F1 + n - 1);
    }
    if let Some(n) = name.strip_prefix("KP_").and_then(|n| n.parse::<u32>().ok())
        && n <= 9
    {
        return Some(XKB_KP_0 + n);
    }
    if let Some(hex) = name.strip_prefix('U').filter(|h| h.len() >= 4)
        && let Ok(cp) = u32::from_str_radix(hex, 16)
    {
        return Some(if cp < 0x100 { cp } else { 0x0100_0000 + cp });
    }
    if let Some(hex) = name.strip_prefix("0x")
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        return Some(v);
    }
    XKB_NAMES
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}

/// `QXkbCommon::keysymToQtKey` without a keyboard state.
fn keysym_to_qt(sym: u32) -> Option<u32> {
    if (XKB_F1..=XKB_F35).contains(&sym) {
        return Some(KEY_F1 + sym - XKB_F1);
    }
    if (XKB_KP_0..=XKB_KP_9).contains(&sym) {
        return Some(u32::from(b'0') + sym - XKB_KP_0);
    }
    if (0x20..=0xff).contains(&sym) {
        let up: Vec<char> = char::from_u32(sym)?.to_uppercase().collect();
        return Some(match up.as_slice() {
            [c] if u32::from(*c) <= 0xff => u32::from(*c),
            _ => sym,
        });
    }
    if let Some((_, k)) = XKB_QT.iter().find(|(s, _)| *s == sym) {
        return Some(*k);
    }
    if (0x0100_0100..=0x0110_ffff).contains(&sym) {
        let up: Vec<char> = char::from_u32(sym - 0x0100_0000)?.to_uppercase().collect();
        return match up.as_slice() {
            [c] => Some(u32::from(*c)),
            _ => Some(sym - 0x0100_0000),
        };
    }
    None
}

/// The keysyms that give Qt key `key` (the main key and its keypad twin,
/// `Delete` and `Clear`…), canonical first.
fn keysyms_for(key: u32) -> Vec<u32> {
    if (KEY_F1..=KEY_F35).contains(&key) {
        return vec![XKB_F1 + key - KEY_F1];
    }
    if key < KEY_ESCAPE {
        let lower: Vec<char> = char::from_u32(key)
            .map(|c| c.to_lowercase().collect())
            .unwrap_or_default();
        let sym = match lower.as_slice() {
            [c] => u32::from(*c),
            _ => key,
        };
        let sym = if sym <= 0xff { sym } else { 0x0100_0000 + sym };
        let mut out = vec![sym];
        if (u32::from(b'0')..=u32::from(b'9')).contains(&key) {
            out.push(XKB_KP_0 + key - u32::from(b'0'));
        }
        out.extend(
            XKB_QT
                .iter()
                .filter(|(s, k)| *k == key && *s != sym)
                .map(|(s, _)| *s),
        );
        return out;
    }
    XKB_QT
        .iter()
        .filter(|(_, k)| *k == key)
        .map(|(s, _)| *s)
        .collect()
}

fn mod_names(mods: u32) -> Vec<&'static str> {
    let mut out = Vec::new();
    for (b, n) in [
        (META, "Super"),
        (CTRL, "Ctrl"),
        (ALT, "Alt"),
        (SHIFT, "Shift"),
    ] {
        if mods & b != 0 {
            out.push(n);
        }
    }
    out
}

/// One Qt key in Caelum's notation, each keysym that gives it (`Ctrl+plus`
/// and `Ctrl+KP_Add` for Qt's Ctrl++). Keypad and group modifiers are
/// dropped: KWin leaves them out of global shortcut matching.
pub fn to_caelum_key(code: u32) -> Vec<String> {
    let code = normalize_key(code);
    let (key, mods) = (key_of(code), mods_of(code) & (META | CTRL | ALT | SHIFT));
    let bit = modifier_bit(key);
    if bit != 0 {
        return vec![mod_names(mods | bit).join("+")];
    }
    let syms = keysyms_for(key);
    let prefix = mod_names(mods);
    syms.into_iter()
        .filter_map(keysym_name)
        .map(|n| {
            let mut p = prefix.clone();
            p.push(&n);
            p.join("+")
        })
        .collect()
}

/// A sequence in Caelum's notation: every combination of the keys'
/// alternatives (at most 8), each 1–4 chords. Empty when a key has none.
pub fn to_caelum(seq: &[u32]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![Vec::new()];
    for &code in seq.iter().filter(|&&c| c != 0) {
        let alts = to_caelum_key(code);
        let mut next = Vec::new();
        for prefix in &out {
            for a in &alts {
                if next.len() < 8 {
                    let mut p = prefix.clone();
                    p.push(a.clone());
                    next.push(p);
                }
            }
        }
        out = next;
    }
    out.retain(|s| !s.is_empty());
    out
}

/// A Caelum key (`Super+Alt+t`, `XF86AudioMute`, a lone `Super`) as a Qt
/// key code, normalized as kglobalacceld stores keys.
pub fn from_caelum(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    let (last, mods) = parts.split_last()?;
    let mut code = 0;
    let bit = |m: &str| match m.to_ascii_lowercase().as_str() {
        "shift" => Some(SHIFT),
        "ctrl" | "control" => Some(CTRL),
        "alt" => Some(ALT),
        "super" | "meta" | "logo" | "win" => Some(META),
        _ => None,
    };
    for m in mods {
        code |= bit(m)?;
    }
    if let Some(b) = bit(last) {
        return Some(normalize_key(code | b));
    }
    let name = if last.is_empty() { "plus" } else { last };
    let sym = keysym_from_name(name)?;
    let key = match sym {
        0xfe20 => return Some(normalize_key(code | SHIFT | KEY_TAB)), // ISO_Left_Tab
        0xff15 => return Some(code | ALT | KEY_PRINT),                // Sys_Req
        s => keysym_to_qt(s)?,
    };
    Some(normalize_key(code | key))
}

/// Whether Qt key `code` (no modifiers other than Shift) types a printable
/// ASCII character: the lock screen never lets such a key be a shortcut.
pub fn printable_unmodified(code: u32) -> bool {
    mods_of(code) & !SHIFT & !KEYPAD == 0 && (0x20..=0x7e).contains(&key_of(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: u32 = 0x41;
    const KEY_K: u32 = 0x4b;
    const VOLUME_UP: u32 = 0x0100_0072;

    #[test]
    fn portable_round_trip() {
        let cases: &[(&str, &[u32])] = &[
            ("Meta+K", &[META | KEY_K]),
            ("Meta+Shift+K", &[META | SHIFT | KEY_K]),
            ("Volume Up", &[VOLUME_UP]),
            ("Shift+Volume Up", &[SHIFT | VOLUME_UP]),
            ("Ctrl+X, Ctrl+Y", &[CTRL | 0x58, CTRL | 0x59]),
            ("Alt+F4", &[ALT | (KEY_F1 + 3)]),
            ("Meta", &[KEY_META]),
            ("Meta+Ctrl+Esc", &[META | CTRL | KEY_ESCAPE]),
            ("Ctrl++", &[CTRL | 0x2b]),
            ("Ctrl+,", &[CTRL | 0x2c]),
            ("Meta+PgUp", &[META | 0x0100_0016]),
            ("Microphone Mute", &[0x0100_0113]),
        ];
        for (text, seq) in cases {
            assert_eq!(from_portable(text).as_deref(), Some(*seq), "{text}");
            assert_eq!(to_portable(seq).as_deref(), Some(*text), "{text}");
        }
        assert_eq!(
            from_portable("meta+k").as_deref(),
            Some(&[META | KEY_K][..])
        );
        assert_eq!(from_portable("none"), None);
        assert_eq!(from_portable("Hyper+Q"), None);
    }

    #[test]
    fn normalization_follows_kglobalacceld() {
        assert_eq!(normalize_key(KEY_BACKTAB | ALT), ALT | SHIFT | KEY_TAB);
        assert_eq!(normalize_key(KEY_SHIFT | META), META | KEY_SHIFT);
        assert_eq!(normalize_key(KEY_META | SHIFT), META | KEY_SHIFT);
        assert_eq!(normalize_key(KEY_SUPER_L), KEY_SUPER_L);
        assert_eq!(to_caelum_key(KEY_SUPER_L), ["Super"]);
        assert_eq!(normalize_key(META | KEY_CONTROL), META | KEY_CONTROL);
    }

    #[test]
    fn caelum_notation() {
        assert_eq!(to_caelum_key(META | KEY_K), ["Super+k"]);
        assert_eq!(to_caelum_key(META | SHIFT | KEY_A), ["Super+Shift+a"]);
        assert_eq!(to_caelum_key(VOLUME_UP), ["XF86AudioRaiseVolume"]);
        assert_eq!(to_caelum_key(KEY_META), ["Super"]);
        assert_eq!(to_caelum_key(META | KEY_SHIFT), ["Super+Shift"]);
        assert_eq!(to_caelum_key(ALT | (KEY_F1 + 3)), ["Alt+F4"]);
        // Qt's Ctrl++ is the main and the keypad plus.
        let plus = to_caelum_key(CTRL | 0x2b);
        assert!(
            plus.contains(&"Ctrl+plus".to_owned()) && plus.contains(&"Ctrl+KP_Add".to_owned()),
            "{plus:?}"
        );
        assert_eq!(
            to_caelum(&[CTRL | 0x58, CTRL | 0x59]),
            [vec!["Ctrl+x".to_owned(), "Ctrl+y".to_owned()]]
        );
        for s in [
            "Super+Alt+t",
            "XF86AudioRaiseVolume",
            "Super",
            "Alt+F4",
            "Super+Prior",
            "Ctrl+plus",
            "Alt+grave",
            "Super+Shift+a",
        ] {
            let q = from_caelum(s).unwrap_or_else(|| panic!("{s}"));
            assert!(
                to_caelum_key(q).contains(&s.to_owned()),
                "{s} -> {q:#x} -> {:?}",
                to_caelum_key(q)
            );
        }
        assert_eq!(from_caelum("Super+Alt+t"), Some(META | ALT | 0x54));
        assert_eq!(from_caelum("Alt+ISO_Left_Tab"), Some(ALT | SHIFT | KEY_TAB));
        assert_eq!(from_caelum("Sys_Req"), Some(ALT | KEY_PRINT));
        assert_eq!(from_caelum("Hyperr+a"), None);
        assert!(printable_unmodified(SHIFT | KEY_A));
        assert!(!printable_unmodified(CTRL | KEY_A));
        assert!(!printable_unmodified(VOLUME_UP));
    }
}
