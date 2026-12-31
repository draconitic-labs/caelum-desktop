//! Which desktop entry a window belongs to, from its Wayland app id or
//! X11 class: one rule for the compositor (title-bar icons, the switcher,
//! launch feedback) and the shell (task manager, launcher), as Plasma's
//! task manager and KWin match them.

/// How a desktop entry matched a window, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    /// The desktop file id's stem is the app id (`org.kde.dolphin`).
    Stem,
    /// The entry's `StartupWMClass` is the app id (an X11 class, or an
    /// app id the toolkit took from it).
    StartupWmClass,
    /// The stem's last dotted part is the app id (`org.kde.dolphin` for
    /// `dolphin`).
    LastPart,
}

/// How the entry with desktop file id stem `stem` and `StartupWMClass`
/// `wm_class` matches the window with `app_id`, ignoring case; `None`
/// when it does not.
pub fn match_app_id(app_id: &str, stem: &str, wm_class: Option<&str>) -> Option<Match> {
    if app_id.is_empty() {
        None
    } else if stem.eq_ignore_ascii_case(app_id) {
        Some(Match::Stem)
    } else if wm_class.is_some_and(|c| c.eq_ignore_ascii_case(app_id)) {
        Some(Match::StartupWmClass)
    } else if stem
        .rsplit('.')
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case(app_id))
    {
        Some(Match::LastPart)
    } else {
        None
    }
}

/// The entry of `entries` the window with `app_id` belongs to: the best
/// [`Match`], the first of equals. `key` gives an entry's desktop file id
/// stem and `StartupWMClass`.
pub fn entry_for_app_id<T>(
    app_id: &str,
    entries: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> (&str, Option<&str>),
) -> Option<T> {
    let mut best: Option<(Match, T)> = None;
    for e in entries {
        let (stem, wm_class) = key(&e);
        if let Some(m) = match_app_id(app_id, stem, wm_class)
            && best.as_ref().is_none_or(|(b, _)| m < *b)
        {
            best = Some((m, e));
        }
    }
    best.map(|(_, e)| e)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Window app ids
    /// that name their desktop file only through `StartupWMClass`, a
    /// different case, or a dotted id.
    #[test]
    fn windows_find_their_entries() {
        let entries = [
            ("rashevsky", Some("rashevsky-desktop")),
            ("Consilium", Some("consilium-desktop")),
            ("local.reentry", None),
            ("com.draconitic.wallet", Some("Draconitic-wallet-gui")),
            ("org.kde.dolphin", None),
            ("hype-harvest", None),
        ];
        let find = |id: &str| entry_for_app_id(id, entries, |e| (e.0, e.1)).map(|e| e.0);
        assert_eq!(find("Rashevsky-desktop"), Some("rashevsky"));
        assert_eq!(find("consilium-desktop"), Some("Consilium"));
        assert_eq!(find("reentry"), Some("local.reentry"));
        assert_eq!(find("Draconitic-wallet-gui"), Some("com.draconitic.wallet"));
        assert_eq!(find("dolphin"), Some("org.kde.dolphin"));
        assert_eq!(find("Hype-harvest"), Some("hype-harvest"));
        assert_eq!(find("unknown"), None);
        assert_eq!(find(""), None);
    }

    #[test]
    fn a_stem_beats_a_class_beats_a_last_part() {
        let entries = [("org.x.foo", None), ("bar", Some("foo")), ("Foo", None)];
        let find = |id: &str| entry_for_app_id(id, entries, |e| (e.0, e.1)).map(|e| e.0);
        assert_eq!(find("foo"), Some("Foo"));
        assert_eq!(find("FOO"), Some("Foo"));
        let entries = [("org.x.foo", None), ("bar", Some("foo"))];
        assert_eq!(
            entry_for_app_id("foo", entries, |e| (e.0, e.1)).map(|e| e.0),
            Some("bar")
        );
    }
}
