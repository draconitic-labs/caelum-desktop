//! Desktop Sessions (plasma-workspace `runners/sessions/sessionrunner.cpp`)
//! and Power (powerdevil `runners/powerdevil/PowerDevilRunner.cpp`): their
//! keywords give Caelum's session and sleep actions, which the compositor
//! carries out as it does for the launcher's leave buttons.

use super::{Env, Match, Run, RunnerInfo, cr, letters, rank};
use crate::widgets::launcher::Power;

pub static SESSIONS: RunnerInfo = RunnerInfo {
    rank: rank::SESSIONS,
    name: "Desktop Sessions",
    unique: false,
    weak: false,
};

pub static POWER: RunnerInfo = RunnerInfo {
    rank: rank::POWER,
    name: "Power",
    unique: false,
    weak: false,
};

fn any_ci(words: &[&str], term: &str) -> bool {
    let t = term.to_lowercase();
    words.iter().any(|w| *w == t)
}

fn session_match(text: &str, icon: &str, cat: u8, relevance: f64, p: Power) -> Match {
    Match {
        info: &SESSIONS,
        id: String::new(),
        text: text.into(),
        subtext: String::new(),
        icon: icon.into(),
        category: String::new(),
        category_relevance: cat,
        relevance,
        run: Run::Session(p),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    }
}

/// `SessionRunner::match`. Save Session and Switch User need ksmserver
/// and a display manager Caelum does not have, so they are not offered
/// (their `can*` checks fail).
pub fn sessions(term: &str, env: &Env, out: &mut Vec<Match>) {
    if any_ci(&["logout", "log out"], term) {
        out.push(session_match(
            "Log Out",
            "system-log-out",
            cr::HIGHEST,
            0.9,
            Power::LogOut,
        ));
    } else if any_ci(
        &["shutdown", "shut down", "power", "poweroff", "power off"],
        term,
    ) {
        // The runner builds this one in a fresh match: default relevances.
        if env.can_shut_down {
            out.push(session_match(
                "Shut Down",
                "system-shutdown",
                cr::MODERATE,
                0.7,
                Power::ShutDown,
            ));
        }
    } else if any_ci(&["restart", "reboot"], term) {
        if env.can_restart {
            out.push(session_match(
                "Restart",
                "system-reboot",
                cr::HIGHEST,
                0.9,
                Power::Restart,
            ));
        }
    } else if any_ci(&["lock", "lock screen"], term) {
        out.push(session_match(
            "Lock",
            "system-lock-screen",
            cr::HIGHEST,
            0.9,
            Power::Lock,
        ));
    }
}

/// `matchesRunnerKeywords`: an exact keyword gives Highest; otherwise a
/// keyword that allows it may start with the query (Low).
fn keywords(words: &[(&str, bool)], term: &str) -> Option<u8> {
    let t = term.to_lowercase();
    words.iter().find_map(|&(w, partial)| {
        if w == t {
            Some(cr::HIGHEST)
        } else if partial && w.starts_with(&t) {
            Some(cr::LOW)
        } else {
            None
        }
    })
}

/// `PowerDevilRunner::match` (three letters at least): sleep and
/// hibernate. Screen brightness is left to the brightness work; hybrid
/// sleep has no Caelum action.
pub fn power(term: &str, env: &Env, out: &mut Vec<Match>) {
    if letters(term) < 3 {
        return;
    }
    let brightness = [("screen brightness", true), ("dim screen", true)];
    if term.starts_with("screen brightness ")
        || term.starts_with("dim screen ")
        || keywords(&brightness, term).is_some()
    {
        return;
    }
    let sleep = [
        ("power", true),
        ("sleep", true),
        ("suspend", true),
        ("to ram", false),
    ];
    let hibernate = [
        ("power", true),
        ("sleep", true),
        ("suspend", true),
        ("hibernate", true),
        ("to disk", false),
    ];
    let m = |text: &str, sub: &str, icon: &str, rel: f64, cat: u8, p: Power| Match {
        info: &POWER,
        id: String::new(),
        text: text.into(),
        subtext: sub.into(),
        icon: icon.into(),
        category: String::new(),
        category_relevance: cat,
        relevance: rel,
        run: Run::Session(p),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    };
    if let Some(cat) = keywords(&sleep, term) {
        if env.can_sleep {
            out.push(m(
                "Sleep",
                "Suspend to RAM",
                "system-suspend",
                1.0,
                cat,
                Power::Sleep,
            ));
        }
    } else if let Some(cat) = keywords(&hibernate, term)
        && env.can_hibernate
    {
        out.push(m(
            "Hibernate",
            "Suspend to disk",
            "system-suspend-hibernate",
            0.99,
            cat,
            Power::Hibernate,
        ));
    }
}
