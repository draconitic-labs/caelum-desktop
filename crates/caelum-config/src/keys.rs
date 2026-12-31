//! Key names: KDE's shortcut notation (`Meta+Alt+T`, `Volume Down`) to
//! Caelum's (`Super+Alt+t`, `XF86AudioLowerVolume`), which uses XKB keysym
//! names so the compositor can look keys up directly.

/// KDE key names that differ from XKB keysym names.
const KDE_TO_XKB: &[(&str, &str)] = &[
    ("Esc", "Escape"),
    ("Escape", "Escape"),
    ("Tab", "Tab"),
    ("Backtab", "ISO_Left_Tab"),
    ("Backspace", "BackSpace"),
    ("Return", "Return"),
    ("Enter", "KP_Enter"),
    ("Ins", "Insert"),
    ("Del", "Delete"),
    ("Pause", "Pause"),
    ("Print", "Print"),
    ("SysReq", "Sys_Req"),
    ("Home", "Home"),
    ("End", "End"),
    ("Left", "Left"),
    ("Up", "Up"),
    ("Right", "Right"),
    ("Down", "Down"),
    ("PgUp", "Prior"),
    ("PgDown", "Next"),
    ("CapsLock", "Caps_Lock"),
    ("NumLock", "Num_Lock"),
    ("ScrollLock", "Scroll_Lock"),
    ("Menu", "Menu"),
    ("Space", "space"),
    ("+", "plus"),
    ("=", "equal"),
    ("-", "minus"),
    ("`", "grave"),
    ("~", "asciitilde"),
    ("!", "exclam"),
    ("@", "at"),
    ("#", "numbersign"),
    ("$", "dollar"),
    ("%", "percent"),
    ("^", "asciicircum"),
    ("&", "ampersand"),
    ("*", "asterisk"),
    ("(", "parenleft"),
    (")", "parenright"),
    ("_", "underscore"),
    ("[", "bracketleft"),
    ("]", "bracketright"),
    ("{", "braceleft"),
    ("}", "braceright"),
    ("\\", "backslash"),
    ("|", "bar"),
    (";", "semicolon"),
    (":", "colon"),
    ("'", "apostrophe"),
    ("\"", "quotedbl"),
    (",", "comma"),
    ("<", "less"),
    (".", "period"),
    (">", "greater"),
    ("/", "slash"),
    ("?", "question"),
    ("Volume Up", "XF86AudioRaiseVolume"),
    ("Volume Down", "XF86AudioLowerVolume"),
    ("Volume Mute", "XF86AudioMute"),
    ("Microphone Mute", "XF86AudioMicMute"),
    // Qt's "Microphone Volume Up/Down" have no XKB keysym, so no key can
    // send them (in Plasma either); they are left out on import.
    ("Media Play", "XF86AudioPlay"),
    ("Media Pause", "XF86AudioPause"),
    ("Media Stop", "XF86AudioStop"),
    ("Media Next", "XF86AudioNext"),
    ("Media Previous", "XF86AudioPrev"),
    ("Media Rewind", "XF86AudioRewind"),
    ("Media Fast Forward", "XF86AudioForward"),
    ("Media Record", "XF86AudioRecord"),
    ("Monitor Brightness Up", "XF86MonBrightnessUp"),
    ("Monitor Brightness Down", "XF86MonBrightnessDown"),
    ("Keyboard Brightness Up", "XF86KbdBrightnessUp"),
    ("Keyboard Brightness Down", "XF86KbdBrightnessDown"),
    ("Keyboard Light On/Off", "XF86KbdLightOnOff"),
    ("Screensaver", "XF86ScreenSaver"),
    ("Hibernate", "XF86Hibernate"),
    ("Sleep", "XF86Sleep"),
    ("Suspend", "XF86Suspend"),
    ("Power Off", "XF86PowerOff"),
    ("Power Down", "XF86PowerDown"),
    ("Battery", "XF86Battery"),
    ("Calculator", "XF86Calculator"),
    ("Search", "XF86Search"),
    ("Home Page", "XF86HomePage"),
    ("Favorites", "XF86Favorites"),
    ("Mail", "XF86Mail"),
    ("Explorer", "XF86Explorer"),
    ("Touchpad Toggle", "XF86TouchpadToggle"),
    ("Touchpad On", "XF86TouchpadOn"),
    ("Touchpad Off", "XF86TouchpadOff"),
    ("Tools", "XF86Tools"),
    ("WWW", "XF86WWW"),
];

/// Converts one KDE key sequence, e.g. `Meta+Alt+T`, `Meta++`, `Volume Down`,
/// or a lone `Meta`. Returns `None` for multi-key chords (`Ctrl+X, Ctrl+Y`)
/// and names it cannot place.
pub fn from_kde(seq: &str) -> Option<String> {
    let seq = seq.trim();
    if seq.is_empty() || seq.eq_ignore_ascii_case("none") || seq.contains(", ") {
        return None;
    }
    // The key itself may be `+`: `Meta++`.
    let (mods, key) = if let Some(rest) = seq.strip_suffix("++") {
        (rest, "+")
    } else if seq == "+" {
        ("", "+")
    } else {
        match seq.rsplit_once('+') {
            Some((m, k)) => (m, k),
            None => ("", seq),
        }
    };
    let mut out: Vec<&str> = Vec::new();
    for m in mods.split('+').filter(|m| !m.is_empty()) {
        out.push(modifier(m)?);
    }
    if let Some(m) = modifier(key) {
        // A lone modifier, as in the launcher's `Meta` binding.
        if !out.is_empty() {
            return None;
        }
        return Some(m.to_owned());
    }
    let key = keysym(key)?;
    let mut s = out.join("+");
    if !s.is_empty() {
        s.push('+');
    }
    s.push_str(&key);
    Some(s)
}

fn modifier(m: &str) -> Option<&'static str> {
    Some(match m {
        "Meta" | "Super" => "Super",
        "Ctrl" | "Control" => "Ctrl",
        "Alt" => "Alt",
        "Shift" => "Shift",
        _ => return None,
    })
}

fn keysym(k: &str) -> Option<String> {
    if let Some((_, x)) = KDE_TO_XKB.iter().find(|(kde, _)| *kde == k) {
        return Some((*x).to_owned());
    }
    if let Some(letter) = k.strip_prefix("Launch (").and_then(|r| r.strip_suffix(')')) {
        return Some(format!("XF86Launch{letter}"));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        // Letters are lower-case keysyms; digits are their own names.
        (Some(c), None) if c.is_ascii_alphabetic() => Some(c.to_ascii_lowercase().to_string()),
        (Some(c), None) if c.is_ascii_digit() => Some(c.to_string()),
        _ if k.starts_with('F') && k[1..].parse::<u8>().is_ok_and(|n| (1..=35).contains(&n)) => Some(k.to_owned()),
        _ => None,
    }
}

/// The other way: Caelum's `Super+Prior` as KDE writes and shows it,
/// `Meta+PgUp` (the window menu shows shortcuts so).
pub fn to_kde(keys: &str) -> String {
    let (mods, key) = match keys.strip_suffix("+plus") {
        Some(m) => (m, "plus"),
        None => keys.rsplit_once('+').unwrap_or(("", keys)),
    };
    let mut out: Vec<String> = mods.split('+').filter(|m| !m.is_empty()).map(|m| if m == "Super" { "Meta".to_owned() } else { m.to_owned() }).collect();
    let name = if let Some((kde, _)) = KDE_TO_XKB.iter().find(|(_, x)| *x == key) {
        (*kde).to_owned()
    } else if let Some(letter) = key.strip_prefix("XF86Launch") {
        format!("Launch ({letter})")
    } else if key == "Super" {
        "Meta".to_owned()
    } else if key.len() == 1 {
        key.to_ascii_uppercase()
    } else {
        key.to_owned()
    };
    out.push(name);
    out.join("+")
}

#[cfg(test)]
mod tests {
    use super::{from_kde, to_kde};

    #[test]
    fn back_to_kde() {
        for kde in ["Meta+PgUp", "Alt+F4", "Meta+Alt+T", "Meta++", "Shift+Volume Down", "Launch (C)", "Meta", "Meta+Ctrl+Esc", "Ctrl+Alt+Del"] {
            assert_eq!(to_kde(&from_kde(kde).unwrap()), kde);
        }
    }

    #[test]
    fn conversions() {
        assert_eq!(from_kde("Meta+Alt+T").as_deref(), Some("Super+Alt+t"));
        assert_eq!(from_kde("Alt+F4").as_deref(), Some("Alt+F4"));
        assert_eq!(from_kde("Meta++").as_deref(), Some("Super+plus"));
        assert_eq!(from_kde("Meta+=").as_deref(), Some("Super+equal"));
        assert_eq!(from_kde("Alt+`").as_deref(), Some("Alt+grave"));
        assert_eq!(from_kde("Shift+Volume Down").as_deref(), Some("Shift+XF86AudioLowerVolume"));
        assert_eq!(from_kde("Launch (C)").as_deref(), Some("XF86LaunchC"));
        assert_eq!(from_kde("Meta").as_deref(), Some("Super"));
        assert_eq!(from_kde("Meta+PgUp").as_deref(), Some("Super+Prior"));
        assert_eq!(from_kde("Meta+Ctrl+Esc").as_deref(), Some("Super+Ctrl+Escape"));
        assert_eq!(from_kde("none"), None);
        assert_eq!(from_kde("Ctrl+X, Ctrl+Y"), None);
        assert_eq!(from_kde("Hyper+Q"), None);
    }
}
