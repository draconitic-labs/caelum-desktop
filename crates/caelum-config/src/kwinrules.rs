//! Imports KWin's window rules (`kwinrulesrc`) as [`WindowRule::Match`]
//! rules, in KWin's order (KWin 6.8 `rulebooksettings.cpp`, `rules.cpp`).
//!
//! Carried over: matching by window class (exact, substring, regex, whole
//! class) and by title, and the properties keep above, keep below, the
//! decoration policy (and the older no titlebar and frame), hide from
//! screenshots, the window shortcut, minimum size, maximum size and layer, with KWin's rule types "don't affect", "force" and "apply
//! initially" ("remember" is applied like "apply initially"). Everything else
//! is reported in the notes. A rule that also matches by window role,
//! machine, tag, parent window or window types is left out whole: imported
//! without that matcher it would apply to other windows too.

use crate::kconfig::{Cascade, KConfig};
use crate::{Config, DecorationPolicy, MatchKind, RuleMode, RuleValue, StackLayer, TextMatch, WindowRule, keys};
use std::path::Path;

/// `NET::AllTypesMask` covers these bits: Normal (0) to AppletPopup (18).
const ALL_TYPES: u64 = (1 << 19) - 1;

/// Reads `kwinrulesrc` (over its `kdedefaults` copy) from `config_home` and
/// appends its enabled rules to `cfg.windows.rules`.
pub fn import(config_home: &Path, cfg: &mut Config, notes: &mut Vec<String>) {
    let rc = Cascade(vec![KConfig::open(&config_home.join("kwinrulesrc")), KConfig::open(&config_home.join("kdedefaults").join("kwinrulesrc"))]);
    import_from(&rc, cfg, notes);
}

pub(crate) fn import_from(rc: &Cascade, cfg: &mut Config, notes: &mut Vec<String>) {
    for group in order(rc) {
        if let Some(rule) = rule(rc, &group, notes) {
            cfg.windows.rules.push(rule);
        }
    }
}

fn is_meta(group: &str) -> bool {
    group == "General" || group.starts_with('$')
}

/// A KConfig string list (`a,b,c`; `\,` keeps a comma).
fn list(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.last_mut().expect("non-empty").extend(chars.next()),
            ',' => out.push(String::new()),
            c => out.last_mut().expect("non-empty").push(c),
        }
    }
    out.retain(|g| !g.is_empty());
    out
}

/// KWin's rule order: the legacy `rules` list if set, else `Order`, keeping
/// groups that exist; groups neither lists are put first.
fn order(rc: &Cascade) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    for c in &rc.0 {
        for g in c.groups() {
            if let [name] = g
                && !is_meta(name)
                && !groups.contains(name)
            {
                groups.push(name.clone());
            }
        }
    }
    let legacy = rc.get(&["General"], "rules").map(list).filter(|l| !l.is_empty());
    let listed = legacy.or_else(|| rc.get(&["General"], "Order").map(list)).unwrap_or_default();
    let mut order: Vec<String> = Vec::new();
    for g in listed {
        if groups.contains(&g) && !order.contains(&g) {
            order.push(g);
        }
    }
    for g in groups {
        if !order.contains(&g) {
            order.insert(0, g);
        }
    }
    order
}

fn text(value: Option<&str>, kind: i64) -> Option<TextMatch> {
    let kind = match kind {
        1 => MatchKind::Exact,
        2 => MatchKind::Substring,
        3 => MatchKind::Regex,
        _ => return None,
    };
    Some(TextMatch { value: value.unwrap_or("").to_owned(), kind })
}

/// `w,h` as KConfig writes a `QSize`.
fn size(v: Option<&str>) -> Option<[u32; 2]> {
    let (w, h) = v?.split_once(',')?;
    Some([w.trim().parse().ok()?, h.trim().parse().ok()?])
}

/// The layer names of `rulesettings.kcfg`, or their index.
fn layer(v: Option<&str>) -> StackLayer {
    use StackLayer::*;
    const ALL: [StackLayer; 10] = [Desktop, Below, Normal, Above, Notification, Fullscreen, Popup, CriticalNotification, Osd, Overlay];
    let v = v.unwrap_or("").trim();
    match v {
        "desktop" => Desktop,
        "below" => Below,
        "normal" => Normal,
        "above" => Above,
        "notification" => Notification,
        "fullscreen" => Fullscreen,
        "popup" => Popup,
        "critical-notification" => CriticalNotification,
        "osd" => Osd,
        "overlay" => Overlay,
        _ => v.parse::<usize>().ok().and_then(|i| ALL.get(i).copied()).unwrap_or(Normal),
    }
}

/// A `decorationpolicy` value: the kcfg choice's name or its number.
fn policy(v: Option<&str>) -> DecorationPolicy {
    match v.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "none" | "0" => DecorationPolicy::None,
        "server" | "2" => DecorationPolicy::Server,
        "shadow" | "3" => DecorationPolicy::Shadow,
        _ => DecorationPolicy::ClientPreference,
    }
}

/// A `shortcut` value as the keys it offers, in Caelum's syntax: one key
/// (`Meta+Ctrl+A`), or groups split by ` - ` whose `base+(chars)` stands
/// for base+char for each char (`Alt+Ctrl+(ABC) - Meta+(XY)`), as KWin's
/// `Window::setShortcut` reads it. Keys Caelum cannot place are left out.
fn shortcut_keys(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    for g in v.split(" - ") {
        match (g.rfind("+("), g.rfind(')')) {
            (Some(i), Some(j)) if j > i => out.extend(g[i + 2..j].chars().filter_map(|c| keys::from_kde(&format!("{}{c}", &g[..=i])))),
            _ => out.extend(keys::from_kde(g)),
        }
    }
    out
}

/// The properties this importer carries over, by their `…rule` key.
const HANDLED: [&str; 10] = ["aboverule", "minsizerule", "maxsizerule", "layerrule", "belowrule", "decorationpolicyrule", "noborderrule", "excludefromcapturerule", "shortcutrule", "adaptivesyncrule"];

fn rule(rc: &Cascade, g: &str, notes: &mut Vec<String>) -> Option<WindowRule> {
    let get = |k: &str| rc.get(&[g], k);
    let int = |k: &str| get(k).and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0);
    if get("Enabled") == Some("false") {
        return None;
    }
    let description = get("Description").or_else(|| get("description")).unwrap_or("").to_owned();
    let name = if description.is_empty() { g } else { &description };

    let mut matchers = Vec::new();
    for (key, what) in [("windowrolematch", "window role"), ("clientmachinematch", "machine"), ("tagmatch", "tag"), ("hastransientparentmatch", "parent window")] {
        if int(key) != 0 {
            matchers.push(what);
        }
    }
    if get("types").and_then(|v| v.trim().parse::<u64>().ok()).is_some_and(|t| t & ALL_TYPES != ALL_TYPES) {
        matchers.push("window types");
    }
    if !matchers.is_empty() {
        notes.push(format!("KWin window rule \"{name}\" also matches by {}, which Caelum cannot tell; left out", matchers.join(", ")));
        return None;
    }

    let mut dropped: Vec<String> = Vec::new();
    // "Set" rules: every type is stored as written (`READ_SET_RULE`).
    let mut set = |key: &str, what: &str| match int(&format!("{key}rule")) {
            1 => Some(RuleMode::DontAffect),
            2 => Some(RuleMode::Force),
            3 => Some(RuleMode::Apply),
            4 => {
                notes.push(format!("KWin window rule \"{name}\": {what} \"remember\" is applied when the window appears; later changes are not remembered"));
                Some(RuleMode::Apply)
            }
            0 => None,
            _ => {
                dropped.push(key.into());
                None
            }
    };
    let flag = |key: &str| get(key) == Some("true");
    let keep_above = set("above", "keep above").map(|mode| RuleValue { mode, value: flag("above") });
    let keep_below = set("below", "keep below").map(|mode| RuleValue { mode, value: flag("below") });
    let exclude_from_capture = set("excludefromcapture", "hide from screenshots").map(|mode| RuleValue { mode, value: flag("excludefromcapture") });
    let shortcut = set("shortcut", "window shortcut").map(|mode| RuleValue { mode, value: shortcut_keys(get("shortcut").unwrap_or("")) });
    // KWin turns the older `noborder` rule into a decoration policy: none,
    // or always server-side (`RuleBookSettings::usrRead`).
    let decoration = if int("noborderrule") != 0 {
        set("noborder", "no titlebar and frame").map(|mode| RuleValue { mode, value: if flag("noborder") { DecorationPolicy::None } else { DecorationPolicy::Server } })
    } else {
        set("decorationpolicy", "decoration policy").map(|mode| RuleValue { mode, value: policy(get("decorationpolicy")) })
    };
    // "Force" rules: only don't affect, force and force temporarily are read
    // (`convertForceRule`); any other type is unused.
    let mut force = |key: &str| match int(&format!("{key}rule")) {
        1 => Some(RuleMode::DontAffect),
        2 => Some(RuleMode::Force),
        6 => {
            dropped.push(key.to_owned());
            None
        }
        _ => None,
    };
    let min_mode = force("minsize");
    let max_mode = force("maxsize");
    let layer_mode = force("layer");
    let min_size = min_mode.map(|mode| RuleValue { mode, value: size(get("minsize")).filter(|s| s[0] > 0 && s[1] > 0).unwrap_or([1, 1]) });
    let max_size = max_mode.map(|mode| RuleValue { mode, value: size(get("maxsize")).filter(|s| s[0] > 0 && s[1] > 0).unwrap_or([32767, 32767]) });
    let layer = layer_mode.map(|mode| RuleValue { mode, value: layer(get("layer")) });
    let adaptive_sync = force("adaptivesync").map(|mode| RuleValue { mode, value: flag("adaptivesync") });

    for c in &rc.0 {
        for (key, value) in c.group(&[g]).into_iter().flatten() {
            if let Some(prop) = key.strip_suffix("rule")
                && !HANDLED.contains(&key.as_str())
                && value.trim().parse::<i64>().is_ok_and(|v| v != 0)
                && !dropped.iter().any(|d| d == prop)
            {
                dropped.push(prop.to_owned());
            }
        }
    }
    dropped.sort();
    let none_kept = keep_above.is_none() && keep_below.is_none() && decoration.is_none() && exclude_from_capture.is_none() && shortcut.is_none() && min_size.is_none() && max_size.is_none() && layer.is_none() && adaptive_sync.is_none();
    if !dropped.is_empty() {
        let tail = if none_kept { "; nothing else to carry over, so the rule was left out" } else { "" };
        notes.push(format!("KWin window rule \"{name}\": {} not carried over{tail}", dropped.join(", ")));
    }
    if none_kept {
        return None;
    }
    Some(WindowRule::Match {
        description,
        class: text(get("wmclass"), int("wmclassmatch")),
        whole_class: get("wmclasscomplete") == Some("true"),
        title: text(get("title"), int("titlematch")),
        keep_above,
        min_size,
        max_size,
        layer,
        keep_below,
        decoration,
        exclude_from_capture,
        shortcut,
        adaptive_sync,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(files: &[&str]) -> (Vec<WindowRule>, Vec<String>) {
        let rc = Cascade(files.iter().map(|t| KConfig::parse(t)).collect());
        let mut cfg = Config::default();
        let mut notes = Vec::new();
        import_from(&rc, &mut cfg, &mut notes);
        (cfg.windows.rules, notes)
    }

    /// The user's `~/.config/kwinrulesrc`.
    const RULES: &str = "[General]\nOrder=market-trading-companion,market-signal-desk-layer\n\n\
        [market-signal-desk-layer]\nDescription=Market dashboard below companion during fullscreen\nlayer=normal\nlayerrule=2\n\
        wmclass=Market-signal-desk\nwmclasscomplete=false\nwmclassmatch=1\n\n\
        [market-trading-companion]\nDescription=Market Trading compact companion\nabove=true\naboverule=3\nminsize=240,300\n\
        minsizerule=2\nwmclass=market-trading\nwmclasscomplete=false\nwmclassmatch=1\n";

    #[test]
    fn two_rules() {
        let (rules, notes) = run(&[RULES]);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(
            rules,
            [
                WindowRule::Match {
                    description: "Market Trading compact companion".into(),
                    class: Some(TextMatch { value: "market-trading".into(), kind: MatchKind::Exact }),
                    whole_class: false,
                    title: None,
                    keep_above: Some(RuleValue { mode: RuleMode::Apply, value: true }),
                    min_size: Some(RuleValue { mode: RuleMode::Force, value: [240, 300] }),
                    max_size: None,
                    layer: None,
                    keep_below: None,
                    decoration: None,
                    exclude_from_capture: None,
                    shortcut: None,
                    adaptive_sync: None,
                },
                WindowRule::Match {
                    description: "Market dashboard below companion during fullscreen".into(),
                    class: Some(TextMatch { value: "Market-signal-desk".into(), kind: MatchKind::Exact }),
                    whole_class: false,
                    title: None,
                    keep_above: None,
                    min_size: None,
                    max_size: None,
                    layer: Some(RuleValue { mode: RuleMode::Force, value: StackLayer::Normal }),
                    keep_below: None,
                    decoration: None,
                    exclude_from_capture: None,
                    shortcut: None,
                    adaptive_sync: None,
                },
            ]
        );
        // The result survives a TOML round trip.
        let mut cfg = Config::default();
        cfg.windows.rules = rules;
        assert_eq!(Config::from_toml(&cfg.to_toml().unwrap()).unwrap(), cfg);
    }

    #[test]
    fn order_legacy_and_unlisted() {
        let text = "[General]\nOrder=b,a\nrules=a,b\n[a]\nwmclass=x\nwmclassmatch=1\nabove=true\naboverule=2\n\
                    [b]\nwmclass=y\nwmclassmatch=1\nabove=true\naboverule=2\n[c]\nabove=false\naboverule=1\n";
        let (rules, _) = run(&[text]);
        let classes: Vec<Option<String>> = rules
            .iter()
            .map(|r| match r {
                WindowRule::Match { class, .. } => class.as_ref().map(|c| c.value.clone()),
                _ => None,
            })
            .collect();
        // The legacy list wins over Order; the unlisted rule `c` comes first.
        assert_eq!(classes, [None, Some("x".into()), Some("y".into())]);
    }

    #[test]
    fn modes_values_and_notes() {
        let text = "[r1]\nDescription=One\nwmclass=a b\nwmclassmatch=3\nwmclasscomplete=true\ntitle=Tab\ntitlematch=2\n\
                    above=true\naboverule=4\nmaxsize=0,0\nmaxsizerule=2\nlayer=5\nlayerrule=1\nminsizerule=3\nsizerule=3\nsize=10,10\n\
                    [r2]\nDescription=Two\nwindowrolematch=1\nwindowrole=x\nabove=true\naboverule=2\n\
                    [r3]\nDescription=Three\ntypes=1\nabove=true\naboverule=2\n\
                    [r4]\nDescription=Four\nEnabled=false\nabove=true\naboverule=2\n\
                    [r5]\nDescription=Five\nposition=0,0\npositionrule=2\nminsizerule=6\n";
        let (rules, notes) = run(&[text]);
        assert_eq!(
            rules,
            [WindowRule::Match {
                description: "One".into(),
                class: Some(TextMatch { value: "a b".into(), kind: MatchKind::Regex }),
                whole_class: true,
                title: Some(TextMatch { value: "Tab".into(), kind: MatchKind::Substring }),
                keep_above: Some(RuleValue { mode: RuleMode::Apply, value: true }),
                min_size: None,
                max_size: Some(RuleValue { mode: RuleMode::Force, value: [32767, 32767] }),
                layer: Some(RuleValue { mode: RuleMode::DontAffect, value: StackLayer::Fullscreen }),
                keep_below: None,
                decoration: None,
                exclude_from_capture: None,
                shortcut: None,
                adaptive_sync: None,
            }]
        );
        let joined = notes.join("\n");
        assert!(joined.contains("\"One\": keep above \"remember\""), "{joined}");
        assert!(joined.contains("\"One\": size not carried over"), "{joined}");
        assert!(joined.contains("\"Two\" also matches by window role"), "{joined}");
        assert!(joined.contains("\"Three\" also matches by window types"), "{joined}");
        assert!(!joined.contains("Four"), "{joined}");
        assert!(joined.contains("\"Five\": minsize, position not carried over; nothing else"), "{joined}");
    }

    /// `adaptivesync` is a force rule (`READ_FORCE_RULE`): variable refresh
    /// kept off for one game, on for a windowed emulator; a set-rule type
    /// is unused, as in KWin's `convertForceRule`.
    #[test]
    fn adaptive_sync() {
        let text = "[a]\nDescription=No VRR\nwmclass=game\nwmclassmatch=1\nadaptivesync=false\nadaptivesyncrule=2\n\
                    [b]\nDescription=Windowed VRR\nwmclass=emu\nwmclassmatch=1\nadaptivesync=true\nadaptivesyncrule=2\n\
                    [c]\nDescription=Unused\nwmclass=x\nwmclassmatch=1\nadaptivesync=true\nadaptivesyncrule=3\n";
        let (rules, notes) = run(&[text]);
        assert!(notes.is_empty(), "{notes:?}");
        let mut vrr: Vec<(String, Option<RuleValue<bool>>)> = rules
            .iter()
            .filter_map(|r| match r {
                WindowRule::Match { description, adaptive_sync, .. } => Some((description.clone(), adaptive_sync.clone())),
                _ => None,
            })
            .collect();
        vrr.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            vrr,
            [
                ("No VRR".into(), Some(RuleValue { mode: RuleMode::Force, value: false })),
                ("Windowed VRR".into(), Some(RuleValue { mode: RuleMode::Force, value: true })),
            ]
        );
    }

    /// `below` reads as `above` does, and a rule with only it is kept.
    #[test]
    fn keep_below() {
        let text = "[r]\nDescription=Low\nwmclass=x\nwmclassmatch=1\nbelow=true\nbelowrule=2\n\
                    [s]\nDescription=Remembered\nwmclass=y\nwmclassmatch=1\nbelow=false\nbelowrule=4\n";
        let (rules, notes) = run(&[text]);
        let below = |d: &str| {
            rules.iter().find_map(|r| match r {
                WindowRule::Match { description, keep_below, keep_above, .. } if description == d => Some((keep_below.clone(), keep_above.clone())),
                _ => None,
            })
        };
        assert_eq!(below("Low"), Some((Some(RuleValue { mode: RuleMode::Force, value: true }), None)));
        assert_eq!(below("Remembered"), Some((Some(RuleValue { mode: RuleMode::Apply, value: false }), None)));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("\"Remembered\": keep below \"remember\""), "{notes:?}");
    }

    /// The decoration policy by name or number, the older `noborder` as KWin
    /// turns it into one, and hiding from screenshots.
    #[test]
    fn decoration_and_capture() {
        let text = "[a]\nDescription=A\nwmclass=a\nwmclassmatch=1\ndecorationpolicy=none\ndecorationpolicyrule=2\nexcludefromcapture=true\nexcludefromcapturerule=3\n\
                    [b]\nDescription=B\nwmclass=b\nwmclassmatch=1\ndecorationpolicy=2\ndecorationpolicyrule=3\n\
                    [c]\nDescription=C\nwmclass=c\nwmclassmatch=1\nnoborder=false\nnoborderrule=2\ndecorationpolicy=none\ndecorationpolicyrule=3\n\
                    [d]\nDescription=D\nwmclass=d\nwmclassmatch=1\nnoborder=true\nnoborderrule=3\n";
        let (rules, notes) = run(&[text]);
        let get = |d: &str| {
            rules.iter().find_map(|r| match r {
                WindowRule::Match { description, decoration, exclude_from_capture, .. } if description == d => Some((decoration.clone(), exclude_from_capture.clone())),
                _ => None,
            })
        };
        fn v<T>(mode: RuleMode, value: T) -> Option<RuleValue<T>> {
            Some(RuleValue { mode, value })
        }
        assert_eq!(get("A"), Some((v(RuleMode::Force, DecorationPolicy::None), v(RuleMode::Apply, true))));
        assert_eq!(get("B"), Some((v(RuleMode::Apply, DecorationPolicy::Server), None)));
        assert_eq!(get("C"), Some((v(RuleMode::Force, DecorationPolicy::Server), None)));
        assert_eq!(get("D"), Some((v(RuleMode::Apply, DecorationPolicy::None), None)));
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// The window shortcut, one key or KWin's groups (`Window::setShortcut`).
    #[test]
    fn shortcut() {
        let text = "[a]\nDescription=A\nwmclass=a\nwmclassmatch=1\nshortcut=Meta+Ctrl+K\nshortcutrule=2\n\
                    [b]\nDescription=B\nwmclass=b\nwmclassmatch=1\nshortcut=Alt+Ctrl+(AB) - Meta+(X) - Meta+F2\nshortcutrule=3\n";
        let (rules, notes) = run(&[text]);
        let get = |d: &str| {
            rules.iter().find_map(|r| match r {
                WindowRule::Match { description, shortcut, .. } if description == d => shortcut.clone(),
                _ => None,
            })
        };
        let v = |mode, keys: &[&str]| Some(RuleValue { mode, value: keys.iter().map(|k| k.to_string()).collect::<Vec<_>>() });
        assert_eq!(get("A"), v(RuleMode::Force, &["Super+Ctrl+k"]));
        assert_eq!(get("B"), v(RuleMode::Apply, &["Alt+Ctrl+a", "Alt+Ctrl+b", "Super+x", "Super+F2"]));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(shortcut_keys(""), Vec::<String>::new());
    }

    #[test]
    fn lists_and_layers() {
        assert_eq!(list("a,b\\,c,,d"), ["a", "b,c", "d"]);
        assert_eq!(layer(Some("critical-notification")), StackLayer::CriticalNotification);
        assert_eq!(layer(Some("9")), StackLayer::Overlay);
        assert_eq!(layer(Some("bogus")), StackLayer::Normal);
        assert_eq!(size(Some("240,300")), Some([240, 300]));
    }
}
