//! KWin's window rules (`WindowRule::Match`, imported from `kwinrulesrc`):
//! which rules a window matches, and the properties Caelum takes from them:
//! keep above and below, the decoration policy, hiding from screenshots,
//! the window's shortcut, minimum and maximum size, the stacking layer and
//! variable refresh (`tearing.rs`).
//!
//! For each property the first matching rule that sets it decides, even
//! when its mode does not apply at that moment (KWin's
//! `WindowRules::check*`). Rules are compiled once per config change;
//! matching runs when asked (map, restack, resize, title or class change).
//! Only variable refresh, which every frame asks about, is kept per window,
//! set where forced values apply (map, reload, title or class change).

use caelum_config::{DecorationPolicy, MatchKind, RuleMode, RuleValue, StackLayer, TextMatch, WindowRule};
use smithay::desktop::{Window, WindowSurface};
use smithay::utils::{Logical, Rectangle, Size};

use super::{WmData, app_id, title};
use crate::state::State;

enum Text {
    Exact(String),
    Substring(String),
    /// `None`: the pattern does not compile and, like KWin's invalid
    /// `QRegularExpression`, matches nothing.
    Regex(Option<regex_lite::Regex>),
}

impl Text {
    fn new(t: &TextMatch) -> Text {
        match t.kind {
            MatchKind::Exact => Text::Exact(t.value.clone()),
            MatchKind::Substring => Text::Substring(t.value.clone()),
            MatchKind::Regex => Text::Regex(match regex_lite::Regex::new(&t.value) {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!("window rule regex {:?}: {e}", t.value);
                    None
                }
            }),
        }
    }

    /// KWin's `matchWMClass` / `matchTitle`: case-sensitive; a regex
    /// matches anywhere unless anchored.
    fn matches(&self, s: &str) -> bool {
        match self {
            Text::Exact(v) => s == v,
            Text::Substring(v) => s.contains(v.as_str()),
            Text::Regex(r) => r.as_ref().is_some_and(|r| r.is_match(s)),
        }
    }
}

struct Rule {
    class: Option<Text>,
    whole_class: bool,
    title: Option<Text>,
    keep_above: Option<RuleValue<bool>>,
    min_size: Option<RuleValue<[u32; 2]>>,
    max_size: Option<RuleValue<[u32; 2]>>,
    layer: Option<RuleValue<StackLayer>>,
    keep_below: Option<RuleValue<bool>>,
    decoration: Option<RuleValue<DecorationPolicy>>,
    exclude_from_capture: Option<RuleValue<bool>>,
    shortcut: Option<RuleValue<Vec<String>>>,
    adaptive_sync: Option<RuleValue<bool>>,
}

/// The compiled `match` rules.
#[derive(Default)]
pub struct RuleBook {
    rules: Vec<Rule>,
    /// The config's `match` rules they were compiled from.
    source: Vec<WindowRule>,
    /// Some rule matches titles: title changes re-evaluate the rules.
    by_title: bool,
    /// Some rule matches the whole class (it needs the instance name).
    by_whole_class: bool,
}

/// What a window offers to rules.
struct Subject {
    class: String,
    /// "instance class" (X11) or "executable app-id" (Wayland).
    whole_class: String,
    /// The title with whitespace collapsed (KWin's `captionNormal`).
    title: String,
}

impl Rule {
    fn matches(&self, s: &Subject) -> bool {
        let class = if self.whole_class {
            &s.whole_class
        } else {
            &s.class
        };
        self.class.as_ref().is_none_or(|m| m.matches(class))
            && self.title.as_ref().is_none_or(|m| m.matches(&s.title))
    }
}

impl RuleBook {
    fn is_match(r: &WindowRule) -> bool {
        matches!(r, WindowRule::Match { .. })
    }

    /// Recompiles when the config's `match` rules changed; true if they did.
    fn sync(&mut self, config: &[WindowRule]) -> bool {
        if self.source.iter().eq(config.iter().filter(|r| Self::is_match(r))) {
            return false;
        }
        self.source = config.iter().filter(|r| Self::is_match(r)).cloned().collect();
        self.rules = self
            .source
            .iter()
            .filter_map(|r| match r {
                WindowRule::Match {
                    class,
                    whole_class,
                    title,
                    keep_above,
                    min_size,
                    max_size,
                    layer,
                    keep_below,
                    decoration,
                    exclude_from_capture,
                    shortcut,
                    adaptive_sync,
                    ..
                } => Some(Rule {
                    class: class.as_ref().map(Text::new),
                    whole_class: *whole_class,
                    title: title.as_ref().map(Text::new),
                    keep_above: keep_above.clone(),
                    min_size: min_size.clone(),
                    max_size: max_size.clone(),
                    layer: layer.clone(),
                    keep_below: keep_below.clone(),
                    decoration: decoration.clone(),
                    exclude_from_capture: exclude_from_capture.clone(),
                    shortcut: shortcut.clone(),
                    adaptive_sync: adaptive_sync.clone(),
                }),
                _ => None,
            })
            .collect();
        self.by_title = self.rules.iter().any(|r| r.title.is_some());
        self.by_whole_class = self
            .rules
            .iter()
            .any(|r| r.whole_class && r.class.is_some());
        true
    }

    /// Variable refresh as a forced adaptive-sync rule sets it, `None`
    /// without one: the window then wants it while fullscreen (KWin's
    /// `checkAdaptiveSync(isFullScreen())`). Kept in the window's state, so
    /// frames never match rules.
    fn adaptive_sync(&self, s: &Subject) -> Option<bool> {
        match self.decide(s, |r| r.adaptive_sync.as_ref()) {
            Some(r) if r.mode == RuleMode::Force => Some(r.value),
            _ => None,
        }
    }

    /// The first matching rule that sets the property.
    fn decide<'a, T>(
        &'a self,
        s: &Subject,
        get: impl Fn(&'a Rule) -> Option<&'a RuleValue<T>>,
    ) -> Option<&'a RuleValue<T>> {
        self.rules.iter().filter(|r| r.matches(s)).find_map(get)
    }
}

/// KWin's `checkSetRule`: force always, apply only when the window appears.
fn check_set<T: Clone>(rule: Option<&RuleValue<T>>, own: T, init: bool) -> T {
    match rule {
        Some(r) if r.mode == RuleMode::Force || (r.mode == RuleMode::Apply && init) => {
            r.value.clone()
        }
        _ => own,
    }
}

/// KWin's `checkForceRule`: only force acts.
fn check_force<T: Clone>(rule: Option<&RuleValue<T>>, own: T) -> T {
    match rule {
        Some(r) if r.mode == RuleMode::Force => r.value.clone(),
        _ => own,
    }
}

fn size(v: [u32; 2]) -> Size<i32, Logical> {
    let c = |x: u32| x.min(i32::MAX as u32) as i32;
    Size::from((c(v[0]), c(v[1])))
}

/// KWin's `constrainClientSize`: the maximum first, then the minimum, so
/// the minimum wins (0: no limit).
fn constrain(s: Size<i32, Logical>, min: Size<i32, Logical>, max: Size<i32, Logical>) -> Size<i32, Logical> {
    let c = |v: i32, lo: i32, hi: i32| if hi > 0 { v.min(hi) } else { v }.max(lo);
    Size::from((c(s.w, min.w, max.w), c(s.h, min.h, max.h)))
}

/// `Rule.title`'s subject: whitespace runs collapsed, ends trimmed
/// (`QString::simplified`).
fn simplified(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl State {
    fn wm_rule_subject(&self, w: &Window) -> Subject {
        let class = app_id(w);
        let whole_class = if self.wm.rules.by_whole_class {
            let name = match w.underlying_surface() {
                WindowSurface::X11(x) => x.instance(),
                // KWin's Wayland resource name: the client's executable.
                WindowSurface::Wayland(_) => self
                    .wm_pid(w)
                    .and_then(|p| std::fs::read_link(format!("/proc/{p}/exe")).ok())
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default(),
            };
            format!("{name} {class}")
        } else {
            String::new()
        };
        let title = if self.wm.rules.by_title {
            simplified(&title(w))
        } else {
            String::new()
        };
        Subject {
            class,
            whole_class,
            title,
        }
    }

    /// Hook (`wm_map`, before placement): the values a window appears
    /// with. Keep above, then keep below, from a forced or "apply
    /// initially" rule (keeping below ends keeping above unless a rule
    /// forces that, KWin's `setKeepBelow`), the decoration policy, hiding
    /// from screenshots and the window's shortcut; for X11 windows the
    /// forced size limits (KWin constrains the size at manage).
    pub fn wm_rules_mapping(&mut self, w: &Window) {
        self.wm.rules.sync(&self.config.windows.rules);
        if self.wm.rules.rules.is_empty() {
            return;
        }
        let s = self.wm_rule_subject(w);
        let d = WmData::get(w);
        let above = self.wm.rules.decide(&s, |r| r.keep_above.as_ref());
        let below = self.wm.rules.decide(&s, |r| r.keep_below.as_ref());
        d.keep_above.set(check_set(above, d.keep_above.get(), true));
        d.keep_below.set(check_set(below, d.keep_below.get(), true));
        if d.keep_below.get() && !check_set(above, false, false) {
            d.keep_above.set(false);
        }
        d.decoration.set(check_set(self.wm.rules.decide(&s, |r| r.decoration.as_ref()), d.decoration.get(), true));
        d.exclude_from_capture.set(check_set(self.wm.rules.decide(&s, |r| r.exclude_from_capture.as_ref()), d.exclude_from_capture.get(), true));
        let keys = check_set(self.wm.rules.decide(&s, |r| r.shortcut.as_ref()), Vec::new(), true);
        self.wm_take_shortcut(w, &keys);
        d.adaptive_sync.set(self.wm.rules.adaptive_sync(&s));
        if let Some(x) = w.x11_surface() {
            let g = w.geometry().size;
            let size = self.wm_rules_constrain(w, g);
            if size != g
                && let Err(e) = x.configure(crate::xwayland::x11_rect(
                    x.gtk_frame_extents(),
                    Rectangle::new(self.wm_loc(w), size),
                ))
            {
                tracing::debug!("X11 configure: {e}");
            }
        }
    }

    /// Keep above as the rules allow: a forced value wins (KWin's
    /// `setKeepAbove` → `checkKeepAbove`).
    pub fn wm_rules_keep_above(&self, w: &Window, on: bool) -> bool {
        if self.wm.rules.rules.is_empty() {
            return on;
        }
        let s = self.wm_rule_subject(w);
        check_set(self.wm.rules.decide(&s, |r| r.keep_above.as_ref()), on, false)
    }

    /// Keep below as the rules allow (KWin's `checkKeepBelow`).
    pub fn wm_rules_keep_below(&self, w: &Window, on: bool) -> bool {
        if self.wm.rules.rules.is_empty() {
            return on;
        }
        let s = self.wm_rule_subject(w);
        check_set(self.wm.rules.decide(&s, |r| r.keep_below.as_ref()), on, false)
    }

    /// The decoration policy as the rules allow (KWin's
    /// `checkDecorationPolicy`).
    pub fn wm_rules_decoration(&self, w: &Window, own: DecorationPolicy) -> DecorationPolicy {
        if self.wm.rules.rules.is_empty() {
            return own;
        }
        let s = self.wm_rule_subject(w);
        check_set(self.wm.rules.decide(&s, |r| r.decoration.as_ref()), own, false)
    }

    /// A rule forces the decoration policy, so the user cannot take the
    /// title bar away or give it back (KWin's `userCanSetNoBorder`).
    pub fn wm_rules_decoration_forced(&self, w: &Window) -> bool {
        if self.wm.rules.rules.is_empty() {
            return false;
        }
        let s = self.wm_rule_subject(w);
        self.wm.rules.decide(&s, |r| r.decoration.as_ref()).is_some_and(|r| r.mode == RuleMode::Force)
    }

    /// Hiding from screenshots as the rules allow (KWin's
    /// `checkExcludeFromCapture`).
    pub fn wm_rules_exclude_from_capture(&self, w: &Window, on: bool) -> bool {
        if self.wm.rules.rules.is_empty() {
            return on;
        }
        let s = self.wm_rule_subject(w);
        check_set(self.wm.rules.decide(&s, |r| r.exclude_from_capture.as_ref()), on, false)
    }

    /// The keys offered for the window's shortcut as the rules allow, `own`
    /// unless a rule decides (KWin's `checkShortcut`, `init` when the window
    /// appears).
    pub fn wm_rules_shortcut(&self, w: &Window, own: Vec<String>, init: bool) -> Vec<String> {
        if self.wm.rules.rules.is_empty() {
            return own;
        }
        let s = self.wm_rule_subject(w);
        check_set(self.wm.rules.decide(&s, |r| r.shortcut.as_ref()), own, init)
    }

    /// A rule forces the window's shortcut: the menu's Set Window Shortcut…
    /// is disabled (KWin's `checkShortcut(QString()).isNull()`).
    pub fn wm_rules_shortcut_forced(&self, w: &Window) -> bool {
        if self.wm.rules.rules.is_empty() {
            return false;
        }
        let s = self.wm_rule_subject(w);
        self.wm.rules.decide(&s, |r| r.shortcut.as_ref()).is_some_and(|r| r.mode == RuleMode::Force)
    }

    /// The layer after the rules (KWin's `checkLayer(belongsToLayer())`).
    pub fn wm_rules_layer(&self, w: &Window, own: StackLayer) -> StackLayer {
        if self.wm.rules.rules.is_empty() {
            return own;
        }
        let s = self.wm_rule_subject(w);
        check_force(self.wm.rules.decide(&s, |r| r.layer.as_ref()), own)
    }

    /// Client-area size limits after the rules: a forced limit replaces
    /// the client's, and the maximum is raised to the minimum, so the
    /// resize clamp (maximum last) agrees with KWin's (minimum last).
    pub fn wm_rules_size_limits(
        &self,
        w: &Window,
        min: Size<i32, Logical>,
        max: Size<i32, Logical>,
    ) -> (Size<i32, Logical>, Size<i32, Logical>) {
        let (min, max) = if self.wm.rules.rules.is_empty() {
            (min, max)
        } else {
            let s = self.wm_rule_subject(w);
            let forced = |get: fn(&Rule) -> Option<&RuleValue<[u32; 2]>>, own| {
                check_force(self.wm.rules.decide(&s, get).map(|r| RuleValue { mode: r.mode, value: size(r.value) }).as_ref(), own)
            };
            (forced(|r| r.min_size.as_ref(), min), forced(|r| r.max_size.as_ref(), max))
        };
        let up = |hi: i32, lo: i32| if hi > 0 { hi.max(lo) } else { hi };
        (min, Size::from((up(max.w, min.w), up(max.h, min.h))))
    }

    /// `size` within the limits forced by rules (not the client's own):
    /// for X11 windows at map and on configure requests.
    pub fn wm_rules_constrain(&self, w: &Window, size: Size<i32, Logical>) -> Size<i32, Logical> {
        if self.wm.rules.rules.is_empty() {
            return size;
        }
        let s = self.wm_rule_subject(w);
        let forced = |r: Option<&RuleValue<[u32; 2]>>| match r {
            Some(r) if r.mode == RuleMode::Force => self::size(r.value),
            _ => Size::default(),
        };
        let min = forced(self.wm.rules.decide(&s, |r| r.min_size.as_ref()));
        let max = forced(self.wm.rules.decide(&s, |r| r.max_size.as_ref()));
        constrain(size, min, max)
    }

    /// Forced values apply again (KWin's `applyWindowRules`): keep above,
    /// keep below (each as its setter does), the decoration policy, hiding
    /// from screenshots, the window's shortcut, variable refresh, then the
    /// layer.
    fn wm_rules_force(&mut self, w: &Window) {
        let d = WmData::get(w);
        let vrr = if self.wm.rules.rules.is_empty() {
            None
        } else {
            self.wm.rules.adaptive_sync(&self.wm_rule_subject(w))
        };
        d.adaptive_sync.set(vrr);
        let was = (d.keep_above.get(), d.keep_below.get());
        let mut above = self.wm_rules_keep_above(w, was.0);
        let mut below = was.1;
        if above && !self.wm_rules_keep_below(w, false) {
            below = false;
        }
        below = self.wm_rules_keep_below(w, below);
        if below && !self.wm_rules_keep_above(w, false) {
            above = false;
        }
        if (above, below) != was {
            d.keep_above.set(above);
            d.keep_below.set(below);
            self.ipc_window_changed(w);
        }
        self.wm_set_decoration(w, d.decoration.get());
        self.wm_set_exclude_from_capture(w, d.exclude_from_capture.get());
        let own: Vec<String> = d.shortcut.borrow().iter().map(|k| k.keys.clone()).collect();
        let keys = self.wm_rules_shortcut(w, own, false);
        if self.wm_take_shortcut(w, &keys) {
            self.wm_shortcut_changed(w);
        }
        self.wm_update_layer(w);
        self.wm_limits_changed(w);
    }

    /// Hook: the config was reloaded.
    pub fn wm_rules_reloaded(&mut self) {
        if self.wm.rules.sync(&self.config.windows.rules) {
            for w in self.wm.stack.clone() {
                self.wm_rules_force(&w);
            }
            self.wm_restack();
        }
    }

    /// Hook: the title changed (rules matching titles re-evaluate, as
    /// KWin's `captionNormalChanged` → `evaluateWindowRules`).
    pub fn wm_rules_title_changed(&mut self, w: &Window) {
        if self.wm.rules.by_title && WmData::get(w).managed.get() {
            self.wm_rules_force(w);
            self.wm_restack();
        }
    }

    /// Hook: a window's class or app id changed (KWin's
    /// `windowClassChanged`, `XdgToplevelWindow::handleWindowClassChanged`).
    pub fn wm_rules_class_changed(&mut self, w: &Window) {
        if !self.wm.rules.rules.is_empty() && WmData::get(w).managed.get() {
            self.wm_rules_force(w);
            self.wm_restack();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(rules: Vec<WindowRule>) -> RuleBook {
        let mut b = RuleBook::default();
        assert!(b.sync(&rules));
        assert!(!b.sync(&rules));
        b
    }

    fn subject(class: &str, title: &str) -> Subject {
        Subject {
            class: class.into(),
            whole_class: format!("inst {class}"),
            title: title.into(),
        }
    }

    fn m(kind: MatchKind, value: &str) -> Option<TextMatch> {
        Some(TextMatch {
            value: value.into(),
            kind,
        })
    }

    fn rule(class: Option<TextMatch>, above: Option<(RuleMode, bool)>, layer: Option<(RuleMode, StackLayer)>) -> WindowRule {
        WindowRule::Match {
            description: String::new(),
            class,
            whole_class: false,
            title: None,
            keep_above: above.map(|(mode, value)| RuleValue { mode, value }),
            min_size: None,
            max_size: None,
            layer: layer.map(|(mode, value)| RuleValue { mode, value }),
            keep_below: None,
            decoration: None,
            exclude_from_capture: None,
            shortcut: None,
            adaptive_sync: None,
        }
    }

    /// A forced adaptive-sync rule replaces "fullscreen"; any other mode
    /// leaves it (KWin's `checkAdaptiveSync`), and the first rule that sets
    /// it decides.
    #[test]
    fn adaptive_sync_rules() {
        let mut off = rule(m(MatchKind::Exact, "game"), None, None);
        let mut on = rule(m(MatchKind::Exact, "emu"), None, None);
        let mut later = rule(None, None, None);
        for (r, mode, value) in [
            (&mut off, RuleMode::Force, false),
            (&mut on, RuleMode::Force, true),
            (&mut later, RuleMode::DontAffect, true),
        ] {
            if let WindowRule::Match { adaptive_sync, .. } = r {
                *adaptive_sync = Some(RuleValue { mode, value });
            }
        }
        let b = book(vec![off, on, later]);
        assert_eq!(b.adaptive_sync(&subject("game", "")), Some(false));
        assert_eq!(b.adaptive_sync(&subject("emu", "")), Some(true));
        assert_eq!(b.adaptive_sync(&subject("foot", "")), None);
        assert_eq!(
            RuleBook::default().adaptive_sync(&subject("game", "")),
            None
        );
    }

    /// The user's two rules, resolved for both Market windows and another.
    #[test]
    fn two_rules() {
        let b = book(vec![
            rule(m(MatchKind::Exact, "market-trading"), Some((RuleMode::Apply, true)), None),
            rule(m(MatchKind::Exact, "Market-signal-desk"), None, Some((RuleMode::Force, StackLayer::Normal))),
        ]);
        let above = |s: &Subject, init| check_set(b.decide(s, |r| r.keep_above.as_ref()), false, init);
        let layer = |s: &Subject, own| check_force(b.decide(s, |r| r.layer.as_ref()), own);
        let companion = subject("market-trading", "Market");
        let desk = subject("Market-signal-desk", "Signal Desk");
        let other = subject("market-signal-desk", "x");
        assert!(above(&companion, true));
        // "Apply initially": the user may turn it off later.
        assert!(!above(&companion, false));
        assert!(!above(&desk, true));
        assert_eq!(layer(&desk, StackLayer::Fullscreen), StackLayer::Normal);
        assert_eq!(layer(&desk, StackLayer::Above), StackLayer::Normal);
        // Exact class matching is case-sensitive.
        assert_eq!(layer(&other, StackLayer::Fullscreen), StackLayer::Fullscreen);
        assert_eq!(layer(&companion, StackLayer::Above), StackLayer::Above);
    }

    /// The first rule that sets a property decides, even when it does not
    /// apply now.
    #[test]
    fn first_decider_wins() {
        let b = book(vec![
            rule(m(MatchKind::Substring, "term"), Some((RuleMode::DontAffect, true)), None),
            rule(m(MatchKind::Regex, "^x?term$"), Some((RuleMode::Force, true)), Some((RuleMode::Force, StackLayer::Below))),
            rule(None, Some((RuleMode::Apply, true)), Some((RuleMode::Apply, StackLayer::Overlay))),
        ]);
        let above = |s: &Subject, own, init| check_set(b.decide(s, |r| r.keep_above.as_ref()), own, init);
        let layer = |s: &Subject| check_force(b.decide(s, |r| r.layer.as_ref()), StackLayer::Normal);
        let xterm = subject("xterm", "");
        let foot = subject("foot", "");
        assert!(!above(&xterm, false, true));
        assert_eq!(layer(&xterm), StackLayer::Below);
        assert!(above(&foot, false, true));
        assert!(!above(&foot, false, false));
        // A layer rule that is not forced does nothing (KWin reads force rules only).
        assert_eq!(layer(&foot), StackLayer::Normal);
        // An invalid regex matches nothing.
        let bad = book(vec![rule(m(MatchKind::Regex, "("), Some((RuleMode::Force, true)), None)]);
        assert_eq!(bad.decide(&xterm, |r| r.keep_above.as_ref()), None);
    }

    /// A keep-below rule decides on its own, beside keep above.
    #[test]
    fn keep_below_rules() {
        let mut low = rule(m(MatchKind::Exact, "conky"), None, None);
        if let WindowRule::Match { keep_below, .. } = &mut low {
            *keep_below = Some(RuleValue { mode: RuleMode::Force, value: true });
        }
        let b = book(vec![low, rule(None, Some((RuleMode::Apply, true)), None)]);
        let below = |s: &Subject, own| check_set(b.decide(s, |r| r.keep_below.as_ref()), own, false);
        let conky = subject("conky", "");
        assert!(below(&conky, false));
        assert!(!below(&subject("foot", ""), false));
        assert!(b.decide(&conky, |r| r.keep_above.as_ref()).is_some(), "keep above is its own property");
    }

    /// A forced decoration policy locks the title bar; an "apply initially"
    /// one does not, and hiding from screenshots decides on its own.
    #[test]
    fn decoration_and_capture_rules() {
        let mut bare = rule(m(MatchKind::Exact, "mpv"), None, None);
        let mut hidden = rule(m(MatchKind::Exact, "keepassxc"), None, None);
        if let (WindowRule::Match { decoration, .. }, WindowRule::Match { decoration: d2, exclude_from_capture, .. }) = (&mut bare, &mut hidden) {
            *decoration = Some(RuleValue { mode: RuleMode::Force, value: DecorationPolicy::None });
            *d2 = Some(RuleValue { mode: RuleMode::Apply, value: DecorationPolicy::Server });
            *exclude_from_capture = Some(RuleValue { mode: RuleMode::Force, value: true });
        }
        let b = book(vec![bare, hidden]);
        let deco = |s: &Subject, init| check_set(b.decide(s, |r| r.decoration.as_ref()), DecorationPolicy::ClientPreference, init);
        let (mpv, kp) = (subject("mpv", ""), subject("keepassxc", ""));
        assert_eq!(deco(&mpv, false), DecorationPolicy::None);
        assert_eq!(deco(&kp, true), DecorationPolicy::Server);
        assert_eq!(deco(&kp, false), DecorationPolicy::ClientPreference);
        assert!(check_set(b.decide(&kp, |r| r.exclude_from_capture.as_ref()), false, false));
        assert!(b.decide(&mpv, |r| r.exclude_from_capture.as_ref()).is_none());
    }

    #[test]
    fn whole_class_and_title() {
        let mut r = rule(m(MatchKind::Exact, "inst market-trading"), Some((RuleMode::Force, true)), None);
        if let WindowRule::Match { whole_class, title, .. } = &mut r {
            *whole_class = true;
            *title = m(MatchKind::Substring, "Up Down");
        }
        let b = book(vec![r]);
        assert!(b.by_title && b.by_whole_class);
        let yes = subject("market-trading", &simplified("  Up \t Down  "));
        let no = subject("market-trading", "Up");
        assert!(b.decide(&yes, |r| r.keep_above.as_ref()).is_some());
        assert!(b.decide(&no, |r| r.keep_above.as_ref()).is_none());
    }

    /// Min wins over max in KWin; Caelum's clamp applies the max last, so
    /// the max is raised to the min.
    #[test]
    fn size_limits() {
        let s = |w, h| Size::<i32, Logical>::from((w, h));
        assert_eq!(constrain(s(100, 1000), s(240, 300), s(200, 800)), s(240, 800));
        assert_eq!(constrain(s(100, 100), s(240, 300), s(0, 0)), s(240, 300));
        assert_eq!(constrain(s(500, 500), s(0, 0), s(400, 0)), s(400, 500));
    }
}
